//! Request and reply framing (MK2 protocol).
//!
//! Request:
//! ```text
//! len_hi len_lo 'D' 'J' | items (XOR CODE_TABLE[i % 32]) | FD hw_id FF pc_id | chk
//! ```
//! `len` = 4 + item bytes (the frame length minus 5). `chk` makes the XOR of
//! the whole frame equal 0xAA.
//!
//! Reply:
//! ```text
//! 'D' 'D' 'W' b3 b4 b5 b6 pc_id hw_id/len_hi len_lo | payload (XOR CODE_TABLE[i % 34])
//! ```
//! `len` (bytes 8-9) = frame length minus 10. The decoded payload is a list of
//! fragments `opcode size data[size-2]`, then opcode 9 + payload checksum,
//! then opcode 0.

use crate::Error;
use crate::cipher::{frame_checksum, payload_checksum, xor_reply, xor_request};
use crate::key::{Key, StructId};

pub mod opcode {
    pub const DATA_END: u8 = 0;
    pub const VU_DATA_IN: u8 = 1;
    pub const VU_DATA_OUT: u8 = 2;
    pub const GET: u8 = 3;
    pub const SET: u8 = 4;
    pub const RSP: u8 = 5;
    pub const ERR: u8 = 6;
    pub const GR_DATA_IN: u8 = 7;
    pub const GR_DATA_OUT: u8 = 8;
    pub const CHECKSUM: u8 = 9;
    pub const FACTORY: u8 = 10;
    pub const RAW_VU_IN: u8 = 11;
    pub const VU_DATA_READING: u8 = 12;
    pub const INCLINATION: u8 = 13;
    pub const ORIENTATION: u8 = 14;
    pub const ACTIVITY_LOG: u8 = 15;
    pub const TEST_RESULT: u8 = 16;
    pub const GPI: u8 = 17;
    pub const ADC: u8 = 18;
    pub const FOUND_HARDWARE: u8 = 19;
}

/// Trailing byte of a GET item.
pub const GET_TERMINATOR: u8 = b'j';
/// Default maximum request length for MK2 units.
pub const MAX_REQUEST_LEN: usize = 768;

/// One request item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Get(Key),
    Set(Key, Vec<u8>),
}

impl Item {
    pub fn encoded_len(&self) -> usize {
        match self {
            Item::Get(_) => 7,
            Item::Set(_, v) => 6 + v.len(),
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Item::Get(k) => {
                out.extend_from_slice(&[
                    opcode::GET,
                    7,
                    k.struct_id.0,
                    k.member_id.0,
                    k.channel,
                    k.index,
                ]);
                out.push(GET_TERMINATOR);
            }
            Item::Set(k, v) => {
                out.extend_from_slice(&[
                    opcode::SET,
                    (6 + v.len()) as u8,
                    k.struct_id.0,
                    k.member_id.0,
                    k.channel,
                    k.index,
                ]);
                out.extend_from_slice(v);
            }
        }
    }
}

/// A decoded request (used by the simulator and by tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub items: Vec<Item>,
    pub hw_id: u8,
    pub pc_id: u8,
}

#[derive(Debug, Default)]
pub struct RequestBuilder {
    items: Vec<Item>,
}

