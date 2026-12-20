//! In-test fake ALLDSP unit. Answers the TCP probe, GET and SET (with RSP
//! echoes), optional meters, and can misbehave on request: drop replies,
//! split them into chunks, send stale replies, delay, clamp or omit echoes.
//!
//! Every byte it receives is checked against docs/protocol.md 1.3: a frame
//! must be the 9-byte probe, `DDRESETCONNECTIO`, or a valid MK2 request with
//! only GET/SET items and no forbidden command or key. Anything else is
//! recorded as a violation; tests assert there are none.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dspctl_proto::announce::discovery_probe;
use dspctl_proto::cipher::{frame_checksum, xor_request};
use dspctl_proto::frame::opcode;
use dspctl_proto::key::{Format, MemberId, StructId, command};
use dspctl_proto::model::status;
use dspctl_proto::{Announcement, Fragment, Item, Key, Reply, Request};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

pub const MAC: &str = "02:00:00:00:00:44";
pub const HW_PACKET_ID: u8 = 0x30;
pub const RESET: &[u8] = b"DDRESETCONNECTIO";

#[derive(Debug, Clone)]
pub struct Received {
    pub conn: u32,
    pub raw: Vec<u8>,
    pub req: Request,
}

#[derive(Default)]
pub struct FakeState {
    pub values: HashMap<Key, Vec<u8>>,
    pub received: Vec<Received>,
    pub violations: Vec<String>,
    pub probes: u32,
    pub resets: u32,
    pub connections: u32,
    /// Drop the next N replies (any frame).
    pub drop_replies: u32,
    /// Drop replies to frames carrying a SET of this key, N times.
    pub drop_if_set: Option<(Key, u32)>,
    /// Write replies in chunks of this many bytes.
    pub chunk: Option<usize>,
    /// Before the next N replies, send a stale reply (previous pc_id)
    /// carrying RSP gain(in2) = 777.
    pub stale_next: u32,
    /// Delay each reply.
    pub delay: Option<Duration>,
    /// Echo this value instead of storing what was written.
    pub clamp: HashMap<Key, Vec<u8>>,
    /// Keys whose SET is not echoed.
    pub no_echo: HashSet<Key>,
    pub meters: bool,
}

#[derive(Clone)]
pub struct Fake {
    pub addr: SocketAddr,
    pub st: Arc<Mutex<FakeState>>,
}

pub fn k(s: u8, m: u8, ch: u8, n: u8) -> Key {
    Key::new(StructId(s), MemberId(m), ch, n)
}

fn u32b(v: u32) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}

fn text(s: &str, n: usize) -> Vec<u8> {
    let mut b = s.as_bytes().to_vec();
    b.resize(n, b' ');
    b
}

pub fn announcement() -> Announcement {
    let mut raw = Announcement::build(MAC, 4242, [1, 10, 51], false);
    raw[40] = HW_PACKET_ID;
    Announcement::parse(&raw).unwrap()
}

