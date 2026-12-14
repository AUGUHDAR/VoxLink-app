use hmac::{Hmac, Mac};
use rand::TryRngCore;
use sha2::{Digest, Sha256};

pub const PUNCH_AUTH_TAG: &[u8] = b"VOXLINK-PUNCH-AUTH-V1";

type HmacSha256 = Hmac<Sha256>;

pub fn derive_direct_key(room_code: &str, joiner_client_id: &str) -> Option<[u8; 32]> {
    if room_code.is_empty() || joiner_client_id.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(PUNCH_AUTH_TAG);
    hash.update(room_code.as_bytes());
    hash.update([0]);
    hash.update(joiner_client_id.as_bytes());
    Some(hash.finalize().into())
}

pub fn truncated_4(key: &[u8], buffer: &[u8], offset: usize, length: usize) -> [u8; 4] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    mac.update(&buffer[offset..offset + length]);
    let sum = mac.finalize().into_bytes();
    [sum[0], sum[1], sum[2], sum[3]]
}

pub fn append_trailer_4(key: &[u8], frame: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(frame.len() + 4);
    output.extend_from_slice(frame);
    let tag = truncated_4(key, frame, 2, frame.len() - 2);
    output.extend_from_slice(&tag);
    output
}

pub fn verify_trailer_4(key: &[u8], buffer: &[u8]) -> bool {
    if buffer.len() < 7 {
        return false;
    }
    let expected = truncated_4(key, buffer, 2, buffer.len() - 6);
    let mut difference = 0;
    for index in 0..4 {
        difference |= expected[index] ^ buffer[buffer.len() - 4 + index];
    }
    difference == 0
}

pub fn nonce(buffer: &[u8]) -> u16 {
    u16::from_be_bytes([buffer[3], buffer[4]])
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut output = [0; N];
    rand::rng()
        .try_fill_bytes(&mut output)
        .expect("系统随机源不可用");
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_key_is_sha256_of_protocol_material() {
        let key = derive_direct_key("ABC234", "client-id").unwrap();
        let mut hash = Sha256::new();
        hash.update(b"VOXLINK-PUNCH-AUTH-V1ABC234\0client-id");
        assert_eq!(key.as_slice(), hash.finalize().as_slice());
        assert!(derive_direct_key("", "client-id").is_none());
        assert!(derive_direct_key("ABC234", "").is_none());
    }

    #[test]
    fn trailer_roundtrip_and_tamper_detection() {
        let key = derive_direct_key("ABC234", "client-id").unwrap();
        let frame = [0x56, 0x4c, 1, 0x12, 0x34, 9];
        let packet = append_trailer_4(&key, &frame);
        assert_eq!(packet.len(), frame.len() + 4);
        assert!(verify_trailer_4(&key, &packet));
        let mut tampered = packet;
        tampered[2] ^= 1;
        assert!(!verify_trailer_4(&key, &tampered));
    }

    #[test]
    fn nonce_is_big_endian() {
        assert_eq!(nonce(&[0x56, 0x4c, 1, 0x12, 0x34]), 0x1234);
    }
}
