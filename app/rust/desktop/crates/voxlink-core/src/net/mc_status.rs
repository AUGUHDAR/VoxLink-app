//! mc_status.rs — MC 服务器列表探测（status ping）的本地应答。
//!
//! 为什么要本地应答：模组房主侧的中继腿是"一条传输只承载一条 MC 会话"，
//! 会话一结束整条传输就被房主关掉（P2PBridge.startUdpHostBridgeForClient 注释：
//! legacy 载体，桥死即关传输）。而 MC 客户端在点"加入服务器"之前**必定**先发一条
//! status 请求（服务器列表 ping）。旧形态让这条 ping 白白吃掉唯一的一条腿，
//! 等到真正的登录连接到来时已经没有腿可用——这正是"应用端从来没进去过"的直接原因。
//!
//! 这里把 status 请求在本地应答掉（不碰载具），并在 ping 之后顺手预热一条新腿，
//! 玩家 ping 完 → 点加入，载具已经就绪，登录一次就能进。

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// 读首个包（握手）的预算：正常客户端毫秒级到达。
pub const PEEK_TIMEOUT: Duration = Duration::from_millis(2000);
/// status 应答整段的预算。
pub const STATUS_TIMEOUT: Duration = Duration::from_millis(1500);

/// 首包探测结果。
pub enum Probe {
    /// 1.7+ 握手：`raw` 是完整的第一包（含长度前缀），登录时要原样补发给载具。
    Handshake {
        protocol: i32,
        next_state: i32,
        raw: Vec<u8>,
    },
    /// 老版（1.6 及以前）0xFE 探测。
    Legacy,
    /// 不是 MC 协议 / 读失败：`buffered` 是已经读掉的字节，必须原样补发给载具。
    Unknown { buffered: Vec<u8> },
}

const MAX_HANDSHAKE_LEN: i64 = 8192;

fn bad(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.to_owned())
}

/// 握手里的地址应当是主机名/IP（允许 BungeeCord 的 \0 后缀，以及 Forge/NeoForge 的
/// `\0FML\0` / `\0FML2\0` / `\0` + JSON 声明——这些都是合法 MC 握手的服务器地址尾巴）。
fn plausible_address(address: &str) -> bool {
    !address.is_empty()
        && address.len() <= 255
        && address
            .bytes()
            .all(|b| b == 0 || (0x20..=0x7E).contains(&b) || b >= 0x80)
}

async fn read_varint(reader: &mut TcpStream) -> std::io::Result<(i64, Vec<u8>)> {
    let mut value: i64 = 0;
    let mut shift = 0;
    let mut raw = Vec::with_capacity(5);
    loop {
        let byte = reader.read_u8().await?;
        raw.push(byte);
        value |= ((byte & 0x7F) as i64) << shift;
        if byte & 0x80 == 0 {
            return Ok((value, raw));
        }
        shift += 7;
        if shift > 35 {
            return Err(bad("varint too long"));
        }
    }
}

fn parse_varint(buf: &[u8], cur: &mut usize) -> std::io::Result<i64> {
    let mut value: i64 = 0;
    let mut shift = 0;
    loop {
        if *cur >= buf.len() {
            return Err(bad("varint truncated"));
        }
        let byte = buf[*cur];
        *cur += 1;
        value |= ((byte & 0x7F) as i64) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift > 35 {
            return Err(bad("varint too long"));
        }
    }
}

fn parse_string(buf: &[u8], cur: &mut usize) -> std::io::Result<String> {
    let len = parse_varint(buf, cur)?;
    if len < 0 || *cur + len as usize > buf.len() {
        return Err(bad("string truncated"));
    }
    let text = String::from_utf8_lossy(&buf[*cur..*cur + len as usize]).into_owned();
    *cur += len as usize;
    Ok(text)
}

