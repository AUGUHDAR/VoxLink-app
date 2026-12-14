//! Standard TURN message and ChannelData codecs, byte-compatible with
//! `VoxLink-app/std_turn.go` (RFC 5389/5766/8656).

use crc32fast::hash;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use rand::TryRngCore;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const MT_BIND_REQUEST: u16 = 0x0001;
pub const MT_ALLOCATE_REQUEST: u16 = 0x0003;
pub const MT_ALLOCATE_SUCCESS: u16 = 0x0103;
pub const MT_ALLOCATE_ERROR: u16 = 0x0113;
pub const MT_REFRESH_REQUEST: u16 = 0x0004;
pub const MT_REFRESH_SUCCESS: u16 = 0x0104;
pub const MT_REFRESH_ERROR: u16 = 0x0114;
pub const MT_CREATE_PERMISSION_REQUEST: u16 = 0x0008;
pub const MT_CREATE_PERMISSION_SUCCESS: u16 = 0x0108;
pub const MT_CREATE_PERMISSION_ERROR: u16 = 0x0118;
pub const MT_CHANNEL_BIND_REQUEST: u16 = 0x0009;
pub const MT_CHANNEL_BIND_SUCCESS: u16 = 0x0109;
pub const MT_CHANNEL_BIND_ERROR: u16 = 0x0119;

pub const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
pub const ATTR_USERNAME: u16 = 0x0006;
pub const ATTR_MESSAGE_INTEGRITY: u16 = 0x0008;
pub const ATTR_ERROR_CODE: u16 = 0x0009;
pub const ATTR_CHANNEL_NUMBER: u16 = 0x000c;
pub const ATTR_LIFETIME: u16 = 0x000d;
pub const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
pub const ATTR_REALM: u16 = 0x0014;
pub const ATTR_NONCE: u16 = 0x0015;
pub const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;
pub const ATTR_REQUESTED_TRANSPORT: u16 = 0x0019;
pub const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
pub const ATTR_SOFTWARE: u16 = 0x8022;
pub const ATTR_FINGERPRINT: u16 = 0x8028;

pub const MAGIC_COOKIE: u32 = 0x2112_a442;
pub const FINGERPRINT_XOR: u32 = 0x5354_554e;
pub const TRANSPORT_UDP: u32 = 17;
pub const CHANNEL_BASE: u16 = 0x4000;
pub const CHANNEL_MAX: u16 = 0x7fff;
pub const DEFAULT_LIFETIME: u32 = 600;
pub const HEADER_LEN: usize = 20;
pub const MESSAGE_INTEGRITY_LEN: usize = 24;
pub const FINGERPRINT_LEN: usize = 8;

type HmacSha1 = Hmac<Sha1>;

#[derive(Debug, Clone)]
pub struct MessageBuilder {
    message_type: u16,
    transaction_id: [u8; 12],
    attributes: Vec<u8>,
}

impl MessageBuilder {
    /// New message with a random transaction ID, matching Go `newStdTurnMsg`.
    pub fn new(message_type: u16) -> Self {
        let mut transaction_id = [0; 12];
        rand::rng()
            .try_fill_bytes(&mut transaction_id)
            .expect("系统随机源不可用");
        Self {
            message_type,
            transaction_id,
            attributes: Vec::new(),
        }
    }

    /// New message with a caller-supplied transaction ID (useful for responses
    /// and deterministic golden tests). This does not alter the wire format.
    pub fn with_transaction_id(message_type: u16, transaction_id: [u8; 12]) -> Self {
        Self {
            message_type,
            transaction_id,
            attributes: Vec::new(),
        }
    }

    pub fn message_type(&self) -> u16 {
        self.message_type
    }

    pub fn transaction_id(&self) -> &[u8; 12] {
        &self.transaction_id
    }

    pub fn set_transaction_id(&mut self, transaction_id: [u8; 12]) {
        self.transaction_id = transaction_id;
    }

    pub fn put(&mut self, attribute_type: u16, value: &[u8]) {
        self.attributes
            .extend_from_slice(&attribute_type.to_be_bytes());
        self.attributes
            .extend_from_slice(&(value.len() as u16).to_be_bytes());
        self.attributes.extend_from_slice(value);
        let padding = (4 - value.len() % 4) % 4;
        self.attributes.extend(std::iter::repeat_n(0, padding));
    }

