//! TCP stream reassembly and classification of everything a client may send
//! to port 50675.
//!
//! The vendor client treats one `recv()` as one frame (protocol.md 2.5). The
//! simulator does not: it buffers the byte stream and cuts frames by their
//! headers, so split or coalesced writes are handled like a robust device
//! would. Input classes:
//!
//! - MK2 request `len_hi len_lo 'D' 'J' ... FD hw FF id cs` (3.1)
//! - legacy request `05 'D' 'D' 'J' ... FD hw FF id cs` (2.3), parsed item by
//!   item until the trailer
//! - discovery probe `4DPP FD 00 FF 00 cs` (1.2)
//! - `DDRESETCONNECTIO` (1.3, last paragraph)
//! - NEVER-SEND byte patterns and ASCII commands (1.3)
//! - anything else: garbage, answered with a `DDN` error frame (2.5)

use dspctl_proto::cipher::{CODE_TABLE, frame_checksum, xor_request};
use dspctl_proto::frame::opcode;
use dspctl_proto::{Key, MemberId, StructId};

/// Largest request the unit takes: a 772-byte request was refused with DDN
/// code 2, n1 = 736, n2 = 767 (only 741 bytes taken; protocol.md 11.2).
pub const MAX_REQUEST: usize = 741;
/// Legacy-framed requests are scanned for their trailer this far.
const LEGACY_SCAN_LIMIT: usize = 1200;

/// One decoded request item. Unlike `dspctl_proto::Item` this keeps the
/// opcode, so FACTORY (10) items can be told apart from SETs (1.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawItem {
    pub op: u8,
    pub key: Key,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub items: Result<Vec<RawItem>, String>,
    pub hw_id: u8,
    pub pc_id: u8,
    pub legacy: bool,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum Event {
    Request(Frame),
    Probe(Vec<u8>),
    ResetConnection,
    /// A NEVER-SEND pattern (1.3). Logged as a violation and dropped.
    NeverSend {
        what: String,
        bytes: Vec<u8>,
    },
    /// Malformed input. Answered with a 10-byte DDN frame (2.5).
    Bad {
        code: u8,
        n1: u16,
        n2: u16,
        msg: String,
        bytes: Vec<u8>,
    },
}

/// NEVER-SEND ASCII commands (protocol.md 1.3). `true` = the command is
/// followed by data of unknown length, so the rest of the buffer is dropped.
const ASCII_NEVER: &[(&[u8], bool)] = &[
    (b"DDUPLOADFIRMWARE", false),
    (b"DCRESARTFIRMWARE", false),
    (b"DDCOPY__FIRMWARE", false),
    (b"DDReset_Interface", false),
    (b"DCDISPLAY_FILENAME", true),
    (b"DCDISPLAY_FILEDATA", true),
    (b"DCDISPLAY_FILELAST", true),
    (b"DCDISPLAY_FINISHED", true),
    (b"DQ", false),
];
const RESET_CONNECTION: &[u8] = b"DDRESETCONNECTIO";
const PROBE_MAGIC: &[u8] = b"4DPP";
const LEGACY_MAGIC: &[u8] = &[0x05, b'D', b'D', b'J'];

#[derive(Debug, Default)]
pub struct Splitter {
    buf: Vec<u8>,
    /// Bytes of an already-classified NEVER-SEND block still to discard.
    skip: usize,
}

pub fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn head(b: &[u8]) -> String {
    if b.len() > 24 {
        format!("{} .. ({} bytes)", hex(&b[..24]), b.len())
    } else {
        hex(b)
    }
}

impl Splitter {
    pub fn push(&mut self, data: &[u8]) {
        let mut data = data;
        if self.skip > 0 {
            let n = self.skip.min(data.len());
            self.skip -= n;
            data = &data[n..];
        }
        self.buf.extend_from_slice(data);
    }

    /// True when bytes are buffered but do not yet form a complete unit.
    pub fn has_partial(&self) -> bool {
        !self.buf.is_empty()
    }

    fn take(&mut self, n: usize) -> Vec<u8> {
        let n = n.min(self.buf.len());
        self.buf.drain(..n).collect()
    }

    fn take_all(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }

    /// Take `n` bytes now; discard what is still missing when it arrives.
    fn take_skip(&mut self, n: usize) -> Vec<u8> {
        let got = self.take(n);
        self.skip = n - got.len();
        got
    }

    fn garbage(&mut self, msg: &str) -> Event {
        let bytes = self.take_all();
        // Code 3: request byte 3 is not 'J' (2.5).
        let n1 = bytes.len().min(0xFFFF) as u16;
        Event::Bad {
            code: 3,
            n1,
            n2: 0,
            msg: format!("{msg}: {}", head(&bytes)),
            bytes,
        }
    }

