use rand::TryRngCore;

pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
pub const STUN_REQUEST_TYPE: u16 = 0x0001;
pub const STUN_RESPONSE_TYPE: u16 = 0x0101;
pub const STUN_HEADER_LEN: usize = 20;
/// CHANGE-REQUEST 属性（RFC 5780 §7.2）：按位请求服务器换 IP 或换端口回包。
pub const ATTR_CHANGE_REQUEST: u16 = 0x0003;
/// OTHER-ADDRESS 属性（RFC 5780 §7.3）：服务器声明的备用地址，换端口/换 IP 探测必须用它，
/// 不能猜成"主端口 +1"——公网服务器几乎不给 +1 这个规律。
pub const ATTR_OTHER_ADDRESS: u16 = 0x802C;
/// CHANGE-REQUEST 位：请求响应从不同 IP 发出。
pub const CHANGE_IP_FLAG: u32 = 0x04;
/// CHANGE-REQUEST 位：请求响应从不同端口发出。
pub const CHANGE_PORT_FLAG: u32 = 0x02;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunMappedAddr {
    pub ip: String,
    pub port: i32,
}

impl StunMappedAddr {
    pub fn is_valid(&self) -> bool {
        !self.ip.is_empty() && self.port > 0
    }
}

pub fn build_request() -> [u8; STUN_HEADER_LEN] {
    let mut request = [0; STUN_HEADER_LEN];
    request[0..2].copy_from_slice(&STUN_REQUEST_TYPE.to_be_bytes());
    request[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    rand::rng()
        .try_fill_bytes(&mut request[8..20])
        .expect("系统随机源不可用");
    request
}

/// 构造带 CHANGE-REQUEST 的 Binding Request（RFC 5780）。
///
/// `change_ip`/`change_port` 置位时要求服务器从不同地址/端口回包：
/// - 换 IP 被接受 ⇒ Full Cone；
/// - 只换端口被接受 ⇒ Restricted Cone；
/// - 都不接受但换端口能拿到不同的映射 ⇒ Symmetric；
/// - 都不接受且映射不变 ⇒ Port Restricted Cone。
pub fn build_change_request(change_ip: bool, change_port: bool) -> Vec<u8> {
    let mut request = build_request().to_vec();
    let mut flags = 0_u32;
    if change_ip {
        flags |= CHANGE_IP_FLAG;
    }
    if change_port {
        flags |= CHANGE_PORT_FLAG;
    }
    request.extend_from_slice(&ATTR_CHANGE_REQUEST.to_be_bytes());
    request.extend_from_slice(&4_u16.to_be_bytes());
    request.extend_from_slice(&flags.to_be_bytes());
    let body_len = (request.len() - STUN_HEADER_LEN) as u16;
    request[2..4].copy_from_slice(&body_len.to_be_bytes());
    request
}

pub fn transaction_id(request: &[u8]) -> &[u8] {
    &request[4..20]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StunError {
    TooShort,
    BadResponseType(u16),
    TransactionMismatch,
    AttributeTooShort,
    Ipv4AttributeTooShort,
    Ipv6AttributeTooShort,
    UnknownAddressFamily(u8),
    MappedNotIpv4,
    MissingMappedAddress,
}

impl std::fmt::Display for StunError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

/// 一次 Binding 响应的完整解析结果：映射地址 + 服务器声明的备用地址。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StunBinding {
    pub mapped: Option<StunMappedAddr>,
    /// OTHER-ADDRESS：做 RFC 5780 行为探测时，换端口/换 IP 的目标地址。
    pub other: Option<StunMappedAddr>,
    /// CHANGED-ADDRESS（旧 RFC 3489 服务器）。
    pub changed: Option<StunMappedAddr>,
}

/// 解析整条响应，收集 XOR-MAPPED / MAPPED / OTHER-ADDRESS / CHANGED-ADDRESS。
///
/// 与 `parse_response` 的区别：后者只为拿映射地址早退，这里必须走完全部属性，
/// 否则拿不到 OTHER-ADDRESS，RFC 5780 行为探测就无从下手。
pub fn parse_binding(data: &[u8], request: &[u8]) -> Result<StunBinding, StunError> {
    if data.len() < STUN_HEADER_LEN {
        return Err(StunError::TooShort);
    }
    let response_type = u16::from_be_bytes([data[0], data[1]]);
    if response_type != STUN_RESPONSE_TYPE {
        return Err(StunError::BadResponseType(response_type));
    }
    if request.len() < STUN_HEADER_LEN || data[4..20] != request[4..20] {
        return Err(StunError::TransactionMismatch);
    }
    let declared = u16::from_be_bytes([data[2], data[3]]) as usize;
    let message_length = declared.min(data.len() - STUN_HEADER_LEN);
    let mut binding = StunBinding::default();
    let mut offset = STUN_HEADER_LEN;
    while offset + 4 <= data.len() && offset - STUN_HEADER_LEN < message_length {
        let attribute_type = u16::from_be_bytes([data[offset], data[offset + 1]]);
        let attribute_length = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        if offset + 4 + attribute_length > data.len() {
            break;
        }
        match attribute_type {
            // XOR-MAPPED-ADDRESS（RFC 5389）
            0x0020 => {
                binding.mapped = parse_xor_mapped(data, offset, attribute_length, request).ok()
            }
            // OTHER-ADDRESS（RFC 5780）：XOR 编码
            ATTR_OTHER_ADDRESS => {
                binding.other = parse_xor_mapped(data, offset, attribute_length, request).ok()
            }
            // CHANGED-ADDRESS（RFC 3489 旧式，明文；0x8005 为 XOR 变体）
            0x0005 => {
                binding.changed = parse_mapped(data, offset, attribute_length)
                    .ok()
                    .or_else(|| parse_xor_mapped(data, offset, attribute_length, request).ok())
            }
            0x8005 => {
                binding.changed = parse_xor_mapped(data, offset, attribute_length, request).ok()
            }
            // MAPPED-ADDRESS（RFC 3489 旧式）
            0x0001 if binding.mapped.is_none() => {
                binding.mapped = parse_mapped(data, offset, attribute_length).ok()
            }
            _ => {}
        }
        offset += 4 + attribute_length;
        if attribute_length % 4 != 0 {
            offset += 4 - attribute_length % 4;
        }
    }
    Ok(binding)
}

pub fn parse_response(data: &[u8], request: &[u8]) -> Result<StunMappedAddr, StunError> {
    if data.len() < STUN_HEADER_LEN {
        return Err(StunError::TooShort);
    }
    let response_type = u16::from_be_bytes([data[0], data[1]]);
    if response_type != STUN_RESPONSE_TYPE {
        return Err(StunError::BadResponseType(response_type));
    }
    if request.len() < STUN_HEADER_LEN || data[4..20] != request[4..20] {
        return Err(StunError::TransactionMismatch);
    }
    let declared = u16::from_be_bytes([data[2], data[3]]) as usize;
    let message_length = declared.min(data.len() - STUN_HEADER_LEN);
    let mut offset = STUN_HEADER_LEN;
    while offset + 4 <= data.len() && offset - STUN_HEADER_LEN < message_length {
        let attribute_type = u16::from_be_bytes([data[offset], data[offset + 1]]);
        let attribute_length = u16::from_be_bytes([data[offset + 2], data[offset + 3]]) as usize;
        if offset + 4 + attribute_length > data.len() {
            break;
        }
        match attribute_type {
            0x0020 | 0x8020 => {
                return parse_xor_mapped(data, offset, attribute_length, request);
            }
            0x0001 => return parse_mapped(data, offset, attribute_length),
            _ => {}
        }
        offset += 4 + attribute_length;
        if attribute_length % 4 != 0 {
            offset += 4 - attribute_length % 4;
        }
    }
    Err(StunError::MissingMappedAddress)
}

fn parse_xor_mapped(
    data: &[u8],
    offset: usize,
    attribute_length: usize,
    request: &[u8],
) -> Result<StunMappedAddr, StunError> {
    if attribute_length < 8 || offset + 8 > data.len() {
        return Err(StunError::AttributeTooShort);
    }
    let family = data[offset + 5];
    let encoded_port = u16::from_be_bytes([data[offset + 6], data[offset + 7]]);
    let port = i32::from(encoded_port ^ (STUN_MAGIC_COOKIE >> 16) as u16);
    match family {
        1 => {
            if offset + 12 > data.len() {
                return Err(StunError::Ipv4AttributeTooShort);
            }
            let mut encoded = [0; 4];
            encoded.copy_from_slice(&data[offset + 8..offset + 12]);
            let address = u32::from_be_bytes(encoded) ^ STUN_MAGIC_COOKIE;
            Ok(StunMappedAddr {
                ip: std::net::Ipv4Addr::from(address).to_string(),
                port,
            })
        }
        2 => {
            if attribute_length < 20 || offset + 24 > data.len() {
                return Err(StunError::Ipv6AttributeTooShort);
            }
            let mut address = [0; 16];
            for index in 0..16 {
                address[index] = data[offset + 8 + index] ^ request[4 + index];
            }
            Ok(StunMappedAddr {
                ip: std::net::Ipv6Addr::from(address).to_string(),
                port,
            })
        }
        family => Err(StunError::UnknownAddressFamily(family)),
    }
}

fn parse_mapped(
    data: &[u8],
    offset: usize,
    attribute_length: usize,
) -> Result<StunMappedAddr, StunError> {
    if attribute_length < 8 || offset + 12 > data.len() {
        return Err(StunError::AttributeTooShort);
    }
    if data[offset + 5] != 1 {
        return Err(StunError::MappedNotIpv4);
    }
    Ok(StunMappedAddr {
        ip: std::net::Ipv4Addr::new(
            data[offset + 8],
            data[offset + 9],
            data[offset + 10],
            data[offset + 11],
        )
        .to_string(),
        port: i32::from(u16::from_be_bytes([data[offset + 6], data[offset + 7]])),
    })
}

pub fn delta_from_samples(samples: &[StunMappedAddr]) -> i32 {
    if samples.len() < 2 {
        0
    } else {
        samples[samples.len() - 1].port - samples[0].port
    }
}

pub fn predict_for_offer(samples: &[i32]) -> (i32, i32) {
    if samples.len() < 5 {
        return (0, 0);
    }
    let prediction = crate::punch::predict(samples);
    let mut reliable = crate::punch::delta_predict(samples) - samples[samples.len() - 1];
    if reliable <= 0 {
        reliable = samples[samples.len() - 1] - samples[0];
    }
    (reliable, prediction.range_half)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> [u8; 20] {
        [
            0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
        ]
    }

    #[test]
    fn request_header_matches_rfc5389() {
        let request = request();
        assert_eq!(&request[0..2], &STUN_REQUEST_TYPE.to_be_bytes());
        assert_eq!(&request[2..4], &[0, 0]);
        assert_eq!(&request[4..8], &STUN_MAGIC_COOKIE.to_be_bytes());
    }

    #[test]
    fn parses_xor_mapped_ipv4() {
        let req = request();
        let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
        let mut response = vec![1, 1, 0, 12];
        response.extend_from_slice(&cookie);
        response.extend_from_slice(&req[8..20]);
        response.extend_from_slice(&[0, 0x20, 0, 8, 0, 1]);
        let port = 40000_u16 ^ 0x2112;
        response.extend_from_slice(&port.to_be_bytes());
        let ip = u32::from(Ipv4Addr::new(203, 0, 113, 7)) ^ STUN_MAGIC_COOKIE;
        response.extend_from_slice(&ip.to_be_bytes());
        assert_eq!(
            parse_response(&response, &req).unwrap(),
            StunMappedAddr {
                ip: "203.0.113.7".into(),
                port: 40000
            }
        );
    }

    #[test]
    fn parses_xor_mapped_ipv6() {
        let req = request();
        let expected = "2001:db8::1234";
        let address: std::net::Ipv6Addr = expected.parse().unwrap();
        let mut response = vec![1, 1, 0, 24];
        response.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        response.extend_from_slice(&req[8..20]);
        response.extend_from_slice(&[0, 0x20, 0, 20, 0, 2]);
        let port = 50000_u16 ^ 0x2112;
        response.extend_from_slice(&port.to_be_bytes());
        for (index, byte) in address.octets().iter().enumerate() {
            response.push(byte ^ req[4 + index]);
        }
        assert_eq!(parse_response(&response, &req).unwrap().ip, expected);
    }

    #[test]
    fn parses_plain_mapped_address() {
        let req = request();
        let mut response = vec![1, 1, 0, 12];
        response.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        response.extend_from_slice(&req[8..20]);
        response.extend_from_slice(&[0, 1, 0, 8, 0, 1, 0x9c, 0x40, 203, 0, 113, 9]);
        assert_eq!(
            parse_response(&response, &req).unwrap(),
            StunMappedAddr {
                ip: "203.0.113.9".into(),
                port: 40000
            }
        );
    }

    #[test]
    fn rejects_mismatched_transaction() {
        let req = request();
        let mut response = vec![1, 1, 0, 0];
        response.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        response.extend_from_slice(&[0; 12]);
        assert_eq!(
            parse_response(&response, &req),
            Err(StunError::TransactionMismatch)
        );
    }

    /// OTHER-ADDRESS 是 RFC 5780 行为探测的前提；拿不到它就只能在主端口上瞎猜，
    /// 这也是过去 NAT 只能判出两三种类型的原因。
    #[test]
    fn parse_binding_collects_other_address() {
        let req = request();
        let mut response = vec![1, 1, 0, 0];
        response.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        response.extend_from_slice(&req[8..20]);

        // XOR-MAPPED-ADDRESS
        response.extend_from_slice(&[0, 0x20, 0, 8, 0, 1]);
        let mapped_port = 40000_u16 ^ 0x2112;
        response.extend_from_slice(&mapped_port.to_be_bytes());
        let mapped_ip = u32::from(Ipv4Addr::new(203, 0, 113, 7)) ^ STUN_MAGIC_COOKIE;
        response.extend_from_slice(&mapped_ip.to_be_bytes());

        // OTHER-ADDRESS（0x802C）
        response.extend_from_slice(&[0x80, 0x2c, 0, 8, 0, 1]);
        let other_port = 3479_u16 ^ 0x2112;
        response.extend_from_slice(&other_port.to_be_bytes());
        let other_ip = u32::from(Ipv4Addr::new(198, 51, 100, 9)) ^ STUN_MAGIC_COOKIE;
        response.extend_from_slice(&other_ip.to_be_bytes());

        let len = (response.len() - STUN_HEADER_LEN) as u16;
        response[2..4].copy_from_slice(&len.to_be_bytes());

        let binding = parse_binding(&response, &req).unwrap();
        assert_eq!(
            binding.mapped,
            Some(StunMappedAddr {
                ip: "203.0.113.7".into(),
                port: 40000
            })
        );
        assert_eq!(
            binding.other,
            Some(StunMappedAddr {
                ip: "198.51.100.9".into(),
                port: 3479
            }),
            "OTHER-ADDRESS 必须解析出来，否则无法做换端口探测"
        );
    }

    #[test]
    fn change_request_encodes_flags() {
        let port_only = build_change_request(false, true);
        assert_eq!(&port_only[0..2], &STUN_REQUEST_TYPE.to_be_bytes());
        let attr_at = STUN_HEADER_LEN;
        assert_eq!(
            u16::from_be_bytes([port_only[attr_at], port_only[attr_at + 1]]),
            ATTR_CHANGE_REQUEST
        );
        let flags = u32::from_be_bytes([
            port_only[attr_at + 4],
            port_only[attr_at + 5],
            port_only[attr_at + 6],
            port_only[attr_at + 7],
        ]);
        assert_eq!(flags, CHANGE_PORT_FLAG);

        let both = build_change_request(true, true);
        let flags = u32::from_be_bytes([
            both[attr_at + 4],
            both[attr_at + 5],
            both[attr_at + 6],
            both[attr_at + 7],
        ]);
        assert_eq!(flags, CHANGE_IP_FLAG | CHANGE_PORT_FLAG);
    }

    #[test]
    fn samples_require_five_for_prediction() {
        assert_eq!(predict_for_offer(&[1, 2, 3, 4]), (0, 0));
        let result = predict_for_offer(&[40000, 40001, 40002, 40003, 40004]);
        assert_eq!(result.0, 1);
        assert_eq!(result.1, 64);
    }

    use std::net::Ipv4Addr;
}
