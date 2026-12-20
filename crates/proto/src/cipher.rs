//! The fixed XOR "code table" applied to request items and reply payloads,
//! and the one-byte XOR checksums.

/// 34-byte key stream. Requests use the first 32 entries cyclically,
/// replies use all 34.
pub const CODE_TABLE: [u8; 34] = [
    233, 45, 98, 215, 123, 42, 99, 23, 178, 132, 200, 150, 100, 50, 77, 43, 54, 90, 31, 43, 123,
    234, 211, 177, 65, 133, 3, 64, 23, 83, 251, 1, 54, 34,
];

/// XOR request item bytes in place (period 32, starting at item byte 0).
pub fn xor_request(buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b ^= CODE_TABLE[i % 32];
    }
}

/// XOR reply payload bytes in place (period 34, starting at reply byte 10).
pub fn xor_reply(buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b ^= CODE_TABLE[i % 34];
    }
}

/// Frame checksum: XOR of all bytes, seeded with 0xAA. Appending it makes the
/// XOR of the whole frame equal 0xAA.
pub fn frame_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0xAA, |a, b| a ^ b)
}

/// Checksum carried inside a decoded reply payload (fragment opcode 9),
/// seeded with 0xD5 (213).
pub fn payload_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0xD5, |a, b| a ^ b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xor_is_involution() {
        let mut v: Vec<u8> = (0..100).collect();
        xor_request(&mut v);
        xor_request(&mut v);
        assert_eq!(v, (0..100).collect::<Vec<u8>>());
    }
}