    pub fn put_str(&mut self, attribute_type: u16, value: &str) {
        self.put(attribute_type, value.as_bytes());
    }

    pub fn put_u32(&mut self, attribute_type: u16, value: u32) {
        self.put(attribute_type, &value.to_be_bytes());
    }

    pub fn put_xor_address(&mut self, attribute_type: u16, address: SocketAddr) {
        self.put(
            attribute_type,
            &encode_xor_address(address, &self.transaction_id),
        );
    }

    /// Build a message. `Some(key)` appends MESSAGE-INTEGRITY and then
    /// FINGERPRINT; `None` appends neither, matching Go `build`'s nil-key path.
    pub fn build(&self, integrity_key: Option<&[u8]>) -> Vec<u8> {
        let Some(key) = integrity_key else {
            return self.finish(&self.attributes, self.attributes.len(), false);
        };

        let length_with_integrity = self.attributes.len() + MESSAGE_INTEGRITY_LEN;
        let mut integrity_input = self.header(length_with_integrity).to_vec();
        integrity_input.extend_from_slice(&self.attributes);
        let digest = hmac_sha1(key, &integrity_input);

        let mut with_integrity = Vec::with_capacity(self.attributes.len() + MESSAGE_INTEGRITY_LEN);
        with_integrity.extend_from_slice(&self.attributes);
        with_integrity.extend_from_slice(&ATTR_MESSAGE_INTEGRITY.to_be_bytes());
        with_integrity.extend_from_slice(&20u16.to_be_bytes());
        with_integrity.extend_from_slice(&digest);
        self.finish(
            &with_integrity,
            with_integrity.len() + FINGERPRINT_LEN,
            true,
        )
    }

    fn header(&self, length: usize) -> [u8; HEADER_LEN] {
        let mut header = [0; HEADER_LEN];
        header[0..2].copy_from_slice(&self.message_type.to_be_bytes());
        header[2..4].copy_from_slice(&(length as u16).to_be_bytes());
        header[4..8].copy_from_slice(&MAGIC_COOKIE.to_be_bytes());
        header[8..20].copy_from_slice(&self.transaction_id);
        header
    }

