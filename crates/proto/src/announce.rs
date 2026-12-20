//! 42-byte unit announcement ("DDB ... Q"), broadcast over UDP to ports
//! 50674/50774 and returned on TCP 50675 in answer to a discovery probe.
//!
//! ```text
//! 0..3   "DDB"
//! 3      unknown ('3' seen)
//! 4      unit type 2 ('0' seen)
//! 5..22  MAC address as 17 ASCII chars "b8:96:74:02:a1:58"
//! 22..25 hardware version  a.b.c
//! 25..28 PIC version       a.b.c
//! 28..31 serial number     (b28 << 16 | b29 << 8 | b30)
//! 31..33 unknown
//! 33..36 skin / OEM id     high.mid.low  (SBD44 = 1.10.51)
//! 36..39 original software id; "67890" at 36..41 marks an MK2 unit
//! 39     pc packet id
//! 40     hw packet id      (first request's hw_id)
//! 41     'Q'
//! ```

use crate::cipher::frame_checksum;

pub const LEN: usize = 42;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Announcement {
    pub mac: String,
    pub unit_type: [u8; 2],
    pub hw_version: [u8; 3],
    pub pic_version: [u8; 3],
    pub serial: u32,
    pub skin: [u8; 3],
    pub original_sw: [u8; 3],
    pub mk2: bool,
    pub pc_packet_id: u8,
    pub hw_packet_id: u8,
    /// Raw bytes, kept so the simulator and tests can round-trip exactly.
    pub raw: Vec<u8>,
}

impl Announcement {
    pub fn parse(d: &[u8]) -> Option<Self> {
        if d.len() < LEN || &d[..3] != b"DDB" || d[41] != b'Q' {
            return None;
        }
        let mac = String::from_utf8_lossy(&d[5..22]).to_string();
        Some(Self {
            mac,
            unit_type: [d[4], d[3]],
            hw_version: [d[22], d[23], d[24]],
            pic_version: [d[25], d[26], d[27]],
            serial: u32::from(d[28]) << 16 | u32::from(d[29]) << 8 | u32::from(d[30]),
            skin: [d[33], d[34], d[35]],
            original_sw: [d[36], d[37], d[38]],
            mk2: &d[36..42] == b"67890Q",
            pc_packet_id: d[39],
            hw_packet_id: d[40],
            raw: d[..LEN].to_vec(),
        })
    }

    /// OEM/skin id as ALLControl writes it, e.g. "1_10_51".
    pub fn skin_id(&self) -> String {
        format!("{}_{}_{}", self.skin[0], self.skin[1], self.skin[2])
    }

    /// Build an announcement (simulator side).
    pub fn build(mac: &str, serial: u32, skin: [u8; 3], mk2: bool) -> Vec<u8> {
        let mut d = vec![0u8; LEN];
        d[..5].copy_from_slice(b"DDB30");
        let m = mac.as_bytes();
        d[5..5 + m.len().min(17)].copy_from_slice(&m[..m.len().min(17)]);
        d[22..25].copy_from_slice(b"000");
        d[25..28].copy_from_slice(&[0, 0, 1]);
        d[28] = (serial >> 16) as u8;
        d[29] = (serial >> 8) as u8;
        d[30] = serial as u8;
        d[31..33].copy_from_slice(b"12");
        d[33..36].copy_from_slice(&skin);
        if mk2 {
            d[36..41].copy_from_slice(b"67890");
        } else {
            d[36..39].copy_from_slice(&skin);
            d[39] = b'9';
            d[40] = b'0';
        }
        d[41] = b'Q';
        d
    }
}

/// TCP discovery probe ALLControl sends to port 50675 of every address in its
/// subnets. A unit answers with its 42-byte announcement.
pub fn discovery_probe() -> Vec<u8> {
    let mut p = b"4DPP".to_vec();
    p.extend_from_slice(&[0xFD, 0x00, 0xFF, 0x00]);
    p.push(frame_checksum(&p));
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Announcement captured from an ADMARK AD442 (same ALLDSP platform).
    #[test]
    fn captured_announcement() {
        let mut d = b"DDB30b8:96:74:02:a1:58".to_vec();
        d.extend_from_slice(&[
            0x30, 0x30, 0x30, 0x00, 0x00, 0x01, 0x38, 0x39, 0x30, 0x31, 0x32, 0x01, 0x0a, 0x33,
            0x01, 0x0a, 0x33, 0x39, 0x30, 0x51,
        ]);
        let a = Announcement::parse(&d).unwrap();
        assert_eq!(a.mac, "b8:96:74:02:a1:58");
        assert_eq!(a.skin_id(), "1_10_51");
        assert!(!a.mk2);
        assert_eq!(a.hw_packet_id, 0x30);
    }

    #[test]
    fn built_announcement_parses() {
        let d = Announcement::build("02:00:00:00:00:01", 1234, [1, 10, 51], false);
        let a = Announcement::parse(&d).unwrap();
        assert_eq!(a.mac, "02:00:00:00:00:01");
        assert_eq!(a.serial, 1234);
        assert_eq!(a.skin_id(), "1_10_51");
    }
}