impl RequestBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current frame length (without trailer) if `item` were added.
    pub fn len_with(&self, item: &Item) -> usize {
        4 + self.items.iter().map(Item::encoded_len).sum::<usize>() + item.encoded_len()
    }

    pub fn fits(&self, item: &Item, max: usize) -> bool {
        self.len_with(item) <= max
    }

    pub fn push(&mut self, item: Item) -> &mut Self {
        self.items.push(item);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn build(&self, hw_id: u8, pc_id: u8) -> Vec<u8> {
        Request {
            items: self.items.clone(),
            hw_id,
            pc_id,
        }
        .encode()
    }
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::new();
        for it in &self.items {
            it.write(&mut body);
        }
        xor_request(&mut body);
        let len = 4 + body.len();
        let mut out = Vec::with_capacity(len + 5);
        out.extend_from_slice(&[(len >> 8) as u8, len as u8, b'D', b'J']);
        out.extend_from_slice(&body);
        out.extend_from_slice(&[0xFD, self.hw_id, 0xFF, self.pc_id]);
        out.push(frame_checksum(&out));
        out
    }

    /// Total frame length announced by the first two bytes of a request.
    pub fn frame_len(header: &[u8]) -> Option<usize> {
        (header.len() >= 2).then(|| (usize::from(header[0]) << 8 | usize::from(header[1])) + 5)
    }

    pub fn decode(frame: &[u8]) -> Result<Self, Error> {
        if frame.len() < 9 {
            return Err(Error::Short(frame.len()));
        }
        if &frame[2..4] != b"DJ" {
            return Err(Error::Signature([frame[2], frame[3], 0]));
        }
        let want = Self::frame_len(frame).unwrap_or(0);
        if want != frame.len() {
            return Err(Error::Length {
                field: want,
                actual: frame.len(),
            });
        }
        let n = frame.len();
        if frame_checksum(&frame[..n - 1]) != frame[n - 1] {
            return Err(Error::Checksum);
        }
        let (hw_id, pc_id) = (frame[n - 4], frame[n - 2]);
        let mut body = frame[4..n - 5].to_vec();
        xor_request(&mut body);
        let mut items = Vec::new();
        let mut i = 0;
        while i < body.len() {
            if i + 6 > body.len() {
                return Err(Error::Truncated(i));
            }
            let op = body[i];
            let size = usize::from(body[i + 1]);
            let key = Key::new(
                StructId(body[i + 2]),
                crate::key::MemberId(body[i + 3]),
                body[i + 4],
                body[i + 5],
            );
            match op {
                opcode::GET => {
                    items.push(Item::Get(key));
                    i += 7;
                }
                _ => {
                    if size < 6 || i + size > body.len() {
                        return Err(Error::Truncated(i));
                    }
                    items.push(Item::Set(key, body[i + 6..i + size].to_vec()));
                    i += size;
                }
            }
        }
        Ok(Request {
            items,
            hw_id,
            pc_id,
        })
    }
}

/// One fragment of a decoded reply payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fragment {
    pub opcode: u8,
    pub data: Vec<u8>,
}

impl Fragment {
    /// For RSP/ERR fragments: the key and the value bytes.
    pub fn key_value(&self) -> Option<(Key, &[u8])> {
        if self.data.len() < 4 {
            return None;
        }
        let d = &self.data;
        Some((
            Key::new(StructId(d[0]), crate::key::MemberId(d[1]), d[2], d[3]),
            &d[4..],
        ))
    }
}

/// A decoded 'DDW' reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// Header bytes 3..7, meaning partly unknown; echoed by the simulator.
    pub header: [u8; 4],
    /// The `pc_id` of the request this answers.
    pub pc_id: u8,
    /// The value the client puts in `hw_id` of its next request. On the wire
    /// this shares byte 8 with the high byte of the length field.
    pub hw_id: u8,
    pub fragments: Vec<Fragment>,
}

pub const REPLY_HEADER_LEN: usize = 10;

impl Reply {
    /// Frame length announced by a reply header (needs 10 bytes).
    pub fn frame_len(header: &[u8]) -> Option<usize> {
        (header.len() >= REPLY_HEADER_LEN && &header[..3] == b"DDW")
            .then(|| (usize::from(header[8]) << 8 | usize::from(header[9])) + REPLY_HEADER_LEN)
    }

    pub fn decode(frame: &[u8]) -> Result<Self, Error> {
        if frame.len() < REPLY_HEADER_LEN {
            return Err(Error::Short(frame.len()));
        }
        if &frame[..3] != b"DDW" {
            return Err(Error::Signature([frame[0], frame[1], frame[2]]));
        }
        let want = Self::frame_len(frame).unwrap_or(0);
        if want != frame.len() {
            return Err(Error::Length {
                field: want,
                actual: frame.len(),
            });
        }
        let mut p = frame[REPLY_HEADER_LEN..].to_vec();
        xor_reply(&mut p);
        let mut fragments = Vec::new();
        let mut pos = 0;
        let mut checksum_ok = false;
        while pos < p.len() {
            let op = p[pos];
            pos += 1;
            match op {
                opcode::DATA_END => break,
                opcode::CHECKSUM => {
                    let c = *p.get(pos).ok_or(Error::Truncated(pos))?;
                    if payload_checksum(&p[..pos - 1]) != c {
                        return Err(Error::Checksum);
                    }
                    pos += 1;
                    checksum_ok = true;
                }
                opcode::ACTIVITY_LOG => {
                    let end = pos + 513;
                    let d = p.get(pos..end).ok_or(Error::Truncated(pos))?;
                    fragments.push(Fragment {
                        opcode: op,
                        data: d.to_vec(),
                    });
                    pos = end;
                }
                _ => {
                    let mut size = usize::from(*p.get(pos).ok_or(Error::Truncated(pos))?);
                    pos += 1;
                    if op == opcode::RSP && p.get(pos) == Some(&StructId::FIR_BLOCK.0) {
                        size = (size.saturating_sub(6)) * 4 + 6;
                    }
                    if size < 3 {
                        return Err(Error::Truncated(pos));
                    }
                    let end = pos + size - 2;
                    let d = p.get(pos..end).ok_or(Error::Truncated(pos))?;
                    fragments.push(Fragment {
                        opcode: op,
                        data: d.to_vec(),
                    });
                    pos = end;
                }
            }
        }
        if !checksum_ok {
            return Err(Error::Checksum);
        }
        Ok(Reply {
            header: [frame[3], frame[4], frame[5], frame[6]],
            pc_id: frame[7],
            hw_id: frame[8],
            fragments,
        })
    }

