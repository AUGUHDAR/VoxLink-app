//! RUDP wire codec, byte-compatible with `VoxLink-app/rudp.go`.
//!
//! Frames use the `VL` magic. PUNCH/PUNCH_ACK are special five-byte control
//! packets, DATA has a 13-byte header, and FEC_XOR carries a per-original length
//! table before its XOR payload. Other types (including unknown types) use the
//! ordinary 11-byte header and retain all trailing bytes.

pub const RUDP_TYPE_PUNCH: u8 = 1;
pub const RUDP_TYPE_PUNCH_ACK: u8 = 2;
pub const RUDP_TYPE_DATA: u8 = 3;
pub const RUDP_TYPE_ACK: u8 = 4;
pub const RUDP_TYPE_DISCONNECT: u8 = 7;
pub const RUDP_TYPE_KEEPALIVE: u8 = 8;
pub const RUDP_TYPE_FEC_XOR: u8 = 9;
pub const RUDP_TYPE_RESTART: u8 = 10;
pub const RUDP_TYPE_VOICE: u8 = 11;
pub const RUDP_TYPE_PATH_PROBE: u8 = 12;
pub const RUDP_TYPE_PATH_PROBE_ACK: u8 = 13;
pub const RUDP_PROBE_FRAME_SIZE: usize = 11;

pub const RUDP_HEADER_SIZE: usize = 11;
pub const RUDP_DATA_HEADER_SIZE: usize = 13;
pub const RUDP_FEC_HEADER_SIZE: usize = 14;
pub const RUDP_MAX_PAYLOAD: usize = 1400;
pub const RUDP_TURN_MAX_CHUNK: usize = 1374;
pub const RUDP_FEC_GROUP_SIZE: u32 = 4;
pub const RUDP_RECV_WINDOW: u32 = 128;
pub const RUDP_RECV_BUF_SIZE: usize = 1500;
pub const RUDP_MAGIC: [u8; 2] = [0x56, 0x4c];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RudpFrame {
    pub frame_type: u8,
    pub seq: u32,
    pub ack: u32,
    pub payload: Vec<u8>,
    pub fec_count: usize,
    pub fec_lengths: Vec<usize>,
}

impl RudpFrame {
    pub fn new(frame_type: u8) -> Self {
        Self {
            frame_type,
            ..Self::default()
        }
    }

    pub fn data(seq: u32, ack: u32, payload: impl Into<Vec<u8>>) -> Self {
        Self {
            frame_type: RUDP_TYPE_DATA,
            seq,
            ack,
            payload: payload.into(),
            ..Self::default()
        }
    }

    pub fn fec_xor(
        group_id: u32,
        payload: impl Into<Vec<u8>>,
        fec_count: usize,
        fec_lengths: Vec<usize>,
    ) -> Self {
        Self {
            frame_type: RUDP_TYPE_FEC_XOR,
            seq: group_id,
            payload: payload.into(),
            fec_count,
            fec_lengths,
            ..Self::default()
        }
    }
}

/// Serial number comparison modulo 2^32, matching Go `seqAfter`.
///
/// The half-range boundary is deliberately asymmetric: exactly 2^30-1 and
/// exactly 2^30 are rejected, as is the equal-value case.
pub const fn seq_after(a: u32, b: u32) -> bool {
    (a > b && a - b < 0x3fff_ffff) || (a < b && b - a > 0x3fff_ffff)
}

/// Serial number subtraction modulo 2^32, matching Go `seqDiff`.
pub const fn seq_diff(newer: u32, older: u32) -> u32 {
    newer.wrapping_sub(older)
}