    /// Next complete event, or `None` when more bytes are needed.
    pub fn next_event(&mut self) -> Option<Event> {
        let b = &self.buf;
        if b.is_empty() {
            return None;
        }
        match b[0] {
            b'4' => {
                if b.len() < PROBE_MAGIC.len() {
                    return if PROBE_MAGIC.starts_with(b) {
                        None
                    } else {
                        Some(self.garbage("unparseable input"))
                    };
                }
                if &b[..4] == PROBE_MAGIC {
                    if b.len() < 9 {
                        return None;
                    }
                    return Some(Event::Probe(self.take(9)));
                }
            }
            b'D' => return self.ascii(),
            0x05 if b.len() < 4 && LEGACY_MAGIC.starts_with(b) => return None,
            0x05 if &b[..4] == LEGACY_MAGIC => return self.legacy(),
            _ => {}
        }
        if b.len() < 4 {
            return None;
        }
        if &b[2..4] == b"DJ" {
            return self.mk2();
        }
        if b[0] == 0 {
            return Some(self.binary_never());
        }
        Some(self.garbage("unparseable input"))
    }

    /// Called when a partial unit sat in the buffer past the timeout.
    pub fn flush_incomplete(&mut self) -> Option<Event> {
        if self.buf.is_empty() {
            return None;
        }
        let b = self.take_all();
        let n = b.len().min(0xFFFF) as u16;
        if b.len() >= 4 && &b[2..4] == b"DJ" {
            let field = (u16::from(b[0]) << 8) | u16::from(b[1]);
            return Some(Event::Bad {
                code: 2,
                n1: field,
                n2: n.saturating_sub(5),
                msg: format!(
                    "incomplete MK2 frame (length field {field}, got {} bytes): {}",
                    b.len(),
                    head(&b)
                ),
                bytes: b,
            });
        }
        if b.len() < 9 {
            return Some(Event::Bad {
                code: 1,
                n1: n,
                n2: 0,
                msg: format!("short request: {}", head(&b)),
                bytes: b,
            });
        }
        Some(Event::Bad {
            code: 3,
            n1: n,
            n2: 0,
            msg: format!("incomplete/unparseable input: {}", head(&b)),
            bytes: b,
        })
    }

    fn ascii(&mut self) -> Option<Event> {
        let b = &self.buf;
        if b.len() >= RESET_CONNECTION.len() && b.starts_with(RESET_CONNECTION) {
            self.take(RESET_CONNECTION.len());
            return Some(Event::ResetConnection);
        }
        for (cmd, rest) in ASCII_NEVER {
            if b.starts_with(cmd) {
                let bytes = if *rest {
                    self.take_all()
                } else {
                    self.take(cmd.len())
                };
                let what = format!("ASCII command \"{}\"", String::from_utf8_lossy(cmd));
                return Some(Event::NeverSend { what, bytes });
            }
        }
        let is_prefix =
            RESET_CONNECTION.starts_with(b) || ASCII_NEVER.iter().any(|(c, _)| c.starts_with(b));
        if is_prefix {
            return None;
        }
        Some(self.garbage("unknown ASCII input"))
    }

    /// `00 xx ...` bootloader / TFTP-style NEVER-SEND frames (1.3).
    fn binary_never(&mut self) -> Event {
        let b = &self.buf;
        let (what, bytes) = match b[1] {
            0x07 if b[2] == 0 && b[3] == 0 => (
                "00 07 00 00 + 512 x '0' (sendResetLoader step 1 / bootloader abort block)",
                self.take_skip(516),
            ),
            b'Q' if &b[2..4] == b"00" => (
                "00 'Q' + 512 x '0' (sendResetLoader step 2, flash read)",
                self.take_skip(514),
            ),
            b'Q' => (
                "00 'Q' bh bl (flash-image readout block request)",
                self.take(4),
            ),
            b'R' => (
                "00 'R' bh bl (flash-image readout block request)",
                self.take(4),
            ),
            0x02 => {
                let end = b.windows(9).position(|w| w == b"netascii\0").map(|p| p + 9);
                let bytes = match end {
                    Some(e) => self.take(e),
                    None => self.take_all(),
                };
                (
                    "00 02 <name> 00 netascii 00 (TFTP WRQ: flash erase/upload)",
                    bytes,
                )
            }
            0x03 => (
                "00 03 bh bl + data (TFTP DATA: flash write)",
                self.take_all(),
            ),
            _ => return self.garbage("unparseable binary input"),
        };
        Event::NeverSend {
            what: what.to_string(),
            bytes,
        }
    }