/// 探测首包：握手 / 老版探测 / 非 MC 流量。
///
/// 判定必须**先看再读**：非 MC 流量（比如测试里的裸字节流）不能被吃掉，
/// 否则转发出去的内容就缺了开头几个字节。
pub async fn peek_handshake(conn: &mut TcpStream) -> Probe {
    // TCP 可能只先到 1 个字节：必须等到至少 2 字节再做判定，
    // 否则会把合法的 MC 握手当成"未知流量"直接转给载具（列表 ping 又把腿吃掉了）。
    let mut head = [0u8; 2];
    let started = std::time::Instant::now();
    let head_len = loop {
        match conn.peek(&mut head).await {
            Ok(count) if count >= 2 => break count,
            Ok(count) => {
                if started.elapsed() >= PEEK_TIMEOUT {
                    break count;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(_) => {
                return Probe::Unknown {
                    buffered: Vec::new(),
                }
            }
        }
    };
    if head_len >= 1 && head[0] == 0xFE {
        return Probe::Legacy;
    }
    if head_len < 2 {
        return Probe::Unknown {
            buffered: Vec::new(),
        };
    }
    // 单字节长度时，第二个字节必须是 packet id 0（握手）。
    // 这一条就能把 "hello"/"GET " 这类裸流量挡在外面，一个字节都不用读走。
    if head[0] & 0x80 == 0 && head[1] != 0 {
        return Probe::Unknown {
            buffered: Vec::new(),
        };
    }
    let parsed = tokio::time::timeout(PEEK_TIMEOUT, async {
        let (len, mut raw) = read_varint(conn).await?;
        if !(1..=MAX_HANDSHAKE_LEN).contains(&len) {
            return Ok::<(Vec<u8>, Option<(i32, i32)>), std::io::Error>((raw, None));
        }
        let mut body = vec![0u8; len as usize];
        conn.read_exact(&mut body).await?;
        raw.extend_from_slice(&body);
        let mut cur = 0usize;
        let fields = {
            let body_ref = &body;
            let parse = |cur: &mut usize| -> std::io::Result<(i32, i32)> {
                let packet_id = parse_varint(body_ref, cur)?;
                if packet_id != 0 {
                    return Err(bad("not a handshake"));
                }
                let protocol = parse_varint(body_ref, cur)? as i32;
                let address = parse_string(body_ref, cur)?;
                if *cur + 2 > body_ref.len() {
                    return Err(bad("handshake truncated at port"));
                }
                let _port = u16::from_be_bytes([body_ref[*cur], body_ref[*cur + 1]]);
                *cur += 2;
                let next_state = parse_varint(body_ref, cur)? as i32;
                if !(0..=2000).contains(&protocol) || !plausible_address(&address) {
                    return Err(bad("implausible handshake"));
                }
                if !(1..=3).contains(&next_state) {
                    return Err(bad("implausible next_state"));
                }
                Ok((protocol, next_state))
            };
            parse(&mut cur).ok()
        };
        Ok::<(Vec<u8>, Option<(i32, i32)>), std::io::Error>((raw, fields))
    })
    .await;
    match parsed {
        Ok(Ok((raw, Some((protocol, next_state))))) => Probe::Handshake {
            protocol,
            next_state,
            raw,
        },
        Ok(Ok((buffered, None))) => Probe::Unknown { buffered },
        Ok(Err(_)) | Err(_) => Probe::Unknown {
            buffered: Vec::new(),
        },
    }
}

fn write_varint(out: &mut Vec<u8>, mut value: i64) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return;
        }
    }
}

fn frame(packet_id: i32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(payload.len() + 5);
    write_varint(&mut body, packet_id as i64);
    body.extend_from_slice(payload);
    let mut out = Vec::with_capacity(body.len() + 5);
    write_varint(&mut out, body.len() as i64);
    out.extend_from_slice(&body);
    out
}

fn status_json(protocol: i32) -> String {
    format!(
        "{{\"version\":{{\"name\":\"VoxLink\",\"protocol\":{protocol}}},\
\"players\":{{\"max\":20,\"online\":0}},\
\"description\":{{\"text\":\"§aVoxLink 已就绪§r\\n§7点「加入服务器」即可进入\"}}}}"
    )
}

/// 本地应答 status 请求：状态 JSON + ping/pong，不消耗任何载具。
pub async fn answer_status(conn: &mut TcpStream, protocol: i32) {
    let _ = tokio::time::timeout(STATUS_TIMEOUT, async {
        // 1) status request（0x00，空载荷）
        let (len, _) = read_varint(conn).await?;
        if len > 0 {
            let mut body = vec![0u8; len as usize];
            conn.read_exact(&mut body).await?;
        }
        // 2) status response
        let json = status_json(protocol);
        let mut payload = Vec::with_capacity(json.len() + 5);
        write_varint(&mut payload, json.len() as i64);
        payload.extend_from_slice(json.as_bytes());
        conn.write_all(&frame(0, &payload)).await?;
        conn.flush().await?;
        // 3) ping（0x01 + i64）→ pong 原样回
        let (len, _) = read_varint(conn).await?;
        let mut body = vec![0u8; len.max(0) as usize];
        conn.read_exact(&mut body).await?;
        let mut cur = 0usize;
        if parse_varint(&body, &mut cur).unwrap_or(-1) == 1 && body.len() >= cur + 8 {
            let stamp = &body[cur..cur + 8];
            conn.write_all(&frame(1, stamp)).await?;
            conn.flush().await?;
        }
        Ok::<(), std::io::Error>(())
    })
    .await;
    let _ = conn.shutdown().await;
}