    /// Encode a reply (simulator side). `hw_id` is ignored on the wire because
    /// byte 8 carries the length high byte; it is kept for symmetry.
    pub fn encode(&self) -> Vec<u8> {
        let mut p = Vec::new();
        for f in &self.fragments {
            p.push(f.opcode);
            if f.opcode == opcode::ACTIVITY_LOG {
                p.extend_from_slice(&f.data);
                continue;
            }
            let size = if f.opcode == opcode::RSP && f.data.first() == Some(&StructId::FIR_BLOCK.0)
            {
                (f.data.len() + 2 - 6) / 4 + 6
            } else {
                f.data.len() + 2
            };
            p.push(size as u8);
            p.extend_from_slice(&f.data);
        }
        let c = payload_checksum(&p);
        p.push(opcode::CHECKSUM);
        p.push(c);
        xor_reply(&mut p);
        let len = p.len();
        let mut out = Vec::with_capacity(len + REPLY_HEADER_LEN);
        out.extend_from_slice(b"DDW");
        out.extend_from_slice(&self.header);
        out.push(self.pc_id);
        out.push((len >> 8) as u8);
        out.push(len as u8);
        out.extend_from_slice(&p);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::MemberId;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    /// Captured by a third party from real ALLControl traffic: set input 1
    /// gain to -11 dB.
    #[test]
    fn captured_set_input_gain() {
        let wire = hex("00 0c 44 4a ed 25 62 d7 7b 2a 98 a3 fd 00 ff 1c a1");
        let mut b = RequestBuilder::new();
        let v = (-1100i16).to_be_bytes().to_vec();
        b.push(Item::Set(
            Key::new(StructId::GAIN, MemberId::GAIN, 0, 0),
            v.clone(),
        ));
        assert_eq!(b.build(0, 0x1c), wire);
        let r = Request::decode(&wire).unwrap();
        assert_eq!(
            r.items,
            vec![Item::Set(Key::new(StructId::GAIN, MemberId::GAIN, 0, 0), v)]
        );
        assert_eq!((r.hw_id, r.pc_id), (0, 0x1c));
    }

    /// Captured poll (no items).
    #[test]
    fn captured_poll() {
        let wire = hex("00 04 44 4a fd 00 ff 8b 29");
        assert_eq!(RequestBuilder::new().build(0, 0x8b), wire);
        assert!(Request::decode(&wire).unwrap().items.is_empty());
    }

    /// Worked examples from docs/protocol.md section 8 (E-vectors computed,
    /// G-vectors captured from a real AD42 on the same platform).
    #[test]
    fn golden_requests() {
        let cases: &[(&str, Item, u8)] = &[
            (
                "00 0b 44 4a ea 2a 62 d7 7b 2a 09 fd 00 ff 02 82",
                Item::Get(Key::new(StructId::GAIN, MemberId::GAIN, 0, 0)),
                2,
            ),
            (
                "00 0b 44 4a ed 2a 65 d9 fa 2a 62 fd 00 ff 03 67",
                Item::Set(Key::new(StructId::MUTE, MemberId::MUTE, 129, 0), vec![1]),
                3,
            ),
            (
                "00 0c 44 4a ed 25 67 d6 fb 28 60 ff fd 00 ff 04 9b",
                Item::Set(
                    Key::new(StructId::PEQ, MemberId::FREQ, 128, 2),
                    1000u16.to_be_bytes().to_vec(),
                ),
                4,
            ),
            (
                "00 0e 44 4a ed 27 6b c5 7b 2a 63 17 b2 86 fd 00 ff 05 d8",
                Item::Set(
                    Key::new(StructId::PRESET_GLOBAL, MemberId::PRESET_NUMBER, 0, 0),
                    2u32.to_be_bytes().to_vec(),
                ),
                5,
            ),
            (
                "00 0b 44 4a ed 2a 69 cd 7b 2b 62 fd 00 ff 06 fa",
                Item::Set(
                    Key::new(StructId::COMMAND, MemberId::COMMAND, 0, 1),
                    vec![1],
                ),
                6,
            ),
        ];
        for (wire, item, id) in cases {
            let mut b = RequestBuilder::new();
            b.push(item.clone());
            assert_eq!(b.build(0, *id), hex(wire), "{item:?}");
            assert_eq!(
                Request::decode(&hex(wire)).unwrap().items,
                vec![item.clone()]
            );
        }
        assert_eq!(
            RequestBuilder::new().build(0, 1),
            hex("00 04 44 4a fd 00 ff 01 a3")
        );
    }

    #[test]
    fn golden_refresh_frame() {
        let wire = hex(
            "00 27 44 4a ea 2a 6f f4 7b 2a 09 14 b5 83 c6 96 64 58 4e 2c 31 54 1e 2b \
            11 e9 d4 b6 4f 87 03 2a 14 54 fc 0f ea 2d 08 fd 00 ff 1b e2",
        );
        let r = Request::decode(&wire).unwrap();
        let mut want = vec![Item::Get(Key::new(
            StructId::GLOBAL,
            MemberId::HARDWARE_STATUS_FLAGS,
            0,
            0,
        ))];
        for ch in 0..4 {
            want.push(Item::Get(Key::new(StructId::MUTE, MemberId::MUTE, ch, 0)));
        }
        assert_eq!(r.items, want);
        assert_eq!(r.pc_id, 0x1b);
    }

    #[test]
    fn golden_replies() {
        let g2 = hex(
            "44 44 57 00 00 00 00 de 00 27 e8 2b c4 72 d4 84 61 11 20 16 40 0e 63 34 4d 2b 36 5a 17 2d \
            7b ea d3 b1 53 80 25 40 17 56 f3 01 36 22 e9 d6 d6 de c3",
        );
        let r = Reply::decode(&g2).unwrap();
        assert_eq!(r.pc_id, 0xde);
        let ops: Vec<u8> = r.fragments.iter().map(|f| f.opcode).collect();
        assert_eq!(
            ops,
            vec![
                opcode::VU_DATA_IN,
                opcode::VU_DATA_OUT,
                opcode::GR_DATA_IN,
                opcode::GR_DATA_OUT,
                opcode::ADC,
                opcode::RSP
            ]
        );
        assert_eq!(r.fragments[0].data, vec![0xa6, 0xa5, 0xaf, 0xae]);
        let (k, v) = r.fragments[5].key_value().unwrap();
        assert_eq!(k, Key::new(StructId::GAIN, MemberId::GAIN, 0, 0));
        assert_eq!(v, &[0xfb, 0xb4]);
        // Our encoder reproduces the captured frame byte for byte.
        assert_eq!(r.encode(), g2);

        let g4 = hex("44 44 57 00 00 00 00 36 00 02 e0 f8");
        let r = Reply::decode(&g4).unwrap();
        assert!(r.fragments.is_empty());
        assert_eq!(r.encode(), g4);
    }

    #[test]
    fn reply_roundtrip() {
        let r = Reply {
            header: [0, 0, 0, 0],
            pc_id: 7,
            hw_id: 0,
            fragments: vec![
                Fragment {
                    opcode: opcode::RSP,
                    data: vec![0, 0, 0, 0, 0xfb, 0xb4],
                },
                Fragment {
                    opcode: opcode::VU_DATA_IN,
                    data: vec![1, 2, 3, 4],
                },
            ],
        };
        let enc = r.encode();
        assert_eq!(Reply::frame_len(&enc), Some(enc.len()));
        assert_eq!(Reply::decode(&enc).unwrap(), r);
    }

    #[test]
    fn reply_rejects_bad_checksum() {
        let r = Reply {
            header: [0; 4],
            pc_id: 1,
            hw_id: 0,
            fragments: vec![],
        };
        let mut enc = r.encode();
        let n = enc.len();
        enc[n - 1] ^= 1;
        assert_eq!(Reply::decode(&enc), Err(Error::Checksum));
    }
}