    fn mk2(&mut self) -> Option<Event> {
        let b = &self.buf;
        let field = (usize::from(b[0]) << 8) | usize::from(b[1]);
        if field < 4 {
            let bytes = self.take_all();
            let msg = format!("length field {field} < 4: {}", head(&bytes));
            return Some(Event::Bad {
                code: 2,
                n1: field as u16,
                n2: 0,
                msg,
                bytes,
            });
        }
        let total = field + 5;
        if total > MAX_REQUEST {
            // Refused without processing. The rest of the frame is
            // discarded as it arrives so the stream stays aligned.
            let bytes = self.take_skip(total);
            let msg = format!("request length {total} > {MAX_REQUEST}: {}", head(&bytes));
            return Some(Event::Bad {
                code: 2,
                n1: (MAX_REQUEST - 5) as u16,
                n2: field as u16,
                msg,
                bytes,
            });
        }
        if b.len() < total {
            return None;
        }
        let f = self.take(total);
        if f[total - 5] != 0xFD || f[total - 3] != 0xFF {
            // The length field does not point at a trailer: the stream is
            // misaligned, so everything buffered is dropped.
            let mut bytes = f;
            bytes.extend(self.take_all());
            let msg = format!(
                "length field {field} does not end at an FD..FF trailer: {}",
                head(&bytes)
            );
            return Some(Event::Bad {
                code: 2,
                n1: field as u16,
                n2: (bytes.len().saturating_sub(5)).min(0xFFFF) as u16,
                msg,
                bytes,
            });
        }
        Some(finish(f, false))
    }

    fn legacy(&mut self) -> Option<Event> {
        match legacy_len(&self.buf) {
            Ok(None) => None,
            Ok(Some(total)) => {
                let f = self.take(total);
                Some(finish(f, true))
            }
            Err(e) => Some(self.garbage(&format!("bad legacy frame ({e})"))),
        }
    }
}

/// Checksum-verify and decode a complete request frame (header + items +
/// trailer + cs).
fn finish(f: Vec<u8>, legacy: bool) -> Event {
    let n = f.len();
    let want = frame_checksum(&f[..n - 1]);
    if want != f[n - 1] {
        let msg = format!(
            "checksum mismatch (got {:02x}, expected {want:02x}): {}",
            f[n - 1],
            head(&f)
        );
        return Event::Bad {
            code: 4,
            n1: u16::from(f[n - 1]),
            n2: u16::from(want),
            msg,
            bytes: f,
        };
    }
    let mut plain = f[4..n - 5].to_vec();
    xor_request(&mut plain);
    Event::Request(Frame {
        items: parse_items(&plain),
        hw_id: f[n - 4],
        pc_id: f[n - 2],
        legacy,
        bytes: f,
    })
}

/// Parse unmasked request items (protocol.md 3.2, 3.4 for struct 16).
pub fn parse_items(plain: &[u8]) -> Result<Vec<RawItem>, String> {
    let mut items = Vec::new();
    let mut i = 0;
    while i < plain.len() {
        if plain.len() - i < 6 {
            return Err(format!("truncated item at offset {i}"));
        }
        let op = plain[i];
        let size = usize::from(plain[i + 1]);
        let key = Key::new(
            StructId(plain[i + 2]),
            MemberId(plain[i + 3]),
            plain[i + 4],
            plain[i + 5],
        );
        match op {
            opcode::GET => {
                if i + 7 > plain.len() {
                    return Err(format!("truncated GET at offset {i}"));
                }
                items.push(RawItem {
                    op,
                    key,
                    value: Vec::new(),
                });
                i += 7;
            }
            opcode::SET | opcode::FACTORY => {
                if size < 6 {
                    return Err(format!("item size {size} < 6 at offset {i}"));
                }
                // FIR_BLOCK: the size byte counts 32-bit words (3.4).
                let n = if key.struct_id == StructId::FIR_BLOCK {
                    (size - 6) * 4
                } else {
                    size - 6
                };
                let end = i + 6 + n;
                if end > plain.len() {
                    return Err(format!("item at offset {i} runs past the frame"));
                }
                items.push(RawItem {
                    op,
                    key,
                    value: plain[i + 6..end].to_vec(),
                });
                i = end;
            }
            _ => return Err(format!("unknown item opcode {op} at offset {i}")),
        }
    }
    Ok(items)
}