/// Encode one RUDP frame exactly as Go `rudpEncode`.
///
/// Length fields are truncated to 16 bits and the FEC count to 8 bits, as in
/// Go. FEC uses `fec_count` when nonzero, otherwise `fec_lengths.len()`.
/// Callers should keep payloads within `RUDP_MAX_PAYLOAD` and FEC groups within
/// `RUDP_FEC_GROUP_SIZE`; these are transport limits, not codec-side rejections.
pub fn encode_frame(frame: &RudpFrame) -> Vec<u8> {
    match frame.frame_type {
        RUDP_TYPE_PUNCH | RUDP_TYPE_PUNCH_ACK => {
            let mut output = Vec::with_capacity(5);
            output.extend_from_slice(&RUDP_MAGIC);
            output.push(frame.frame_type);
            output.extend_from_slice(&(frame.seq as u16).to_be_bytes());
            output
        }
        RUDP_TYPE_DATA => {
            let mut output = Vec::with_capacity(RUDP_DATA_HEADER_SIZE + frame.payload.len());
            output.extend_from_slice(&RUDP_MAGIC);
            output.push(frame.frame_type);
            output.extend_from_slice(&frame.seq.to_be_bytes());
            output.extend_from_slice(&frame.ack.to_be_bytes());
            output.extend_from_slice(&(frame.payload.len() as u16).to_be_bytes());
            output.extend_from_slice(&frame.payload);
            output
        }
        RUDP_TYPE_FEC_XOR => {
            let count = if frame.fec_count > 0 {
                frame.fec_count
            } else {
                frame.fec_lengths.len()
            };
            let payload_offset = RUDP_FEC_HEADER_SIZE + count * 2;
            let mut output = Vec::with_capacity(payload_offset + frame.payload.len());
            output.extend_from_slice(&RUDP_MAGIC);
            output.push(frame.frame_type);
            output.extend_from_slice(&frame.seq.to_be_bytes());
            output.extend_from_slice(&0u32.to_be_bytes());
            output.extend_from_slice(&(frame.payload.len() as u16).to_be_bytes());
            output.push(count as u8);
            for index in 0..count {
                // A short table is zero-filled. This also mirrors Go's encoding
                // of an over-declared count with a shorter FecLengths slice.
                let length = frame.fec_lengths.get(index).copied().unwrap_or(0);
                output.extend_from_slice(&(length as u16).to_be_bytes());
            }
            output.extend_from_slice(&frame.payload);
            output
        }
        frame_type => {
            let extra = if frame_type == RUDP_TYPE_VOICE {
                frame.payload.len()
            } else {
                0
            };
            let mut output = Vec::with_capacity(RUDP_HEADER_SIZE + extra);
            output.extend_from_slice(&RUDP_MAGIC);
            output.push(frame_type);
            output.extend_from_slice(&frame.seq.to_be_bytes());
            output.extend_from_slice(&frame.ack.to_be_bytes());
            if frame_type == RUDP_TYPE_VOICE {
                output.extend_from_slice(&frame.payload);
            }
            output
        }
    }
}

/// Decode one RUDP frame, returning `None` for malformed or truncated input.
///
/// Trailing bytes beyond a declared DATA/FEC/VOICE payload are ignored, while
/// unknown types preserve their complete tail, matching Go `rudpDecode`.
pub fn decode_frame(bytes: &[u8]) -> Option<RudpFrame> {
    if bytes.len() < 3 || bytes[..2] != RUDP_MAGIC {
        return None;
    }
    let frame_type = bytes[2];
    match frame_type {
        RUDP_TYPE_PUNCH | RUDP_TYPE_PUNCH_ACK => {
            if bytes.len() < 5 {
                return None;
            }
            Some(RudpFrame {
                frame_type,
                seq: u32::from(u16::from_be_bytes([bytes[3], bytes[4]])),
                ..RudpFrame::default()
            })
        }
        RUDP_TYPE_DATA => {
            if bytes.len() < RUDP_DATA_HEADER_SIZE {
                return None;
            }
            let payload_len = usize::from(u16::from_be_bytes([bytes[11], bytes[12]]));
            if RUDP_DATA_HEADER_SIZE + payload_len > bytes.len() {
                return None;
            }
            Some(RudpFrame {
                frame_type,
                seq: read_u32(bytes, 3),
                ack: read_u32(bytes, 7),
                payload: bytes[RUDP_DATA_HEADER_SIZE..RUDP_DATA_HEADER_SIZE + payload_len].to_vec(),
                ..RudpFrame::default()
            })
        }
        RUDP_TYPE_FEC_XOR => {
            if bytes.len() < RUDP_FEC_HEADER_SIZE {
                return None;
            }
            let payload_len = usize::from(u16::from_be_bytes([bytes[11], bytes[12]]));
            let count = usize::from(bytes[13]);
            let payload_offset = RUDP_FEC_HEADER_SIZE + count * 2;
            if payload_offset + payload_len > bytes.len() {
                return None;
            }
            let mut fec_lengths = Vec::with_capacity(count);
            for index in 0..count {
                let offset = RUDP_FEC_HEADER_SIZE + index * 2;
                fec_lengths.push(usize::from(u16::from_be_bytes([
                    bytes[offset],
                    bytes[offset + 1],
                ])));
            }
            Some(RudpFrame {
                frame_type,
                seq: read_u32(bytes, 3),
                payload: bytes[payload_offset..payload_offset + payload_len].to_vec(),
                fec_count: count,
                fec_lengths,
                ..RudpFrame::default()
            })
        }
        frame_type => {
            if bytes.len() < RUDP_HEADER_SIZE {
                return None;
            }
            Some(RudpFrame {
                frame_type,
                seq: read_u32(bytes, 3),
                ack: read_u32(bytes, 7),
                payload: bytes[RUDP_HEADER_SIZE..].to_vec(),
                ..RudpFrame::default()
            })
        }
    }
}