    fn finish(
        &self,
        attribute_bytes: &[u8],
        total_length: usize,
        with_fingerprint: bool,
    ) -> Vec<u8> {
        let mut output = Vec::with_capacity(HEADER_LEN + attribute_bytes.len() + FINGERPRINT_LEN);
        output.extend_from_slice(&self.header(total_length));
        output.extend_from_slice(attribute_bytes);
        if with_fingerprint {
            let fingerprint = hash(&output) ^ FINGERPRINT_XOR;
            output.extend_from_slice(&ATTR_FINGERPRINT.to_be_bytes());
            output.extend_from_slice(&4u16.to_be_bytes());
            output.extend_from_slice(&fingerprint.to_be_bytes());
        }
        output
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnMessage {
    pub message_type: u16,
    pub transaction_id: [u8; 12],
    pub attributes: BTreeMap<u16, Vec<u8>>,
    pub error_code: i32,
    pub error_reason: String,
}

impl TurnMessage {
    pub fn attr(&self, attribute_type: u16) -> Option<&[u8]> {
        self.attributes.get(&attribute_type).map(Vec::as_slice)
    }
}

/// Parse a STUN/TURN message with the same bounded, tolerant behavior as Go.
///
/// The declared body length is capped at the supplied bytes; trailing bytes are
/// ignored. Truncated attributes terminate parsing without discarding earlier
/// attributes, and duplicate attribute types replace earlier values.
pub fn parse_message(bytes: &[u8]) -> Option<TurnMessage> {
    if bytes.len() < HEADER_LEN || bytes[0] & 0xc0 != 0 {
        return None;
    }
    if read_u32(bytes, 4) != MAGIC_COOKIE {
        return None;
    }

    let mut message = TurnMessage {
        message_type: read_u16(bytes, 0),
        transaction_id: bytes[8..20]
            .try_into()
            .expect("STUN header slice is exactly 12 bytes"),
        attributes: BTreeMap::new(),
        error_code: 0,
        error_reason: String::new(),
    };

    let declared = usize::from(read_u16(bytes, 2));
    let end = (HEADER_LEN + declared).min(bytes.len());
    let mut offset = HEADER_LEN;
    while offset + 4 <= end {
        let attribute_type = read_u16(bytes, offset);
        let attribute_length = usize::from(read_u16(bytes, offset + 2));
        if offset + 4 + attribute_length > end {
            break;
        }
        let value = &bytes[offset + 4..offset + 4 + attribute_length];
        message.attributes.insert(attribute_type, value.to_vec());
        if attribute_type == ATTR_ERROR_CODE && attribute_length >= 4 {
            message.error_code = i32::from(value[2] & 0x07) * 100 + i32::from(value[3]);
            if attribute_length > 4 {
                message.error_reason = String::from_utf8_lossy(&value[4..]).into_owned();
            }
        }
        offset += 4 + ((attribute_length + 3) & !3);
    }
    Some(message)
}

/// TURN REST long-term credential key: MD5(username:realm:password).
pub fn long_term_key(username: &str, realm: &str, password: &str) -> [u8; 16] {
    let mut hash = Md5::new();
    hash.update(username.as_bytes());
    hash.update(b":");
    hash.update(realm.as_bytes());
    hash.update(b":");
    hash.update(password.as_bytes());
    hash.finalize().into()
}

/// HMAC-SHA1 used by MESSAGE-INTEGRITY.
pub fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut mac = HmacSha1::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// Encode an XOR-RELAYED/XOR-PEER/XOR-MAPPED address value (without the
/// attribute header). Go normalizes IPv4-mapped IPv6 addresses to IPv4.
pub fn encode_xor_address(address: SocketAddr, transaction_id: &[u8; 12]) -> Vec<u8> {
    let (family, octets) = match address.ip() {
        IpAddr::V4(ip) => (1, AddressOctets::V4(ip.octets())),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => (1, AddressOctets::V4(ip.octets())),
            None => (2, AddressOctets::V6(ip.octets())),
        },
    };
    let mut output = Vec::with_capacity(if family == 1 { 8 } else { 20 });
    output.push(0);
    output.push(family);
    let xor_port = (address.port() ^ (MAGIC_COOKIE >> 16) as u16).to_be_bytes();
    output.extend_from_slice(&xor_port);
    match octets {
        AddressOctets::V4(octets) => {
            let address = u32::from_be_bytes(octets) ^ MAGIC_COOKIE;
            output.extend_from_slice(&address.to_be_bytes());
        }
        AddressOctets::V6(octets) => {
            for (index, byte) in octets.into_iter().enumerate() {
                let mask = if index < 4 {
                    MAGIC_COOKIE.to_be_bytes()[index]
                } else {
                    transaction_id[index - 4]
                };
                output.push(byte ^ mask);
            }
        }
    }
    output
}

/// Decode an XOR address value. Unknown families and short/malformed values
/// return `None`, matching Go `stdTurnDecodeXorAddress`.
pub fn decode_xor_address(value: &[u8], transaction_id: &[u8; 12]) -> Option<SocketAddr> {
    if value.len() < 8 || value[0] != 0 {
        return None;
    }
    let port = read_u16(value, 2) ^ (MAGIC_COOKIE >> 16) as u16;
    match value[1] {
        1 => {
            let address = read_u32(value, 4) ^ MAGIC_COOKIE;
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(address)), port))
        }
        2 if value.len() >= 20 => {
            let mut octets = [0; 16];
            for (index, byte) in octets.iter_mut().enumerate() {
                let mask = if index < 4 {
                    MAGIC_COOKIE.to_be_bytes()[index]
                } else {
                    transaction_id[index - 4]
                };
                *byte = value[4 + index] ^ mask;
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ChannelDataCodec {
    pub channel: u16,
}

impl ChannelDataCodec {
    pub const fn new(channel: u16) -> Self {
        Self { channel }
    }

    /// Wrap a frame in the four-byte RFC 5766 ChannelData header.
    pub fn encode(&self, frame: &[u8]) -> Vec<u8> {
        let mut output = Vec::with_capacity(4 + frame.len());
        output.extend_from_slice(&self.channel.to_be_bytes());
        output.extend_from_slice(&(frame.len() as u16).to_be_bytes());
        output.extend_from_slice(frame);
        output
    }

    /// Decode ChannelData for this exact channel. Rejects short packets,
    /// out-of-range/foreign channels, and declared payloads longer than the
    /// supplied bytes. Extra trailing bytes are ignored.
    pub fn decode(&self, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() < 4 {
            return None;
        }
        let channel = read_u16(packet, 0);
        if !(CHANNEL_BASE..=CHANNEL_MAX).contains(&channel) || channel != self.channel {
            return None;
        }
        let payload_length = usize::from(read_u16(packet, 2));
        if 4 + payload_length > packet.len() {
            return None;
        }
        Some(packet[4..4 + payload_length].to_vec())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCredential {
    pub host: String,
    pub port: i32,
    pub username: String,
    pub password: String,
    // Go 缺键退零值，不能整份丢弃
    #[serde(default)]
    pub expire: i64,
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

enum AddressOctets {
    V4([u8; 4]),
    V6([u8; 16]),
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TX_ID: [u8; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];

    fn allocate_builder() -> MessageBuilder {
        let mut builder = MessageBuilder::with_transaction_id(MT_ALLOCATE_REQUEST, TX_ID);
        builder.put_u32(ATTR_REQUESTED_TRANSPORT, TRANSPORT_UDP << 24);
        builder.put_str(ATTR_USERNAME, "u");
        builder.put_str(ATTR_REALM, "r");
        builder.put_str(ATTR_NONCE, "n-1");
        builder.put_str(ATTR_SOFTWARE, "voxlink");
        builder
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn allocate_golden() -> String {
        concat!(
            "0003004c2112a4420102030405060708090a0b0c",
            "0019000411000000",
            "0006000175000000",
            "0014000172000000",
            "001500036e2d3100",
            "80220007766f786c696e6b00",
            "00080014267820021e83ec87b7a7552318c49ad1466d",
            "89fa80280004d7dbcad6"
        )
        .to_owned()
    }

    fn hex_to_bytes(value: &str) -> Vec<u8> {
        value
            .as_bytes()
            .chunks_exact(2)
            .map(|pair| {
                let text = std::str::from_utf8(pair).unwrap();
                u8::from_str_radix(text, 16).unwrap()
            })
            .collect()
    }

    #[test]
    fn long_term_credentials_match_rfc_and_go() {
        assert_eq!(
            hex(&long_term_key("1789000000:alice", "voxlink", "s3cr3t")),
            "d2bf0cb411e2864309a22f2b413113dd"
        );
        assert_eq!(
            hex(&long_term_key("u", "r", "p")),
            "44add22b6f3179b751eafd68ee370f7d"
        );
        assert_eq!(
            long_term_key("", "", ""),
            <[u8; 16]>::from(Md5::digest(b"::"))
        );
    }

    #[test]
    fn hmac_sha1_matches_rfc2202_vector() {
        let key = hex_to_bytes("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b");
        assert_eq!(
            hex(&hmac_sha1(&key, b"Hi There")),
            "b617318655057264e28bc0b6fb378c8ef146be00"
        );
    }

    #[test]
    fn unauthenticated_allocate_matches_go_golden_bytes() {
        let mut builder = MessageBuilder::with_transaction_id(MT_ALLOCATE_REQUEST, TX_ID);
        builder.put_u32(ATTR_REQUESTED_TRANSPORT, TRANSPORT_UDP << 24);
        builder.put_str(ATTR_SOFTWARE, "voxlink");
        assert_eq!(
            hex(&builder.build(None)),
            concat!(
                "000300142112a4420102030405060708090a0b0c",
                "0019000411000000",
                "80220007766f786c696e6b00"
            )
        );
    }

    #[test]
    fn authenticated_allocate_matches_go_golden_bytes() {
        let key = long_term_key("u", "r", "p");
        let builder = allocate_builder();
        let packet = builder.build(Some(&key));
        assert_eq!(hex(&packet), allocate_golden());
        // Independently recompute Go's MI input with the corrected u32
        // REQUESTED-TRANSPORT encoding, to keep the golden anchored to RFC/Go.
        let mi_offset = packet.len() - FINGERPRINT_LEN - MESSAGE_INTEGRITY_LEN;
        let mut signed = packet[..mi_offset].to_vec();
        let signed_length = signed.len() - HEADER_LEN + MESSAGE_INTEGRITY_LEN;
        signed[2..4].copy_from_slice(&(signed_length as u16).to_be_bytes());
        assert_eq!(
            &packet[mi_offset + 4..packet.len() - FINGERPRINT_LEN],
            hmac_sha1(&key, &signed)
        );
        let parsed = parse_message(&packet).unwrap();
        assert_eq!(parsed.message_type, MT_ALLOCATE_REQUEST);
        assert_eq!(parsed.transaction_id, TX_ID);
        assert_eq!(parsed.attr(ATTR_USERNAME), Some(b"u".as_slice()));
        assert_eq!(parsed.attr(ATTR_REALM), Some(b"r".as_slice()));
        assert_eq!(parsed.attr(ATTR_NONCE), Some(b"n-1".as_slice()));
        assert_eq!(parsed.attr(ATTR_SOFTWARE), Some(b"voxlink".as_slice()));
        assert_eq!(
            parsed.attr(ATTR_REQUESTED_TRANSPORT).unwrap(),
            [0x11, 0, 0, 0]
        );
        assert_eq!(read_u16(&packet, 2) % 4, 0);
    }

    #[test]
    fn message_integrity_uses_length_through_mi_not_fingerprint() {
        let packet = allocate_builder().build(Some(&long_term_key("u", "r", "p")));
        let fingerprint_offset = packet.len() - FINGERPRINT_LEN;
        let integrity_offset = fingerprint_offset - MESSAGE_INTEGRITY_LEN;
        let integrity = &packet[integrity_offset + 4..fingerprint_offset];
        assert_eq!(integrity.len(), 20);

        let mut signed = packet[..integrity_offset].to_vec();
        let signed_length = signed.len() - HEADER_LEN + MESSAGE_INTEGRITY_LEN;
        signed[2..4].copy_from_slice(&(signed_length as u16).to_be_bytes());
        assert_eq!(integrity, hmac_sha1(&long_term_key("u", "r", "p"), &signed));
        assert_eq!(read_u16(&packet, 2) as usize, packet.len() - HEADER_LEN);
    }

    #[test]
    fn fingerprint_is_crc32_ieee_through_fp_attribute_xor_stun() {
        let packet = allocate_builder().build(Some(&long_term_key("u", "r", "p")));
        let offset = packet.len() - FINGERPRINT_LEN;
        assert_eq!(read_u16(&packet, offset), ATTR_FINGERPRINT);
        assert_eq!(read_u16(&packet, offset + 2), 4);
        assert_eq!(
            read_u32(&packet, offset + 4),
            hash(&packet[..offset]) ^ FINGERPRINT_XOR
        );
    }

    #[test]
    fn error_code_and_reason_match_go_parser() {
        let mut builder = MessageBuilder::with_transaction_id(MT_ALLOCATE_ERROR, TX_ID);
        builder.put(ATTR_ERROR_CODE, &[0, 0, 4, 1, b'4', b'0', b'1']);
        let parsed = parse_message(&builder.build(None)).unwrap();
        assert_eq!(parsed.message_type, MT_ALLOCATE_ERROR);
        assert_eq!(parsed.error_code, 401);
        assert_eq!(parsed.error_reason, "401");

        let mut builder = MessageBuilder::with_transaction_id(MT_REFRESH_ERROR, TX_ID);
        builder.put(ATTR_ERROR_CODE, &[0, 0, 4, 38]);
        let parsed = parse_message(&builder.build(None)).unwrap();
        assert_eq!(parsed.error_code, 438);
        assert!(parsed.error_reason.is_empty());

        let mut builder = MessageBuilder::with_transaction_id(MT_ALLOCATE_ERROR, TX_ID);
        builder.put(ATTR_ERROR_CODE, &[0, 0, 5, 7]);
        assert_eq!(parse_message(&builder.build(None)).unwrap().error_code, 507);
    }

    #[test]
    fn parser_rejects_non_stun_short_and_wrong_cookie() {
        assert_eq!(parse_message(&[0x40, 0, 0, 4, 1, 2, 3, 4]), None);
        assert_eq!(parse_message(&[0, 1, 0, 0]), None);
        let mut packet =
            MessageBuilder::with_transaction_id(MT_ALLOCATE_REQUEST, TX_ID).build(None);
        packet[4] ^= 1;
        assert_eq!(parse_message(&packet), None);

        let mut bad_class = MessageBuilder::with_transaction_id(0x8001, TX_ID).build(None);
        assert!(parse_message(&bad_class).is_none());
        bad_class[0] = 0x40;
        assert!(parse_message(&bad_class).is_none());
        bad_class[0] = 0x00;
        assert!(parse_message(&bad_class).is_some());
    }

    #[test]
    fn parser_caps_declared_length_and_keeps_complete_attributes() {
        let mut builder = MessageBuilder::with_transaction_id(MT_ALLOCATE_REQUEST, TX_ID);
        builder.put_str(ATTR_USERNAME, "alice");
        builder.put_u32(ATTR_LIFETIME, 600);
        let mut packet = builder.build(None);
        let declared = read_u16(&packet, 2);
        packet[2..4].copy_from_slice(&(declared - 4).to_be_bytes());
        let parsed = parse_message(&packet).unwrap();
        assert_eq!(parsed.attr(ATTR_USERNAME), Some(b"alice".as_slice()));
        assert_eq!(parsed.attr(ATTR_LIFETIME), None);
        assert_eq!(parsed.attr(ATTR_FINGERPRINT), None);

        let mut oversized = builder.build(None);
        oversized[2..4].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(parse_message(&oversized).is_some());

        let mut trailing = builder.build(None);
        trailing.extend_from_slice(b"ignored trailing bytes");
        assert_eq!(
            parse_message(&trailing).unwrap().message_type,
            MT_ALLOCATE_REQUEST
        );

        let mut truncated = builder.build(None);
        truncated.truncate(truncated.len() - 1);
        assert_eq!(
            parse_message(&truncated).unwrap().attr(ATTR_USERNAME),
            Some(b"alice".as_slice())
        );
        assert_eq!(
            parse_message(&truncated).unwrap().attr(ATTR_FINGERPRINT),
            None
        );
    }

    #[test]
    fn duplicate_attributes_replace_earlier_values() {
        let mut builder = MessageBuilder::with_transaction_id(MT_ALLOCATE_REQUEST, TX_ID);
        builder.put_str(ATTR_USERNAME, "first");
        builder.put_str(ATTR_USERNAME, "second");
        let parsed = parse_message(&builder.build(None)).unwrap();
        assert_eq!(parsed.attr(ATTR_USERNAME), Some(b"second".as_slice()));
    }

    #[test]
    fn xor_ipv4_matches_go_golden_bytes_and_roundtrip() {
        let address = "203.0.113.7:41240".parse().unwrap();
        let mut builder = MessageBuilder::with_transaction_id(MT_CHANNEL_BIND_REQUEST, TX_ID);
        builder.put_xor_address(ATTR_XOR_PEER_ADDRESS, address);
        assert_eq!(
            hex(&encode_xor_address(address, &TX_ID)),
            "0001800aea12d545"
        );
        let parsed = parse_message(&builder.build(None)).unwrap();
        assert_eq!(
            decode_xor_address(
                parsed.attr(ATTR_XOR_PEER_ADDRESS).unwrap(),
                &parsed.transaction_id
            ),
            Some(address)
        );
        assert_eq!(
            hex(&encode_xor_address(
                "198.51.100.7:40000".parse().unwrap(),
                &TX_ID
            )),
            "0001bd52e721c045"
        );
    }

    #[test]
    fn xor_ipv6_uses_cookie_plus_transaction_id_and_roundtrips() {
        // Go uses net.ParseIP("2001:db8::1").To16() followed by port 40001:
        // the IPv6 address itself remains ::1, without embedding the port.
        let expected = hex_to_bytes("0002bd530113a9fa0102030405060708090a0b0d");
        let go_address: SocketAddr = "[2001:db8::1]:40001".parse().unwrap();
        assert_eq!(decode_xor_address(&expected, &TX_ID), Some(go_address));
        assert_eq!(
            encode_xor_address("[2001:db8::1]:40001".parse().unwrap(), &TX_ID),
            expected
        );

        let with_mapped_ipv4 = "[::ffff:203.0.113.7]:41240".parse().unwrap();
        assert_eq!(
            encode_xor_address(with_mapped_ipv4, &TX_ID),
            encode_xor_address("203.0.113.7:41240".parse().unwrap(), &TX_ID)
        );
    }

    #[test]
    fn xor_address_rejects_malformed_values() {
        assert_eq!(decode_xor_address(&[], &TX_ID), None);
        assert_eq!(decode_xor_address(&[0, 3, 0, 0, 1, 2, 3, 4], &TX_ID), None);
        assert_eq!(decode_xor_address(&[1, 1, 0, 0, 1, 2, 3, 4], &TX_ID), None);
        assert_eq!(decode_xor_address(&[0, 2, 0, 0, 1, 2, 3, 4], &TX_ID), None);
        assert_eq!(decode_xor_address(&[0, 1, 0, 0, 1, 2, 3], &TX_ID), None);
        assert_eq!(
            decode_xor_address(
                &hex_to_bytes("0002bd530113a9fa0102030405060708090a0b"),
                &TX_ID
            ),
            None
        );
    }

    #[test]
    fn channel_data_matches_go_golden_bytes_and_preserves_rudp() {
        let codec = ChannelDataCodec::new(CHANNEL_BASE);
        let frame = [0x56, 0x4c, 8, 0, 0, 0, 0, 0, 0, 0, 0];
        let packet = codec.encode(&frame);
        assert_eq!(hex(&packet), "4000000b564c080000000000000000");
        assert_eq!(codec.decode(&packet), Some(frame.to_vec()));

        let rudp = crate::protocol::rudp::encode_frame(&crate::protocol::rudp::RudpFrame::data(
            7,
            3,
            b"mc-handshake",
        ));
        let packet = codec.encode(&rudp);
        let unwrapped = codec.decode(&packet).unwrap();
        assert_eq!(unwrapped, rudp);
        let decoded = crate::protocol::rudp::decode_frame(&unwrapped).unwrap();
        assert_eq!(decoded.frame_type, crate::protocol::rudp::RUDP_TYPE_DATA);
        assert_eq!(decoded.seq, 7);
    }

    #[test]
    fn channel_data_rejects_foreign_invalid_and_truncated_packets() {
        let codec = ChannelDataCodec::new(CHANNEL_BASE);
        let packet = codec.encode(&[1, 2, 3]);
        assert_eq!(ChannelDataCodec::new(0x4001).decode(&packet), None);
        assert_eq!(ChannelDataCodec::new(0x4000).decode(&[0x40, 0]), None);
        assert_eq!(ChannelDataCodec::new(0x3fff).decode(&packet), None);
        assert_eq!(ChannelDataCodec::new(0x8000).decode(&packet), None);
        assert_eq!(
            ChannelDataCodec::new(0x4000).decode(&[0, 1, 0, 4, 1, 2, 3, 4]),
            None
        );

        let mut bad_length = packet;
        bad_length[2..4].copy_from_slice(&4u16.to_be_bytes());
        assert_eq!(codec.decode(&bad_length), None);
    }

    #[test]
    fn channel_data_ignores_trailing_bytes_and_accepts_empty_payload() {
        let codec = ChannelDataCodec::new(CHANNEL_BASE);
        let mut packet = codec.encode(&[1, 2]);
        packet.extend_from_slice(&[3, 4]);
        assert_eq!(codec.decode(&packet), Some(vec![1, 2]));
        assert_eq!(codec.decode(&codec.encode(&[])), Some(Vec::new()));
        assert!(ChannelDataCodec::new(CHANNEL_MAX)
            .decode(&ChannelDataCodec::new(CHANNEL_MAX).encode(&[9]))
            .is_some());
    }

    #[test]
    fn create_permission_and_channel_bind_build_with_peer_addresses() {
        let peer = "203.0.113.7:41240".parse().unwrap();
        let permission_peer = "203.0.113.7:0".parse().unwrap();
        let key = long_term_key("1789000000:alice", "voxlink", "s3cr3t");

        let mut permission =
            MessageBuilder::with_transaction_id(MT_CREATE_PERMISSION_REQUEST, TX_ID);
        permission.put_str(ATTR_USERNAME, "1789000000:alice");
        permission.put_str(ATTR_REALM, "voxlink");
        permission.put_str(ATTR_NONCE, "nonce-1");
        permission.put_xor_address(ATTR_XOR_PEER_ADDRESS, permission_peer);
        let packet = permission.build(Some(&key));
        let parsed = parse_message(&packet).unwrap();
        assert_eq!(parsed.message_type, MT_CREATE_PERMISSION_REQUEST);
        assert_eq!(
            decode_xor_address(parsed.attr(ATTR_XOR_PEER_ADDRESS).unwrap(), &TX_ID),
            Some(permission_peer)
        );
        assert_eq!(read_u16(&packet, 2) as usize, packet.len() - HEADER_LEN);

        let mut bind = MessageBuilder::with_transaction_id(MT_CHANNEL_BIND_REQUEST, TX_ID);
        bind.put_str(ATTR_USERNAME, "1789000000:alice");
        bind.put_str(ATTR_REALM, "voxlink");
        bind.put_str(ATTR_NONCE, "nonce-1");
        bind.put(ATTR_CHANNEL_NUMBER, &CHANNEL_BASE.to_be_bytes());
        bind.put_xor_address(ATTR_XOR_PEER_ADDRESS, peer);
        let parsed = parse_message(&bind.build(Some(&key))).unwrap();
        assert_eq!(parsed.message_type, MT_CHANNEL_BIND_REQUEST);
        assert_eq!(parsed.attr(ATTR_CHANNEL_NUMBER).unwrap(), &[0x40, 0]);
        assert_eq!(
            decode_xor_address(parsed.attr(ATTR_XOR_PEER_ADDRESS).unwrap(), &TX_ID),
            Some(peer)
        );
    }

    #[test]
    fn refresh_builds_lifetime_and_authentication() {
        let key = long_term_key("u", "r", "p");
        let mut builder = MessageBuilder::with_transaction_id(MT_REFRESH_REQUEST, TX_ID);
        builder.put_str(ATTR_USERNAME, "u");
        builder.put_str(ATTR_REALM, "r");
        builder.put_str(ATTR_NONCE, "n-1");
        builder.put_u32(ATTR_LIFETIME, 0);
        let packet = builder.build(Some(&key));
        let parsed = parse_message(&packet).unwrap();
        assert_eq!(parsed.attr(ATTR_LIFETIME), Some([0, 0, 0, 0].as_slice()));
        assert_eq!(parsed.attr(ATTR_MESSAGE_INTEGRITY).unwrap().len(), 20);
        assert_eq!(parsed.attr(ATTR_FINGERPRINT).unwrap().len(), 4);
    }

    #[test]
    fn transaction_id_is_random_and_settable() {
        let mut first = MessageBuilder::new(MT_ALLOCATE_REQUEST);
        let second = MessageBuilder::new(MT_ALLOCATE_REQUEST);
        assert_eq!(first.transaction_id().len(), 12);
        assert_ne!(first.transaction_id(), second.transaction_id());
        first.set_transaction_id(TX_ID);
        assert_eq!(first.transaction_id(), &TX_ID);
    }

    #[test]
    fn credential_json_uses_go_field_names() {
        let credential = TurnCredential {
            host: "turn.example".into(),
            port: 3478,
            username: "u".into(),
            password: "p".into(),
            expire: 123,
        };
        let encoded = serde_json::to_value(&credential).unwrap();
        assert_eq!(
            encoded,
            json!({"host":"turn.example","port":3478,"username":"u","password":"p","expire":123})
        );
        let decoded: TurnCredential = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, credential);
    }
}