impl Fake {
    pub async fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut st = FakeState::default();
        let v = &mut st.values;
        v.insert(k(13, 33, 0, 0), u32b(0x0003_0817));
        v.insert(k(13, 53, 0, 0), u32b(45000));
        v.insert(k(13, 49, 0, 0), u32b(0));
        v.insert(k(13, 48, 0, 0), u32b(0));
        v.insert(k(13, 38, 0, 0), u32b(3));
        v.insert(k(13, 30, 0, 0), u32b(0x00FF_FFFF));
        v.insert(k(13, 35, 0, 0), u32b(0x0000_7001));
        v.insert(k(13, 16, 0, 0), text("D4-3500", 16));
        v.insert(k(13, 43, 0, 0), u32b(1));
        v.insert(k(9, 18, 0, 0), u32b(1));
        v.insert(k(9, 16, 0, 0), text("Factory Default", 16));
        let st = Arc::new(Mutex::new(st));
        let fake = Fake {
            addr,
            st: st.clone(),
        };
        tokio::spawn(async move {
            let mut conn = 0;
            while let Ok((s, _)) = listener.accept().await {
                conn += 1;
                st.lock().unwrap().connections += 1;
                tokio::spawn(serve(s, conn, st.clone()));
            }
        });
        fake
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
        f(&mut self.st.lock().unwrap())
    }

    pub fn received(&self) -> Vec<Received> {
        self.with(|s| s.received.clone())
    }

    /// All SET items received, in order, with connection and pc_id.
    pub fn sets(&self) -> Vec<(u32, u8, Key, Vec<u8>)> {
        self.received()
            .into_iter()
            .flat_map(|r| {
                r.req
                    .items
                    .iter()
                    .filter_map(move |i| match i {
                        Item::Set(k, v) => Some((r.conn, r.req.pc_id, *k, v.clone())),
                        Item::Get(_) => None,
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub fn assert_clean(&self) {
        let v = self.with(|s| s.violations.clone());
        assert!(v.is_empty(), "NEVER-SEND violations: {v:?}");
    }
}

/// Validate a request frame per docs/protocol.md 1.3 / 3.
fn check_request(raw: &[u8]) -> Result<Request, String> {
    let req = Request::decode(raw).map_err(|e| format!("invalid request {raw:02x?}: {e}"))?;
    let n = raw.len();
    if raw[n - 5] != 0xFD || raw[n - 3] != 0xFF {
        return Err(format!("bad trailer {raw:02x?}"));
    }
    if frame_checksum(raw) != 0 {
        // XOR of the whole frame must be 0xAA; frame_checksum seeds with 0xAA.
        return Err("checksum".into());
    }
    if req.pc_id == 0 || req.pc_id == 255 {
        return Err(format!("pc_id {}", req.pc_id));
    }
    // Walk the plaintext to check opcodes (Request::decode maps any op to Set).
    let mut body = raw[4..n - 5].to_vec();
    xor_request(&mut body);
    let mut i = 0;
    while i < body.len() {
        match body[i] {
            opcode::GET => {
                if body[i + 1] != 7 || body.get(i + 6) != Some(&b'j') {
                    return Err("malformed GET".into());
                }
                i += 7;
            }
            opcode::SET => i += usize::from(body[i + 1]),
            op => return Err(format!("opcode {op} sent")),
        }
    }
    for it in &req.items {
        if let Item::Set(k, v) = it {
            if k.struct_id == StructId::COMMAND {
                let bad = [
                    command::PREPARE_FOR_FIRMWARE_UPDATE,
                    command::CHANGE_UNIT_TYPE,
                    command::CLEAR_USER_PRESETS,
                    command::CLEAR_FACTORY_PRESETS,
                    command::STORE_FACTORY_DEFAULTS,
                    command::RESET_LOG,
                ];
                if bad.contains(&k.index) {
                    return Err(format!("forbidden command {}", k.index));
                }
                if v != &[1] {
                    return Err(format!("command value {v:?}"));
                }
            }
            if *k == k13(48) {
                return Err("MODEL_NUMBER write".into());
            }
            if *k == k13(35)
                && v.len() == 4
                && u32::from_be_bytes([v[0], v[1], v[2], v[3]])
                    & status::PREPARE_FOR_FIRMWARE_UPDATE
                    != 0
            {
                return Err("firmware-update status bit".into());
            }
        }
    }
    Ok(req)
}

fn k13(m: u8) -> Key {
    k(13, m, 0, 0)
}

fn default_bytes(key: &Key) -> Option<Vec<u8>> {
    if key.struct_id.0 >= 15 && key.struct_id.0 <= 16 {
        return None;
    }
    Some(match key.member_id.format() {
        Format::Str(n) => vec![b' '; n],
        f => vec![0; f.size()],
    })
}

fn answer(st: &mut FakeState, req: &Request) -> Reply {
    let mut frags = Vec::new();
    if st.meters {
        frags.push(Fragment {
            opcode: opcode::VU_DATA_IN,
            data: vec![0xa6, 0xa5, 0xaf, 0xae],
        });
        frags.push(Fragment {
            opcode: opcode::VU_DATA_OUT,
            data: vec![0x92, 0x92, 0x88, 0x98],
        });
        frags.push(Fragment {
            opcode: opcode::GR_DATA_IN,
            data: vec![0, 0, 0, 0],
        });
        frags.push(Fragment {
            opcode: opcode::GR_DATA_OUT,
            data: vec![0, 3, 0, 0],
        });
        frags.push(Fragment {
            opcode: opcode::ADC,
            data: vec![24, 30, 25],
        });
    }
    let rsp = |key: Key, v: &[u8]| {
        let mut d = vec![key.struct_id.0, key.member_id.0, key.channel, key.index];
        d.extend_from_slice(v);
        Fragment {
            opcode: opcode::RSP,
            data: d,
        }
    };
    for it in &req.items {
        match it {
            Item::Get(key) => {
                let v = st.values.get(key).cloned().or_else(|| default_bytes(key));
                if let Some(v) = v {
                    frags.push(rsp(*key, &v));
                }
                // Substituted keys come back as extra RSPs (protocol.md 3.3).
                let extra: &[u8] = match (*key == k13(30), *key == k13(33)) {
                    (true, _) => &[49, 48, 51],
                    (_, true) => &[53, 50],
                    _ => &[],
                };
                for &m in extra {
                    if let Some(v) = st.values.get(&k13(m)) {
                        frags.push(rsp(k13(m), v));
                    }
                }
            }
            Item::Set(key, v) => {
                let stored = st.clamp.get(key).cloned().unwrap_or_else(|| v.clone());
                if key.struct_id != StructId::COMMAND {
                    st.values.insert(*key, stored.clone());
                }
                if !st.no_echo.contains(key) {
                    frags.push(rsp(*key, &stored));
                }
            }
        }
    }
    Reply {
        header: [0; 4],
        pc_id: req.pc_id,
        hw_id: 0,
        fragments: frags,
    }
}

async fn serve(mut s: TcpStream, conn: u32, st: Arc<Mutex<FakeState>>) {
    let probe = discovery_probe();
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        // Consume complete frames.
        loop {
            if buf.is_empty() {
                break;
            }
            let is_prefix = |p: &[u8]| buf.len() < p.len() && p.starts_with(&buf);
            if is_prefix(&probe) || is_prefix(RESET) {
                break;
            }
            if buf.starts_with(&probe) {
                buf.drain(..probe.len());
                st.lock().unwrap().probes += 1;
                let _ = s.write_all(&announcement().raw).await;
                continue;
            }
            if buf.starts_with(RESET) {
                buf.drain(..RESET.len());
                st.lock().unwrap().resets += 1;
                continue;
            }
            if buf.len() < 4 {
                break;
            }
            let n = Request::frame_len(&buf).unwrap_or(0);
            if &buf[2..4] != b"DJ" || !(9..=1300).contains(&n) {
                st.lock()
                    .unwrap()
                    .violations
                    .push(format!("unexpected bytes {buf:02x?}"));
                return;
            }
            if buf.len() < n {
                break;
            }
            let raw: Vec<u8> = buf.drain(..n).collect();
            let (reply, stale, drop, chunk_sz, delay) = {
                let mut g = st.lock().unwrap();
                let req = match check_request(&raw) {
                    Ok(r) => r,
                    Err(e) => {
                        g.violations.push(e);
                        return;
                    }
                };
                g.received.push(Received {
                    conn,
                    raw: raw.clone(),
                    req: req.clone(),
                });
                let mut drop = false;
                if g.drop_replies > 0 {
                    g.drop_replies -= 1;
                    drop = true;
                }
                if let Some((key, n)) = g.drop_if_set
                    && n > 0
                    && req
                        .items
                        .iter()
                        .any(|i| matches!(i, Item::Set(k, _) if *k == key))
                {
                    g.drop_if_set = Some((key, n - 1));
                    drop = true;
                }
                let reply = answer(&mut g, &req);
                let stale = (g.stale_next > 0).then(|| {
                    g.stale_next -= 1;
                    Reply {
                        header: [0; 4],
                        pc_id: if req.pc_id == 1 { 254 } else { req.pc_id - 1 },
                        hw_id: 0,
                        fragments: vec![Fragment {
                            opcode: opcode::RSP,
                            data: vec![0, 0, 1, 0, 0x03, 0x09],
                        }],
                    }
                });
                (reply, stale, drop, g.chunk, g.delay)
            };
            if drop {
                continue;
            }
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            let mut out = Vec::new();
            if let Some(sr) = stale {
                out.extend(sr.encode());
            }
            out.extend(reply.encode());
            match chunk_sz {
                Some(c) => {
                    for part in out.chunks(c) {
                        if s.write_all(part).await.is_err() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
                None => {
                    if s.write_all(&out).await.is_err() {
                        return;
                    }
                }
            }
        }
        match s.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}