/// 11 字节路径探活帧体（低 32 位在前）。
pub fn encode_path_probe(frame_type: u8, nonce: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(RUDP_PROBE_FRAME_SIZE);
    out.extend_from_slice(&RUDP_MAGIC);
    out.push(frame_type);
    out.extend_from_slice(&(nonce as u32).to_be_bytes());
    out.extend_from_slice(&((nonce >> 32) as u32).to_be_bytes());
    out
}

/// 解析 12/13 帧体；额外认证尾忽略。
pub fn decode_path_probe(bytes: &[u8]) -> Option<(u8, u64)> {
    if bytes.len() < RUDP_PROBE_FRAME_SIZE || bytes[..2] != RUDP_MAGIC {
        return None;
    }
    let frame_type = bytes[2];
    if frame_type != RUDP_TYPE_PATH_PROBE && frame_type != RUDP_TYPE_PATH_PROBE_ACK {
        return None;
    }
    let low = u64::from(read_u32(bytes, 3));
    let high = u64::from(read_u32(bytes, 7));
    Some((frame_type, low | (high << 32)))
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// XOR payloads at the longest input length, matching Go `computeXorPayload`.
pub fn compute_xor_payload(payloads: &[&[u8]]) -> Vec<u8> {
    let max_len = payloads
        .iter()
        .map(|payload| payload.len())
        .max()
        .unwrap_or(0);
    let mut output = vec![0; max_len];
    for payload in payloads {
        for (index, byte) in payload.iter().enumerate() {
            output[index] ^= byte;
        }
    }
    output
}

/// Recover a missing original payload from the other originals and the FEC XOR.
///
/// `original_lengths[index]` supplies the missing packet's length. When its
/// recorded length exceeds the XOR payload, the remaining bytes stay zero,
/// matching the Go recovery path.
pub fn recover_fec_payload(
    originals: &[&[u8]],
    xor_payload: &[u8],
    original_lengths: &[usize],
    missing_index: usize,
) -> Vec<u8> {
    let mut recovered = xor_payload.to_vec();
    for original in originals {
        for (index, byte) in original.iter().take(recovered.len()).enumerate() {
            recovered[index] ^= byte;
        }
    }
    let original_len = original_lengths
        .get(missing_index)
        .copied()
        .unwrap_or(recovered.len());
    if original_len < recovered.len() {
        recovered.truncate(original_len);
    }
    recovered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn path_probe_frame_matches_java_byte_layout() {
        let nonce = 0x1122_3344_5566_7788;
        let probe = encode_path_probe(RUDP_TYPE_PATH_PROBE, nonce);
        assert_eq!(probe.len(), 11);
        assert_eq!(hex(&probe), "564c0c5566778811223344");
        let ack = encode_path_probe(RUDP_TYPE_PATH_PROBE_ACK, nonce);
        assert_eq!(hex(&ack), "564c0d5566778811223344");
        assert_eq!(decode_path_probe(&probe), Some((12, nonce)));
        assert_eq!(decode_path_probe(&ack), Some((13, nonce)));
        assert_eq!(decode_path_probe(&probe[..10]), None);
        assert_eq!(
            decode_path_probe(&[0x57, 0x4c, 12, 0, 0, 0, 0, 0, 0, 0, 0]),
            None
        );
        // 认证尾照常追加，解析只取前 11 字节。
        let mut tail = probe.clone();
        tail.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(decode_path_probe(&tail), Some((12, nonce)));
    }

    #[test]
    fn data_header_matches_go_golden_bytes() {
        let frame = RudpFrame::data(0x0102_0304, 0x0a0b_0c0d, [0xaa, 0xbb]);
        assert_eq!(hex(&encode_frame(&frame)), "564c03010203040a0b0c0d0002aabb");
        assert_eq!(decode_frame(&encode_frame(&frame)), Some(frame));
    }

    #[test]
    fn punch_and_punch_ack_are_five_bytes() {
        let punch = RudpFrame {
            frame_type: RUDP_TYPE_PUNCH,
            seq: 0xbeef,
            ack: 0x1234_5678,
            payload: b"ignored".to_vec(),
            ..RudpFrame::default()
        };
        assert_eq!(hex(&encode_frame(&punch)), "564c01beef");
        let decoded = decode_frame(&encode_frame(&punch)).unwrap();
        assert_eq!(decoded.frame_type, RUDP_TYPE_PUNCH);
        assert_eq!(decoded.seq, 0xbeef);
        assert_eq!(decoded.ack, 0);
        assert!(decoded.payload.is_empty());

        let ack = RudpFrame::new(RUDP_TYPE_PUNCH_ACK);
        assert_eq!(hex(&encode_frame(&ack)), "564c020000");
        assert_eq!(
            encode_frame(&RudpFrame {
                frame_type: RUDP_TYPE_PUNCH_ACK,
                seq: 0x1234,
                ..RudpFrame::default()
            }),
            [0x56, 0x4c, 2, 0x12, 0x34]
        );
    }

    #[test]
    fn fec_layout_matches_go_golden_bytes() {
        let frame = RudpFrame::fec_xor(5, [0x11, 0x22, 0x33], 4, vec![100, 200, 300, 3]);
        let encoded = encode_frame(&frame);
        assert_eq!(
            hex(&encoded),
            "564c090000000500000000000304006400c8012c0003112233"
        );
        assert_eq!(decode_frame(&encoded), Some(frame));
    }

    #[test]
    fn fec_count_falls_back_to_length_table_and_zero_fills_short_table() {
        let frame = RudpFrame {
            frame_type: RUDP_TYPE_FEC_XOR,
            seq: 9,
            payload: vec![0xab],
            fec_count: 0,
            fec_lengths: vec![1, 2],
            ..RudpFrame::default()
        };
        assert_eq!(
            hex(&encode_frame(&frame)),
            "564c09000000090000000000010200010002ab"
        );

        let frame = RudpFrame {
            frame_type: RUDP_TYPE_FEC_XOR,
            payload: vec![0xcd],
            fec_count: 3,
            fec_lengths: vec![4],
            ..RudpFrame::default()
        };
        assert_eq!(
            hex(&encode_frame(&frame)),
            "564c090000000000000000000103000400000000cd"
        );
    }

    #[test]
    fn ordinary_and_unknown_frames_keep_eleven_byte_header_and_tail() {
        for frame_type in [
            RUDP_TYPE_ACK,
            RUDP_TYPE_DISCONNECT,
            RUDP_TYPE_KEEPALIVE,
            RUDP_TYPE_RESTART,
            0,
            6,
            0xff,
        ] {
            let frame = RudpFrame {
                frame_type,
                seq: 0x0102_0304,
                ack: 0x0506_0708,
                payload: b"tail".to_vec(),
                ..RudpFrame::default()
            };
            let encoded = encode_frame(&frame);
            assert_eq!(encoded.len(), 11);
            assert_eq!(
                hex(&encoded),
                format!("564c{frame_type:02x}0102030405060708")
            );

            // Go's default decoder retains the complete tail for every type,
            // including known non-VOICE frames and unknown frame types.
            let mut with_tail = encoded.clone();
            with_tail.extend_from_slice(b"tail");
            let decoded = decode_frame(&with_tail).unwrap();
            assert_eq!(decoded.frame_type, frame_type);
            assert_eq!(decoded.seq, frame.seq);
            assert_eq!(decoded.ack, frame.ack);
            assert_eq!(decoded.payload, b"tail");
        }
    }

    #[test]
    fn voice_payload_is_appended_without_a_length_field() {
        let frame = RudpFrame {
            frame_type: RUDP_TYPE_VOICE,
            seq: 7,
            ack: 8,
            payload: vec![0x12, 0x34, b'v', b'o', b'i', b'c', b'e'],
            ..RudpFrame::default()
        };
        let encoded = encode_frame(&frame);
        assert_eq!(encoded.len(), 18);
        assert_eq!(hex(&encoded), "564c0b00000007000000081234766f696365");
        assert_eq!(decode_frame(&encoded), Some(frame));
    }

    #[test]
    fn data_fec_and_voice_ignore_trailing_bytes_after_declared_payload() {
        let data = encode_frame(&RudpFrame::data(1, 2, [0xaa]));
        let mut padded = data.clone();
        padded.extend_from_slice(&[0xbb, 0xcc]);
        assert_eq!(decode_frame(&padded), decode_frame(&data));

        let fec = encode_frame(&RudpFrame::fec_xor(1, [0xaa], 1, vec![1]));
        let mut padded = fec;
        padded.extend_from_slice(&[0xbb]);
        assert_eq!(decode_frame(&padded).unwrap().payload, vec![0xaa]);

        let voice = encode_frame(&RudpFrame {
            frame_type: RUDP_TYPE_VOICE,
            payload: vec![1, 2],
            ..RudpFrame::default()
        });
        assert_eq!(decode_frame(&voice).unwrap().payload, vec![1, 2]);
    }

    #[test]
    fn malformed_or_truncated_frames_are_rejected() {
        assert_eq!(decode_frame(&[]), None);
        assert_eq!(decode_frame(&[0x56]), None);
        assert_eq!(decode_frame(&[0x56, 0x4c]), None);
        assert_eq!(decode_frame(&[0x57, 0x4c, 3]), None);
        assert_eq!(decode_frame(&[0x56, 0x4d, 3]), None);
        for length in 0..5 {
            assert_eq!(decode_frame(&[0x56, 0x4c, 1, 0, 0][..length]), None);
        }
        for length in 0..13 {
            let data = encode_frame(&RudpFrame::data(1, 2, [3, 4]));
            assert_eq!(decode_frame(&data[..length]), None);
        }
        assert_eq!(
            decode_frame(&encode_frame(&RudpFrame::data(1, 2, [3, 4]))[..14]),
            None
        );
        for length in 0..14 {
            let fec = encode_frame(&RudpFrame::fec_xor(1, [3], 1, vec![1]));
            assert_eq!(decode_frame(&fec[..length]), None);
        }
        let fec = encode_frame(&RudpFrame::fec_xor(1, [3], 1, vec![1]));
        assert_eq!(fec.len(), 17);
        assert_eq!(decode_frame(&fec[..16]), None);
        assert_eq!(
            decode_frame(&fec),
            Some(RudpFrame::fec_xor(1, [3], 1, vec![1]))
        );
        for frame_type in [RUDP_TYPE_ACK, RUDP_TYPE_KEEPALIVE, 0xff] {
            for length in 3..11 {
                assert_eq!(
                    decode_frame(&[0x56, 0x4c, frame_type, 0, 0, 0, 0, 0, 0, 0, 0][..length]),
                    None
                );
            }
        }
    }

    #[test]
    fn sequence_arithmetic_matches_go_at_wrap_and_half_range() {
        assert!(seq_after(1, 0));
        assert!(seq_after(0, u32::MAX));
        assert!(!seq_after(0, 1));
        assert!(!seq_after(7, 7));
        assert!(!seq_after(0x3fff_ffff, 0));
        assert!(!seq_after(0x4000_0000, 0));
        assert!(!seq_after(0x4000_0001, 0));
        assert!(seq_after(0, 0xc000_0000));
        assert!(seq_after(0, 0xbfff_ffff));
        assert_eq!(seq_diff(5, 2), 3);
        assert_eq!(seq_diff(2, u32::MAX), 3);
        assert_eq!(seq_diff(0, 1), u32::MAX);
        assert_eq!(seq_diff(7, 7), 0);
    }

    #[test]
    fn xor_and_fec_recovery_match_go_length_semantics() {
        assert_eq!(
            compute_xor_payload(&[&[0x0f, 0x00], &[0xff, 0xff, 0x01], &[0x00]]),
            [0xf0, 0xff, 0x01]
        );
        assert!(compute_xor_payload(&[]).is_empty());

        let originals: [&[u8]; 4] = [
            b"alpha-payload-000",
            b"beta-payload-111111",
            b"gamma-payload-22",
            b"delta-payload-33333333",
        ];
        let lengths: Vec<usize> = originals.iter().map(|payload| payload.len()).collect();
        let xor = compute_xor_payload(&originals);
        for missing in 0..4 {
            let others: Vec<&[u8]> = originals
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != missing)
                .map(|(_, payload)| *payload)
                .collect();
            assert_eq!(
                recover_fec_payload(&others, &xor, &lengths, missing),
                originals[missing]
            );
        }

        assert_eq!(
            recover_fec_payload(&[&[0xff]], &[0x0f, 0x00], &[1], 0),
            [0xf0]
        );
        assert_eq!(
            recover_fec_payload(&[], &[0xaa, 0xbb], &[4], 0),
            [0xaa, 0xbb]
        );
        assert_eq!(recover_fec_payload(&[], &[0xaa], &[], 0), [0xaa]);
    }
}