/// Walk a legacy-framed request item by item to find the trailer. A masked
/// opcode (3, 4 or 10 XOR CODE_TABLE) can never be 0xFD, so an FD at an item
/// boundary is unambiguously the trailer.
fn legacy_len(b: &[u8]) -> Result<Option<usize>, String> {
    let mut p = 4;
    loop {
        if p > LEGACY_SCAN_LIMIT {
            return Err("no trailer within 1200 bytes".into());
        }
        let Some(&first) = b.get(p) else {
            return Ok(None);
        };
        if first == 0xFD {
            if b.len() < p + 5 {
                return Ok(None);
            }
            if b[p + 2] != 0xFF {
                return Err(format!("bad trailer at offset {p}"));
            }
            return Ok(Some(p + 5));
        }
        let k = p - 4;
        let op = first ^ CODE_TABLE[k % 32];
        match op {
            opcode::GET => p += 7,
            opcode::SET | opcode::FACTORY => {
                if b.len() < p + 3 {
                    return Ok(None);
                }
                let size = usize::from(b[p + 1] ^ CODE_TABLE[(k + 1) % 32]);
                let st = b[p + 2] ^ CODE_TABLE[(k + 2) % 32];
                if size < 6 {
                    return Err(format!("item size {size} < 6"));
                }
                p += if st == StructId::FIR_BLOCK.0 {
                    6 + (size - 6) * 4
                } else {
                    size
                };
            }
            _ => return Err(format!("unknown item opcode {op}")),
        }
    }
}

/// 10-byte `DDN` error frame (protocol.md 2.5).
pub fn ddn(code: u8, n1: u16, n2: u16) -> Vec<u8> {
    vec![
        b'D',
        b'D',
        b'N',
        0,
        0,
        code,
        (n1 >> 8) as u8,
        n1 as u8,
        (n2 >> 8) as u8,
        n2 as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_proto::{Item, RequestBuilder};

    fn feed(s: &mut Splitter, d: &[u8]) -> Vec<Event> {
        s.push(d);
        std::iter::from_fn(|| s.next_event()).collect()
    }

    #[test]
    fn splits_coalesced_and_byte_split_frames() {
        let mut b = RequestBuilder::new();
        b.push(Item::Get(Key::new(StructId::GAIN, MemberId::GAIN, 0, 0)));
        let mut wire = b.build(0, 1);
        wire.extend(RequestBuilder::new().build(0, 2));
        let mut s = Splitter::default();
        let mut evs = Vec::new();
        for byte in &wire {
            evs.extend(feed(&mut s, std::slice::from_ref(byte)));
        }
        assert_eq!(evs.len(), 2);
        assert!(
            matches!(&evs[0], Event::Request(f) if f.pc_id == 1 && f.items.as_ref().unwrap().len() == 1)
        );
        assert!(matches!(&evs[1], Event::Request(f) if f.pc_id == 2));
        let evs = feed(&mut s, &wire);
        assert_eq!(evs.len(), 2);
    }

    #[test]
    fn legacy_frame_is_parsed() {
        let mut b = RequestBuilder::new();
        b.push(Item::Get(Key::new(
            StructId::GLOBAL,
            MemberId::SW_VERSION,
            0,
            0,
        )));
        b.push(Item::Set(
            Key::new(StructId::MUTE, MemberId::MUTE, 129, 0),
            vec![1],
        ));
        let mut wire = b.build(0x30, 1);
        wire[..4].copy_from_slice(LEGACY_MAGIC);
        let n = wire.len();
        wire[n - 1] = frame_checksum(&wire[..n - 1]);
        let evs = feed(&mut Splitter::default(), &wire);
        let [Event::Request(f)] = evs.as_slice() else {
            panic!("{evs:?}")
        };
        assert!(f.legacy);
        assert_eq!(f.items.as_ref().unwrap().len(), 2);
        assert_eq!(f.hw_id, 0x30);
    }

    #[test]
    fn never_send_patterns() {
        let mut reset = vec![0, 7, 0, 0];
        reset.extend(std::iter::repeat_n(b'0', 512));
        let mut s = Splitter::default();
        // Split the 516-byte block: the tail must be skipped, not parsed.
        let evs = feed(&mut s, &reset[..100]);
        assert!(matches!(evs.as_slice(), [Event::NeverSend { .. }]));
        assert!(feed(&mut s, &reset[100..]).is_empty());
        assert!(!s.has_partial());
        let evs = feed(&mut s, b"DDUPLOADFIRMWARE");
        assert!(matches!(evs.as_slice(), [Event::NeverSend { .. }]));
        let evs = feed(&mut s, b"DDRESETCONN");
        assert!(evs.is_empty());
        let evs = feed(&mut s, b"ECTIO");
        assert!(matches!(evs.as_slice(), [Event::ResetConnection]));
    }
}