/// 老版 0xFE 探测的应答（1.6 及以前）。
pub async fn answer_legacy(conn: &mut TcpStream) {
    let text = "§1\u{0}127\u{0}§aVoxLink 已就绪\u{0}0\u{0}20";
    let mut payload = vec![0xFFu8];
    let units: Vec<u16> = text.encode_utf16().collect();
    payload.extend_from_slice(&((units.len() as u16).to_be_bytes()));
    for unit in units {
        payload.extend_from_slice(&unit.to_be_bytes());
    }
    let _ = tokio::time::timeout(STATUS_TIMEOUT, async {
        let _ = conn.write_all(&payload).await;
        let _ = conn.flush().await;
        let _ = conn.shutdown().await;
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    fn handshake(protocol: i32, next_state: i32) -> Vec<u8> {
        let mut payload = Vec::new();
        write_varint(&mut payload, protocol as i64);
        let address = b"127.0.0.1";
        write_varint(&mut payload, address.len() as i64);
        payload.extend_from_slice(address);
        payload.extend_from_slice(&25565u16.to_be_bytes());
        write_varint(&mut payload, next_state as i64);
        frame(0, &payload)
    }

    async fn read_frame(conn: &mut TcpStream) -> (i64, Vec<u8>) {
        let (len, _) = read_varint(conn).await.expect("frame length");
        let mut body = vec![0u8; len as usize];
        conn.read_exact(&mut body).await.expect("frame body");
        let mut cur = 0usize;
        let id = parse_varint(&body, &mut cur).expect("packet id");
        (id, body[cur..].to_vec())
    }

    #[tokio::test]
    async fn peek_parses_login_handshake_and_keeps_raw() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let raw_expected = handshake(766, 2);
        let raw_for_client = raw_expected.clone();
        let client = tokio::spawn(async move {
            let mut conn = TcpStream::connect(addr).await.unwrap();
            conn.write_all(&raw_for_client).await.unwrap();
            conn.flush().await.unwrap();
            // 保持连接，等服务端读完
            tokio::time::sleep(Duration::from_millis(300)).await;
        });
        let (mut server, _) = listener.accept().await.unwrap();
        match peek_handshake(&mut server).await {
            Probe::Handshake {
                protocol,
                next_state,
                raw,
            } => {
                assert_eq!(protocol, 766);
                assert_eq!(next_state, 2);
                // 首包必须原样保留：登录时要补发进载具
                assert_eq!(raw, raw_expected);
            }
            _ => panic!("expected handshake probe"),
        }
        client.await.unwrap();
    }

    #[test]
    fn modded_handshake_address_suffix_is_still_mc_handshake() {
        // Forge/NeoForge 会在地址后带 \0FML2\0 或 \0+JSON；旧白名单会把它们误判成非 MC 流量，
        // 导致服务器列表 ping 被原样转发去消耗模组房主的单会话腿。
        for suffix in ["\0FML\0", "\0FML2\0", "\0{\"s\":\"1\"}"] {
            let address = format!("127.0.0.1{suffix}");
            let mut payload = Vec::new();
            write_varint(&mut payload, 766);
            write_varint(&mut payload, address.len() as i64);
            payload.extend_from_slice(address.as_bytes());
            payload.extend_from_slice(&25565u16.to_be_bytes());
            write_varint(&mut payload, 1);
            let raw = frame(0, &payload);
            let mut cur = 0usize;
            let len = parse_varint(&raw, &mut cur).unwrap();
            assert_eq!(len as usize, raw.len() - cur);
            let mut cur = 1usize;
            assert_eq!(parse_varint(&raw, &mut cur).unwrap(), 0);
            assert_eq!(parse_varint(&raw, &mut cur).unwrap(), 766);
            let parsed = parse_string(&raw, &mut cur).unwrap();
            assert_eq!(parsed, address);
            assert!(
                plausible_address(&parsed),
                "suffix={suffix:?} 必须被识别为合法 MC 握手地址"
            );
        }
    }

    #[tokio::test]
    async fn status_ping_is_answered_locally() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::spawn(async move {
            let mut conn = TcpStream::connect(addr).await.unwrap();
            conn.write_all(&handshake(766, 1)).await.unwrap();
            conn.write_all(&frame(0, &[])).await.unwrap(); // status request
            conn.flush().await.unwrap();
            let (id, payload) = read_frame(&mut conn).await;
            assert_eq!(id, 0, "status response packet id");
            let mut cur = 0usize;
            let json = parse_string(&payload, &mut cur).unwrap();
            assert!(json.contains("VoxLink"), "status json: {json}");
            // ping/pong 原样回
            let stamp = [1u8, 2, 3, 4, 5, 6, 7, 8];
            let mut ping = Vec::new();
            ping.extend_from_slice(&stamp);
            conn.write_all(&frame(1, &ping)).await.unwrap();
            conn.flush().await.unwrap();
            let (id, payload) = read_frame(&mut conn).await;
            assert_eq!(id, 1, "pong packet id");
            assert_eq!(payload, stamp.to_vec());
        });
        let (mut server, _) = listener.accept().await.unwrap();
        match peek_handshake(&mut server).await {
            Probe::Handshake { next_state, .. } => assert_eq!(next_state, 1),
            _ => panic!("expected handshake probe"),
        }
        answer_status(&mut server, 766).await;
        client.await.unwrap();
    }
}
