//! Simulated SBD44 MK2 + D4 unit: key store, presets, commands, login and
//! synthetic meters. All references are to `docs/protocol.md` unless marked
//! `device-model.md`.

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use dspctl_proto::frame::opcode;
use dspctl_proto::key::{Format, OUTPUT_BASE, access, user};
use dspctl_proto::model::{Kind, ParamDef, SBD44_D4, status};
use dspctl_proto::setup::{self, EngValue, Setup};
use dspctl_proto::value::{self, Value};
use dspctl_proto::{Fragment, Key, MemberId as M, StructId as S};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::MeterFrame;
use crate::stream::{RawItem, hex};

/// Largest reply the vendor client accepts is 1280 bytes: 10-byte header,
/// fragments, 2-byte checksum fragment.
pub const MAX_REPLY_PAYLOAD: usize = 1280 - 10 - 2;
/// Bytes of RSP items the unit puts into one reply (measured, protocol.md
/// 11.3: 20 PEQ-band GETs = 760 bytes complete, 24 = 912 partial).
pub const RSP_BUDGET: usize = 780;
/// A request whose answer would carry more than this many bytes of RSP items
/// is not answered at all (11.3: 36 band GETs = 1368 bytes got no reply).
/// UNCERTAIN: the firmware's real rule; 1280 is the vendor receive buffer.
pub const RSP_NO_REPLY: usize = 1280;
/// Preset count carried in the index of a preset-name RSP (11.6).
const PRESET_COUNT_INDEX: u8 = PRESET_SLOTS;
/// The empty preset of the real unit (fw 3.9.3 build 51023), read with
/// `dspctl defaults learn`.
const EMPTY_PRESET_TOML: &str = include_str!("../data/empty-1_10_51.toml");

const fn key(s: u8, m: u8, c: u8, i: u8) -> Key {
    Key::new(S(s), M(m), c, i)
}

pub const PRESET_SLOTS: u8 = 100;
/// Commands the simulator refuses and records as violations (1.3, 5.2).
pub const FORBIDDEN_COMMANDS: &[u8] = &[17, 23, 27, 28, 31, 33];

const K_PRESET_NAME: Key = key(9, 16, 0, 0);
const K_PRESET_NUMBER: Key = key(9, 18, 0, 0);
const K_UNIT_NAME: Key = key(13, 16, 0, 0);
const K_CHECK_PASSWORD: Key = key(13, 29, 0, 0);
const K_ACCESS_RIGHTS: Key = key(13, 30, 0, 0);
const K_SW_VERSION: Key = key(13, 33, 0, 0);
const K_STANDBY_DELAY: Key = key(13, 34, 0, 0);
const K_STATUS: Key = key(13, 35, 0, 0);
const K_AMP_READINGS: Key = key(13, 37, 0, 0);
const K_CURRENT_USER: Key = key(13, 38, 0, 0);
const K_SUBNET: Key = key(13, 40, 0, 0);
const K_STARTUP_PRESET: Key = key(13, 43, 0, 0);
const K_MODEL_NUMBER: Key = key(13, 48, 0, 0);
const K_MODEL_FIRMWARE: Key = key(13, 49, 0, 0);
const K_MODEL_NAME: Key = key(13, 50, 0, 0);
const K_PIN: Key = key(13, 51, 0, 0);
const K_BUILD_NUMBER: Key = key(13, 53, 0, 0);
const K_IP: Key = key(13, 87, 0, 0);

/// SW_VERSION 4.0.0 encoded `major<<16 | minor<<8 | patch` (5.1).
pub const SW_VERSION: i64 = 4 << 16;
/// From the factory image firmware name "SBD44 D4 20250313.51023"
/// (device-model.md 7.3).
pub const BUILD_NUMBER: i64 = 51023;
/// Unknown on real hardware; the skin id's last byte is used.
pub const MODEL_NUMBER: i64 = 51;
/// HW status after power-on and after a recall on the real unit (11.9). Bit
/// 0 (InitRunning) is set in all captured values, so it is kept.
pub const DEFAULT_STATUS: i64 = 0x7501;

/// ADC indices rotated through, as captured (4.3): 24 = unit temperature
/// sensors 0/1, the others read 0.
const ADC_ROTATION: [u8; 4] = [24, 30, 38, 44];

/// Developer rights: all defined bits (6).
pub const RIGHTS_DEVELOPER: u32 = 0x0FFF_C01F;
pub const RIGHTS_ADMIN: u32 = RIGHTS_DEVELOPER
    & !(access::DEVELOPER_ACCESS_RIGHTS | access::UPGRADE_FIRMWARE | access::SHOW_FULL_SKIN);
pub const RIGHTS_USER: u32 = access::IN_CHANNEL | access::OUT_CHANNEL | access::LOAD_PRESET;
pub const RIGHTS_LOCKED: u32 = access::LOAD_PRESET;

#[derive(Debug, Clone)]
pub struct DeviceCfg {
    pub passwords: Vec<(u32, String)>,
    pub start_locked: bool,
    pub enforce_rights: bool,
    pub signal_db: f64,
    pub fixed_meters: Option<MeterFrame>,
    pub meters_in_get_replies: bool,
    pub ip: u32,
    pub subnet: u32,
    pub seed: u64,
}

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    /// Uniform in [0, 1).
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Uniform in [-1, 1).
    fn sym(&mut self) -> f64 {
        self.unit() * 2.0 - 1.0
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub values: HashMap<Key, Value>,
    pub raw: HashMap<Key, Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Preset {
    pub name: String,
    pub snap: Snapshot,
}

/// A value as stored: typed, or opaque bytes (UI_CONTROL, FIR blocks).
enum Stored {
    V(Value),
    Raw(Vec<u8>),
}

pub struct Device {
    cfg: DeviceCfg,
    catalog: HashMap<Key, &'static ParamDef>,
    factory: Snapshot,
    values: HashMap<Key, Value>,
    raw: HashMap<Key, Vec<u8>>,
    /// Index 0 unused; slots 1..=100.
    presets: Vec<Option<Preset>>,
    last: Option<Preset>,
    pub violations: Vec<String>,
    pub requests: usize,
    dirty: bool,
    rng: Rng,
    signal: [f64; 4],
    temps: [f64; 2],
    adc_idx: usize,
    last_meter: Instant,
}

/// Keys that belong to a preset (DSP state). A SET of one of them marks the
/// preset as changed (5.3 bit 9). Channel names, mixer and FIR live in the
/// preset slot of the factory image (device-model.md 7.2).
pub fn is_preset_key(k: &Key) -> bool {
    match k.struct_id.0 {
        0..=8 | 10 | 12 | 14 | 15 | 16 => true,
        9 => k.member_id == M::DELAY,
        13 => k.member_id == M::INPUT_SELECT,
        _ => false,
    }
}

/// Allowed string characters (5.1).
fn allowed_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b" #$%&*\"+!?/-_.,^@<>=;:{}[]|()".contains(&c)
}

/// Decode a string value per 5.1: bytes < 128, allowed characters only,
/// truncated to the field length. Trailing padding is trimmed for storage.
pub fn sanitize(bytes: &[u8], n: usize) -> String {
    let s: String = bytes
        .iter()
        .take(n)
        .filter(|&&c| allowed_char(c))
        .map(|&c| c as char)
        .collect();
    s.trim_end().to_string()
}

fn sanitize_str(s: &str, n: usize) -> String {
    sanitize(s.as_bytes(), n)
}

/// Encode a value for an RSP (5.1): strings space-padded, no NUL.
fn encode(fmt: Format, v: &Value) -> Vec<u8> {
    match (fmt, v) {
        (Format::Str(n), Value::Str(s)) => {
            let mut b = sanitize_str(s, n).into_bytes();
            b.resize(n, b' ');
            b
        }
        _ => value::encode(fmt, v),
    }
}

fn rsp(k: Key, mut bytes: Vec<u8>) -> Fragment {
    let mut data = vec![k.struct_id.0, k.member_id.0, k.channel, k.index];
    data.append(&mut bytes);
    Fragment {
        opcode: opcode::RSP,
        data,
    }
}

/// `(9,16,n,0)` with n > 0: a preset slot name.
fn is_slot_name(k: Key) -> bool {
    k.struct_id == S::PRESET_GLOBAL && k.member_id == M::SHORT_NAME && k.channel > 0 && k.index == 0
}

fn ch_name(ch: u8) -> String {
    if ch >= OUTPUT_BASE {
        format!("Out {}", ch - OUTPUT_BASE + 1)
    } else {
        format!("In {}", ch + 1)
    }
}

/// Factory DSP + global state (device-model.md 3.x, 4.x, 7.3).
fn factory_state(cfg: &DeviceCfg) -> (HashMap<Key, Value>, HashMap<Key, Vec<u8>>) {
    let m = &SBD44_D4;
    let mut v: HashMap<Key, Value> = HashMap::new();
    for p in m.all_params() {
        let val = match p.def.kind {
            Kind::Text(_) => Value::Str(String::new()),
            Kind::Command => continue,
            _ => Value::Int(p.def.default),
        };
        v.insert(p.key, val);
    }
    let mut set = |k: Key, val: Value| {
        v.insert(k, val);
    };
    for ch in m.channels() {
        set(key(14, 16, ch, 0), Value::Str(ch_name(ch)));
        // Factory PEQ: 20, 40 .. 10240, then 67, 200, 600, 1800, 5400 (7.3).
        for b in 0..m.peq_bands(ch) {
            let f = if b < 10 {
                20 << b
            } else {
                [67, 200, 600, 1800, 5400][usize::from(b - 10)]
            };
            set(key(5, 1, ch, b), Value::Int(f));
            set(key(5, 2, ch, b), Value::Int(10));
        }
        // Crossover gain/Q members read at bootstrap but absent from the
        // skin (5.2, UNCERTAIN meaning).
        for s in [3, 4] {
            set(key(s, 0, ch, 0), Value::Int(0));
            set(key(s, 2, ch, 0), Value::Int(7));
        }
        // Compressor num-0 threshold: 18.6 dB on outputs, 24 dB on inputs
        // in "Factory Default" (device-model.md 3.5, 7.3).
        let out = ch >= OUTPUT_BASE;
        set(key(12, 4, ch, 0), Value::Int(if out { 1860 } else { 2400 }));
        if out {
            for i in m.input_channels() {
                set(
                    key(1, 0, ch, i),
                    Value::Int(if i == ch - OUTPUT_BASE { 0 } else { -4800 }),
                );
            }
        } else {
            set(key(13, 44, ch, 0), Value::Int(0x10 + i64::from(ch)));
        }
    }
    // The unit's own empty preset overrides the model defaults (11.11).
    for (k, val) in empty_preset() {
        set(k, val);
    }
    set(K_UNIT_NAME, Value::Str("SBD44".into()));
    set(K_SW_VERSION, Value::Int(SW_VERSION));
    set(K_BUILD_NUMBER, Value::Int(BUILD_NUMBER));
    set(K_MODEL_FIRMWARE, Value::Int(0));
    set(K_MODEL_NUMBER, Value::Int(MODEL_NUMBER));
    set(K_MODEL_NAME, Value::Str("SBD44 D4".into()));
    set(
        K_CURRENT_USER,
        Value::Int(i64::from(if cfg.start_locked {
            user::LOCKED
        } else {
            user::ADMIN
        })),
    );
    set(K_STATUS, Value::Int(DEFAULT_STATUS));
    set(K_STANDBY_DELAY, Value::Int(15 * 60_000));
    set(K_STARTUP_PRESET, Value::Int(1));
    set(K_IP, Value::Int(i64::from(cfg.ip)));
    set(K_SUBNET, Value::Int(i64::from(cfg.subnet)));
    set(K_PRESET_NUMBER, Value::Int(1));
    set(K_PRESET_NAME, Value::Str("Factory Default".into()));
    set(key(9, 17, 0, 0), Value::Str(String::new()));
    set(K_CHECK_PASSWORD, Value::Str(String::new()));
    set(K_PIN, Value::Int(0));
    set(key(13, 52, 0, 0), Value::Int(0));
    set(key(13, 36, 0, 0), Value::Int(0));
    for lvl in 1..=4u8 {
        let pw = cfg
            .passwords
            .iter()
            .find(|(l, _)| *l == u32::from(lvl))
            .map(|(_, p)| sanitize_str(p, 8));
        set(key(13, 28, lvl, 0), Value::Str(pw.unwrap_or_default()));
        set(key(9, 28, lvl, 0), Value::Str(String::new()));
    }
    for (lvl, r) in [
        (2u8, RIGHTS_DEVELOPER),
        (3, RIGHTS_ADMIN),
        (4, RIGHTS_USER),
        (5, RIGHTS_LOCKED),
    ] {
        set(key(13, 31, 0, lvl), Value::Int(i64::from(r)));
        set(key(9, 31, 0, lvl), Value::Int(3));
    }
    let mut raw = HashMap::new();
    // UI_CONTROL (32,64,ui/256,ui%256), 8 bytes each (5.2).
    for ui in 0..512u16 {
        raw.insert(key(32, 64, (ui >> 8) as u8, ui as u8), vec![0u8; 8]);
    }
    // FIR blocks (3.4): outputs 1-4 own blocks 0-3, halves at 0 and 72.
    // Factory image holds unit impulses (device-model.md 3.7).
    for block in 0..4u8 {
        for half in [0u8, 72] {
            let mut b = vec![0u8; 72 * 4];
            if half == 0 {
                b[..4].copy_from_slice(&i32::MAX.to_be_bytes());
            }
            raw.insert(key(16, 128, block, half), b);
        }
    }
    (v, raw)
}

/// The empty preset of the real unit as key/raw-value pairs. Raw values are
/// not clamped: the unit's output limiters read 13.1 dB, above the 12.6 dB
/// the model accepts for writes.
pub fn empty_preset() -> Vec<(Key, Value)> {
    let setup = Setup::from_toml(EMPTY_PRESET_TOML).expect("embedded empty preset parses");
    let mut out = Vec::new();
    for (path, p) in setup::paths(&SBD44_D4) {
        let Some(ev) = setup.values.get(&path) else {
            continue;
        };
        let raw = match (p.def.kind, ev) {
            (Kind::Number { scale, .. }, EngValue::Number(n)) => {
                Value::Int((n * scale).round() as i64)
            }
            _ => match setup::to_raw(&p, ev) {
                Ok(v) => v,
                Err(e) => panic!("embedded empty preset: {path}: {e}"),
            },
        };
        out.push((p.key, raw));
    }
    out
}

/// Whether the real unit copies a write of `k` to the linked partner channel
/// (the same rule the app mirrors with).
fn mirrors(k: &Key) -> bool {
    is_preset_key(k)
        && !matches!(
            k.struct_id,
            S::LINK
                | S::CHANNEL
                | S::GLOBAL
                | S::PRESET_GLOBAL
                | S::MIXER
                | S::COMMAND
                | S::MUTE
                | S::UI_CONTROL
        )
}

/// Link flag key of the pair a channel belongs to.
fn link_key(ch: u8) -> Key {
    key(S::LINK.0, M::LINK.0, ch & !1, 2)
}

fn snapshot_of(values: &HashMap<Key, Value>, raw: &HashMap<Key, Vec<u8>>) -> Snapshot {
    Snapshot {
        values: values
            .iter()
            .filter(|(k, _)| is_preset_key(k))
            .map(|(k, v)| (*k, v.clone()))
            .collect(),
        raw: raw
            .iter()
            .filter(|(k, _)| is_preset_key(k))
            .map(|(k, v)| (*k, v.clone()))
            .collect(),
    }
}

impl Device {
    pub fn new(cfg: DeviceCfg) -> Self {
        let catalog = SBD44_D4
            .all_params()
            .into_iter()
            .map(|p| (p.key, p.def))
            .collect();
        let (values, raw) = factory_state(&cfg);
        let factory = snapshot_of(&values, &raw);
        let mut presets: Vec<Option<Preset>> = vec![None; usize::from(PRESET_SLOTS) + 1];
        presets[1] = Some(Preset {
            name: "Factory Default".into(),
            snap: factory.clone(),
        });
        // Presets 2..5 differ from Factory Default only by 24 dB limiter and
        // compressor thresholds everywhere (device-model.md 7.3).
        let mut open = factory.clone();
        for (k, v) in open.values.iter_mut() {
            if (k.struct_id == S::LIMITER || k.struct_id == S::COMPRESSOR)
                && k.member_id == M::THRESHOLD
                && k.index == 0
            {
                *v = Value::Int(2400);
            }
        }
        for (n, slot) in presets.iter_mut().enumerate().take(6).skip(2) {
            *slot = Some(Preset {
                name: format!("Preset {n}"),
                snap: open.clone(),
            });
        }
        let rng = Rng::new(cfg.seed);
        let base = cfg.signal_db;
        Self {
            catalog,
            factory,
            values,
            raw,
            presets,
            last: None,
            violations: Vec::new(),
            requests: 0,
            dirty: false,
            rng,
            signal: [base; 4],
            temps: [38.0, 36.0],
            adc_idx: 0,
            last_meter: Instant::now(),
            cfg,
        }
    }

    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn violation(&mut self, msg: String) {
        warn!("NEVER-SEND violation: {msg}");
        self.violations.push(msg);
    }

    fn int(&self, k: Key) -> i64 {
        self.values.get(&k).and_then(Value::as_int).unwrap_or(0)
    }

    fn text(&self, k: Key) -> String {
        self.values
            .get(&k)
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    }

    fn status(&self) -> u32 {
        self.int(K_STATUS) as u32
    }

    fn set_status_bit(&mut self, bit: u32, on: bool) {
        let s = if on {
            self.status() | bit
        } else {
            self.status() & !bit
        };
        self.values.insert(K_STATUS, Value::Int(i64::from(s)));
    }

    fn current_user(&self) -> u32 {
        self.int(K_CURRENT_USER) as u32
    }

    /// Effective rights (6): USER_ACCESS_RIGHTS[user] AND (preset rights |
    /// ~3); Factory and AllDSP get everything.
    pub fn effective_rights(&self) -> u32 {
        let u = self.current_user();
        if u <= user::FACTORY {
            return u32::MAX;
        }
        let ur = self.int(key(13, 31, 0, u as u8)) as u32;
        let pr = self
            .values
            .get(&key(9, 31, 0, u as u8))
            .and_then(Value::as_int)
            .map_or(u32::MAX, |v| v as u32);
        ur & (pr | !3)
    }

    fn temperature(&self) -> u8 {
        self.temps[0].round().clamp(0.0, 255.0) as u8
    }

    fn preset_slot_name(&self, n: u8) -> String {
        match self.presets.get(usize::from(n)).and_then(Option::as_ref) {
            Some(p) => p.name.clone(),
            None => "Empty".into(),
        }
    }

    fn read(&self, k: Key) -> Option<Stored> {
        match (k.struct_id.0, k.member_id.0) {
            (13, 30) if k.channel == 0 && k.index == 0 => {
                return Some(Stored::V(Value::Int(i64::from(self.effective_rights()))));
            }
            // AMP_READINGS(_2): byte 0 = temperature, other bytes 0 as in
            // the capture 0x00000018 (5.2, UNCERTAIN semantics).
            (13, 37) | (13, 39) if k.index == 0 => {
                return Some(Stored::V(Value::Int(i64::from(self.temperature()))));
            }
            (9, 16) if k.channel > 0 && k.index == 0 => {
                return (k.channel <= PRESET_SLOTS)
                    .then(|| Stored::V(Value::Str(self.preset_slot_name(k.channel))));
            }
            // Commands are pulses; they read back 0.
            (11, 26) if k.channel == 0 => return Some(Stored::V(Value::Int(0))),
            _ => {}
        }
        if let Some(v) = self.values.get(&k) {
            return Some(Stored::V(v.clone()));
        }
        self.raw.get(&k).map(|b| Stored::Raw(b.clone()))
    }

    fn read_bytes(&self, k: Key) -> Option<Vec<u8>> {
        Some(match self.read(k)? {
            Stored::V(v) => encode(k.member_id.format(), &v),
            Stored::Raw(b) => b,
        })
    }

    /// Typed value of a key as a GET would return it.
    pub fn value(&self, k: Key) -> Option<Value> {
        match self.read(k)? {
            Stored::V(v) => Some(v),
            Stored::Raw(_) => None,
        }
    }

    pub fn set_value(&mut self, k: Key, v: Value) {
        if k.struct_id == S::PRESET_GLOBAL && k.member_id == M::SHORT_NAME && k.channel > 0 {
            if let (Some(Some(p)), Some(s)) =
                (self.presets.get_mut(usize::from(k.channel)), v.as_str())
            {
                p.name = s.to_string();
            }
        } else {
            self.values.insert(k, v);
        }
        self.dirty = true;
    }

    fn exists(&self, k: &Key) -> bool {
        self.values.contains_key(k)
            || self.raw.contains_key(k)
            || (k.struct_id == S::PRESET_GLOBAL && k.member_id == M::SHORT_NAME && k.index == 0 && k.channel <= PRESET_SLOTS)
            // Pre-block-mode FIR coefficients (3.4): accepted and stored.
            || (k.struct_id == S::FIR && k.member_id.0 >= 128)
    }

    /// Process one request; returns the reply fragments (without CHECKSUM)
    /// and a one-line summary for the trace. `None`: the request was applied
    /// but its answer is too large and the unit sends no reply (11.3).
    pub fn handle(&mut self, items: &[RawItem]) -> Option<(Vec<Fragment>, String)> {
        self.requests += 1;
        let has_set = items.iter().any(|i| i.op != opcode::GET);
        // Poll and SET replies carry meters; a pure-GET reply carries only
        // RSPs (4.2, capture G3).
        let meters = items.is_empty() || has_set || self.cfg.meters_in_get_replies;
        let mut frags = if meters { self.meters() } else { Vec::new() };
        let n_meter = frags.len();
        // Empty preset slots asked for in this request, answered once (11.6).
        let mut empties: Vec<u8> = Vec::new();
        for it in items {
            if it.op == opcode::GET
                && is_slot_name(it.key)
                && self
                    .presets
                    .get(usize::from(it.key.channel))
                    .is_some_and(Option::is_none)
                && !empties.contains(&it.key.channel)
            {
                empties.push(it.key.channel);
            }
        }
        for it in items {
            match it.op {
                opcode::GET if is_slot_name(it.key) => {
                    self.get_slot_name(it.key.channel, &empties, &mut frags)
                }
                opcode::GET => self.handle_get(it.key, &mut frags),
                _ => {
                    if let Some((k, b)) = self.handle_set(it) {
                        frags.push(rsp(k, b));
                    }
                }
            }
        }
        // The unit answers about 780 bytes of RSP items per reply and sends
        // nothing at all when the answer would be far larger (11.3). The
        // vendor client re-requests unanswered keys.
        let fsize = |f: &Fragment| {
            if f.opcode == opcode::ACTIVITY_LOG {
                1 + f.data.len()
            } else {
                2 + f.data.len()
            }
        };
        let rsp_total: usize = frags[n_meter..]
            .iter()
            .filter(|f| f.opcode == opcode::RSP)
            .map(fsize)
            .sum();
        if rsp_total > RSP_NO_REPLY {
            debug!("reply of {rsp_total} RSP bytes exceeds {RSP_NO_REPLY}: no reply");
            return None;
        }
        let mut used = 0usize;
        let mut cut = false;
        let mut dropped = 0usize;
        let mut kept: Vec<Fragment> = Vec::with_capacity(frags.len());
        for (i, f) in frags.into_iter().enumerate() {
            if i >= n_meter && f.opcode == opcode::RSP {
                if cut || used + fsize(&f) > RSP_BUDGET {
                    cut = true;
                    dropped += 1;
                    continue;
                }
                used += fsize(&f);
            }
            kept.push(f);
        }
        let mut frags = kept;
        if dropped > 0 {
            debug!("reply budget: dropping {dropped} RSPs beyond {RSP_BUDGET} bytes");
        }
        // The vendor client reads each reply with a single recv(1280) and drops
        // any frame that is not complete in it (d_protocol.py:2432, 4918).
        let mut size = 0usize;
        let mut keep = frags.len();
        for (i, f) in frags.iter().enumerate() {
            if size + fsize(f) > MAX_REPLY_PAYLOAD {
                keep = i;
                break;
            }
            size += fsize(f);
        }
        frags.truncate(keep);
        let rsps: Vec<String> = frags[n_meter.min(frags.len())..]
            .iter()
            .map(describe_fragment)
            .collect();
        let summary = format!(
            "{}{} RSP [{}]",
            if meters { "meters + " } else { "" },
            rsps.len(),
            rsps.join(", ")
        );
        Some((frags, summary))
    }

    /// Preset slot name RSP: the index carries the preset count. Empty slots
    /// are answered once per request with a first byte 0 followed by the
    /// numbers of the further empty slots asked for (11.6).
    fn get_slot_name(&self, n: u8, empties: &[u8], out: &mut Vec<Fragment>) {
        let Some(slot) = self.presets.get(usize::from(n)) else {
            return;
        };
        let k = key(9, 16, n, PRESET_COUNT_INDEX);
        match slot {
            Some(p) => out.push(rsp(
                k,
                encode(M::SHORT_NAME.format(), &Value::Str(p.name.clone())),
            )),
            None if empties.first() == Some(&n) => {
                let mut b = vec![0u8];
                b.extend_from_slice(&empties[1..]);
                b.resize(16, 0);
                out.push(rsp(k, b));
            }
            None => {}
        }
    }

    fn handle_get(&mut self, k: Key, out: &mut Vec<Fragment>) {
        if k.struct_id == S::GLOBAL && k.member_id == M::ACTIVITY_LOG {
            out.push(self.activity_log(k.index));
            return;
        }
        // A GET of any member of a PEQ band returns the whole band (11.4).
        if k.struct_id == S::PEQ && self.values.contains_key(&k) {
            for m in [M::TYPE, M::FREQ, M::Q, M::GAIN, M::ON] {
                let bk = Key::new(S::PEQ, m, k.channel, k.index);
                if let Some(b) = self.read_bytes(bk) {
                    out.push(rsp(bk, b));
                }
            }
            return;
        }
        let Some(b) = self.read_bytes(k) else {
            debug!(
                "GET of unknown key {k} ({},{},{},{}): no RSP",
                k.struct_id.0, k.member_id.0, k.channel, k.index
            );
            return;
        };
        out.push(rsp(k, b));
        // GET substitutions (3.3): the device returns the substituted keys
        // as extra RSPs when the replacement key is read.
        let extras: &[Key] = match k {
            K_ACCESS_RIGHTS => &[K_PIN, K_MODEL_NUMBER, K_MODEL_FIRMWARE],
            K_SW_VERSION => &[K_BUILD_NUMBER, K_MODEL_NAME],
            K_CURRENT_USER => &[K_AMP_READINGS],
            _ => &[],
        };
        for &e in extras {
            if let Some(b) = self.read_bytes(e) {
                out.push(rsp(e, b));
            }
        }
    }

    fn echo(&self, k: Key) -> Option<(Key, Vec<u8>)> {
        self.read_bytes(k).map(|b| (k, b))
    }

    fn handle_set(&mut self, it: &RawItem) -> Option<(Key, Vec<u8>)> {
        let k = it.key;
        if it.op == opcode::FACTORY {
            self.violation(format!("FACTORY (opcode 10) item {k} = {}", hex(&it.value)));
            return self.echo(k);
        }
        if k.struct_id == S::COMMAND {
            return self.command(k, &it.value);
        }
        match (k.struct_id.0, k.member_id.0) {
            (13, 48) => {
                self.violation(format!("SET MODEL_NUMBER {k} = {}", hex(&it.value)));
                return self.echo(k);
            }
            // Read-only keys: echo the unchanged value.
            (13, 30)
            | (13, 33)
            | (13, 37)
            | (13, 38)
            | (13, 39)
            | (13, 49)
            | (13, 50)
            | (13, 53)
            | (13, 59) => {
                debug!("SET of read-only key {k} ignored");
                return self.echo(k);
            }
            _ => {}
        }
        // Opaque byte keys: FIR blocks and UI_CONTROL.
        if let Some(cur) = self.raw.get(&k) {
            let mut b = it.value.clone();
            b.resize(cur.len(), 0);
            if self.cfg.enforce_rights && !self.allowed(k) {
                return self.echo(k);
            }
            self.raw.insert(k, b);
            self.mark_changed(k);
            return self.echo(k);
        }
        if !self.exists(&k) {
            debug!(
                "SET of unknown key {k} ({},{},{},{}) = {}: no RSP",
                k.struct_id.0,
                k.member_id.0,
                k.channel,
                k.index,
                hex(&it.value)
            );
            return None;
        }
        let fmt = k.member_id.format();
        let new = match fmt {
            Format::Str(n) => Value::Str(sanitize(&it.value, n)),
            _ => match value::decode(fmt, &it.value) {
                Ok(v) => v,
                Err(_) => {
                    warn!("SET {k}: value {} too short for {fmt:?}", hex(&it.value));
                    return self.echo(k);
                }
            },
        };
        if self.cfg.enforce_rights && !self.allowed(k) {
            info!(
                "SET {k} rejected: rights {:#x} of user {}",
                self.effective_rights(),
                user::name(self.current_user())
            );
            return self.echo(k);
        }
        let new = match new {
            Value::Int(raw) => Value::Int(self.clamp(k, raw)?),
            s => s,
        };
        if k == K_STATUS {
            return self.echo(k);
        }
        self.store(k, new);
        self.echo(k)
    }

    /// Clamp to the model range (`ParamDef::clamp`). `None` = refuse.
    fn clamp(&mut self, k: Key, raw: i64) -> Option<i64> {
        if k == K_STATUS {
            // HW status flags: read-modify-write, read-only bits kept (5.3).
            let new = raw as u32;
            if new & status::PREPARE_FOR_FIRMWARE_UPDATE != 0 {
                self.violation(format!(
                    "SET HW status flags {new:#010x} with PrepareForFirmwareUpdate (0x800)"
                ));
                return Some(raw);
            }
            let old = self.status();
            let merged = (old & status::READ_ONLY_MASK) | (new & !status::READ_ONLY_MASK);
            self.values.insert(K_STATUS, Value::Int(i64::from(merged)));
            self.dirty = true;
            return Some(i64::from(merged));
        }
        Some(match self.catalog.get(&k) {
            Some(def) => def.clamp(raw),
            None => raw,
        })
    }

    fn store(&mut self, k: Key, v: Value) {
        if k.struct_id == S::PRESET_GLOBAL && k.member_id == M::SHORT_NAME && k.channel > 0 {
            // Direct rename of a stored slot. Renaming an empty slot is
            // ignored (the read-back stays "Empty").
            if let (Some(Some(p)), Some(s)) =
                (self.presets.get_mut(usize::from(k.channel)), v.as_str())
            {
                p.name = s.to_string();
                self.dirty = true;
            }
            return;
        }
        if k == K_CHECK_PASSWORD {
            self.login(v.as_str().unwrap_or_default());
        }
        if k == K_IP || k == K_SUBNET {
            info!(
                "{} staged: {} (apply with command 14)",
                if k == K_IP { "IP" } else { "subnet" },
                ipv4(v.as_int().unwrap_or(0))
            );
        }
        self.values.insert(k, v.clone());
        // A linked pair copies every write onto the partner (11.11).
        if mirrors(&k) && self.int(link_key(k.channel)) != 0 {
            let partner = Key::new(k.struct_id, k.member_id, k.channel ^ 1, k.index);
            if self.values.contains_key(&partner) {
                self.values.insert(partner, v);
            }
        }
        self.mark_changed(k);
    }

    fn mark_changed(&mut self, k: Key) {
        if is_preset_key(&k) {
            self.set_status_bit(status::PRESET_CHANGED, true);
        }
        self.dirty = true;
    }

    /// Login (6, device-model.md 4.4): compare against (13,28,lvl,0).
    fn login(&mut self, typed: &str) {
        if typed.is_empty() {
            return;
        }
        for lvl in 1..=4u8 {
            let pw = self.text(key(13, 28, lvl, 0));
            if !pw.is_empty() && pw == typed {
                info!("login: user level {} ({})", lvl, user::name(u32::from(lvl)));
                self.values
                    .insert(K_CURRENT_USER, Value::Int(i64::from(lvl)));
                return;
            }
        }
        info!(
            "login failed; user stays {}",
            user::name(self.current_user())
        );
    }

    /// Right required for a SET (only with `--enforce-rights`, 6).
    fn allowed(&self, k: Key) -> bool {
        let need = if is_preset_key(&k) {
            if k.channel >= OUTPUT_BASE {
                access::OUT_CHANNEL
            } else {
                access::IN_CHANNEL
            }
        } else {
            match (k.struct_id.0, k.member_id.0) {
                (13, 16) => access::UNIT_NAME,
                (13, 34) | (13, 35) | (13, 40) | (13, 43) | (13, 87) => access::UNIT_CONFIGURATION,
                (13, 28) => level_right(k.channel),
                (13, 31) | (9, 31) => level_right(k.index),
                _ => 0,
            }
        };
        need == 0 || self.effective_rights() & need != 0
    }

    fn command_allowed(&self, code: u8) -> bool {
        let r = self.effective_rights();
        let slot_empty = self.selected_preset().is_none();
        let need = match code {
            1 | 25 => {
                access::LOAD_PRESET
                    | if slot_empty && code == 1 {
                        access::LOAD_EMPTY_PRESET
                    } else {
                        0
                    }
            }
            26 => access::LOAD_EMPTY_PRESET,
            2 | 24 => access::SAVE_PRESET,
            14 | 19 => access::UNIT_CONFIGURATION,
            _ => 0,
        };
        r & need == need
    }

    fn selected(&self) -> u8 {
        self.int(K_PRESET_NUMBER).clamp(1, i64::from(PRESET_SLOTS)) as u8
    }

    fn selected_preset(&self) -> Option<&Preset> {
        self.presets
            .get(usize::from(self.selected()))
            .and_then(Option::as_ref)
    }

    /// Commands (5.2): `(11,26,0,code) = 1` is a pulse; echo 1 when accepted.
    fn command(&mut self, k: Key, v: &[u8]) -> Option<(Key, Vec<u8>)> {
        let code = k.index;
        let reply = |x: u8| Some((k, vec![x]));
        if FORBIDDEN_COMMANDS.contains(&code) {
            self.violation(format!("forbidden command {code} ({k}) = {}", hex(v)));
            return reply(0);
        }
        if v.first().copied().unwrap_or(0) == 0 {
            debug!("command {code} written with 0: no action");
            return reply(0);
        }
        if self.cfg.enforce_rights && !self.command_allowed(code) {
            info!(
                "command {code} rejected: rights {:#x}",
                self.effective_rights()
            );
            return reply(0);
        }
        match code {
            1 => {
                let n = self.selected();
                match self.selected_preset().cloned() {
                    Some(p) => {
                        info!("recall preset {n} \"{}\"", p.name);
                        self.recall(&p);
                    }
                    None => {
                        info!("recall of empty preset {n}: loading empty preset");
                        self.load_empty();
                    }
                }
            }
            2 => {
                let n = self.selected();
                let mut name = self.text(K_PRESET_NAME);
                if name.is_empty() || name == "Empty" {
                    name = format!("Preset {n}");
                    self.values.insert(K_PRESET_NAME, Value::Str(name.clone()));
                }
                info!("store preset {n} \"{name}\"");
                self.presets[usize::from(n)] = Some(Preset {
                    name,
                    snap: snapshot_of(&self.values, &self.raw),
                });
                self.set_status_bit(status::PRESET_CHANGED, false);
            }
            3 => info!("command 3: reset communication"),
            4 => {
                info!("command 4: go to standby");
                self.set_status_bit(status::STANDBY, true);
            }
            5 => {
                info!("command 5: exit standby");
                self.set_status_bit(status::STANDBY, false);
            }
            6 => info!(
                "command 6: LOCATE (identify) unit \"{}\"",
                self.text(K_UNIT_NAME)
            ),
            14 => info!(
                "command 14: activate network settings IP {} subnet {} (not rebinding)",
                ipv4(self.int(K_IP)),
                ipv4(self.int(K_SUBNET))
            ),
            16 => info!("command 16: mirror FIR"),
            19 => info!("command 19: write global"),
            20 => info!("command 20: login"),
            24 => {
                info!("command 24: save last preset");
                let name = self.text(K_PRESET_NAME);
                self.last = Some(Preset {
                    name,
                    snap: snapshot_of(&self.values, &self.raw),
                });
            }
            25 => match self.last.clone() {
                Some(p) => {
                    info!("command 25: load last preset \"{}\"", p.name);
                    self.recall(&p);
                }
                None => info!("command 25: no last preset stored"),
            },
            26 => {
                info!("command 26: load empty preset");
                self.load_empty();
            }
            30 => info!(
                "command 30: load speaker from library (channel {})",
                k.channel
            ),
            32 => info!("command 32: start test"),
            _ => {
                warn!("unknown command {code}");
                return reply(0);
            }
        }
        self.dirty = true;
        reply(1)
    }

    fn recall(&mut self, p: &Preset) {
        for (k, v) in &p.snap.values {
            self.values.insert(*k, v.clone());
        }
        for (k, v) in &p.snap.raw {
            self.raw.insert(*k, v.clone());
        }
        self.values
            .insert(K_PRESET_NAME, Value::Str(p.name.clone()));
        self.derive_comp();
        self.set_status_bit(status::PRESET_CHANGED, false);
    }

    /// Output compressor block 0 is derived from the limiter on every load:
    /// ratio 25.5, hold 0, release = limiter release (11.11). Inputs are left
    /// alone: the real empty preset holds 50 ms hold there.
    fn derive_comp(&mut self) {
        for ch in SBD44_D4.output_channels() {
            let ps = SBD44_D4.channel_params(ch);
            let find = |id: &str| ps.iter().find(|p| p.def.id == id).map(|p| p.key);
            let (Some(ratio), Some(hold), Some(rel), Some(lim)) = (
                find("comp.ratio"),
                find("comp.hold"),
                find("comp.release"),
                find("limiter.release"),
            ) else {
                continue;
            };
            let lim_release = self.int(lim);
            self.values.insert(ratio, Value::Int(255));
            self.values.insert(hold, Value::Int(0));
            self.values.insert(rel, Value::Int(lim_release));
        }
    }

    /// Power cycle (docs/protocol.md 5.2, STARTUP_PRESET (13,43)): the DSP
    /// state comes back from the startup preset slot (low byte 1..=100), or
    /// stays what it was at power-off for "last setting" (252, the unit
    /// keeps it in its last-setting flash slot, device-model.md 7.1). An
    /// empty startup slot loads the empty preset, like a recall of it.
    /// Standby ends and the login level returns to the power-on level.
    pub fn power_cycle(&mut self) {
        let startup = self.int(K_STARTUP_PRESET) & 0xFF;
        let changed = self.status() & status::PRESET_CHANGED;
        if startup == 252 {
            info!("power cycle: restoring last setting");
        } else {
            let n = startup.clamp(1, i64::from(PRESET_SLOTS)) as u8;
            self.values
                .insert(K_PRESET_NUMBER, Value::Int(i64::from(n)));
            match self.selected_preset().cloned() {
                Some(p) => {
                    info!("power cycle: loading startup preset {n} \"{}\"", p.name);
                    self.recall(&p);
                }
                None => {
                    info!("power cycle: startup preset {n} is empty, loading empty preset");
                    self.load_empty();
                }
            }
        }
        let mut st = DEFAULT_STATUS as u32 & !status::PRESET_CHANGED;
        if startup == 252 {
            st |= changed;
        }
        self.values.insert(K_STATUS, Value::Int(i64::from(st)));
        let lvl = if self.cfg.start_locked {
            user::LOCKED
        } else {
            user::ADMIN
        };
        self.values
            .insert(K_CURRENT_USER, Value::Int(i64::from(lvl)));
        self.dirty = true;
    }

    /// Value of a key stored in preset slot `n` (tests).
    pub fn preset_value(&self, n: u8, k: Key) -> Option<Value> {
        let p = self.presets.get(usize::from(n))?.as_ref()?;
        p.snap.values.get(&k).cloned()
    }

    /// Forget a key: the unit no longer answers GETs of it (e.g. a unit that
    /// does not report MODEL_FIRMWARE).
    pub fn remove_value(&mut self, k: Key) {
        self.values.remove(&k);
        self.dirty = true;
    }

    fn load_empty(&mut self) {
        let p = Preset {
            name: "Empty".into(),
            snap: self.factory.clone(),
        };
        self.recall(&p);
    }

    // ---- meters -------------------------------------------------------

    /// VU_IN, VU_OUT, GR_IN, GR_OUT, ADC fragments in capture order (4.2).
    fn meters(&mut self) -> Vec<Fragment> {
        let f = match self.cfg.fixed_meters {
            Some(f) => f,
            None => self.synth_meters(),
        };
        let b = |v: [i8; 4]| v.iter().map(|&x| x as u8).collect::<Vec<u8>>();
        vec![
            Fragment {
                opcode: opcode::VU_DATA_IN,
                data: b(f.vu_in),
            },
            Fragment {
                opcode: opcode::VU_DATA_OUT,
                data: b(f.vu_out),
            },
            Fragment {
                opcode: opcode::GR_DATA_IN,
                data: b(f.gr_in),
            },
            Fragment {
                opcode: opcode::GR_DATA_OUT,
                data: b(f.gr_out),
            },
            Fragment {
                opcode: opcode::ADC,
                data: f.adc.to_vec(),
            },
        ]
    }

    fn synth_meters(&mut self) -> MeterFrame {
        const FLOOR: f64 = -100.0;
        const OFF: i8 = -128;
        let now = Instant::now();
        let dt = now.duration_since(self.last_meter).as_secs_f64().min(1.0);
        self.last_meter = now;
        // Slow mean-reverting random walk around the configured level.
        let base = self.cfg.signal_db;
        for s in &mut self.signal {
            *s += (base - *s) * 0.5 * dt + self.rng.sym() * 4.0 * dt.sqrt();
            *s = s.clamp(base - 12.0, base + 12.0);
        }
        for t in &mut self.temps {
            *t = (*t + self.rng.sym() * 0.3 * dt.sqrt()).clamp(35.0, 45.0);
        }
        let q = |l: f64| -> i8 { l.round().clamp(FLOOR, 127.0) as i8 };
        let qg = |g: f64| -> i8 { g.round().clamp(0.0, 127.0) as i8 };
        let db = |d: &Device, k: Key| d.int(k) as f64 / 100.0;
        let standby = self.status() & status::STANDBY != 0;
        let mut f = MeterFrame {
            vu_in: [OFF; 4],
            vu_out: [OFF; 4],
            gr_in: [0; 4],
            gr_out: [0; 4],
            adc: [0; 3],
        };
        let mut post = [None::<f64>; 4];
        if !standby {
            for i in 0..4u8 {
                let gain = self.int(key(0, 0, i, 0));
                if self.int(key(7, 14, i, 0)) != 0 || gain <= -4800 {
                    continue;
                }
                let mut l =
                    self.signal[usize::from(i)] + self.rng.sym() * 0.5 + gain as f64 / 100.0;
                let thr = db(self, key(6, 4, i, 0));
                if l > thr {
                    f.gr_in[usize::from(i)] = qg(l - thr);
                    l = thr;
                }
                f.vu_in[usize::from(i)] = q(l);
                post[usize::from(i)] = Some(l);
            }
            for o in 0..4u8 {
                let ch = OUTPUT_BASE + o;
                let gain = self.int(key(0, 0, ch, 0));
                if self.int(key(7, 14, ch, 0)) != 0 || gain <= -4800 {
                    continue;
                }
                let routed = (0..4u8)
                    .filter_map(|i| {
                        let mix = self.int(key(1, 0, ch, i));
                        (mix > -4800).then_some(())?;
                        post[usize::from(i)].map(|l| l + mix as f64 / 100.0)
                    })
                    .fold(None::<f64>, |a, l| Some(a.map_or(l, |a| a.max(l))));
                let Some(mut l) = routed else {
                    f.vu_out[usize::from(o)] = q(FLOOR);
                    continue;
                };
                l += gain as f64 / 100.0;
                let thr = db(self, key(6, 4, ch, 0));
                if l > thr {
                    f.gr_out[usize::from(o)] = qg(l - thr);
                    l = thr;
                }
                f.vu_out[usize::from(o)] = q(l);
            }
        }
        let adc = ADC_ROTATION[self.adc_idx % ADC_ROTATION.len()];
        self.adc_idx += 1;
        f.adc = if adc == 24 {
            [
                adc,
                self.temps[0].round() as u8,
                self.temps[1].round() as u8,
            ]
        } else {
            [adc, 0, 0]
        };
        f
    }

    /// ACTIVITY_LOG fragment (4.3): page byte + 64 entries x 8 bytes.
    fn activity_log(&self, page: u8) -> Fragment {
        let mut data = vec![page];
        let t = u8::try_from((i64::from(self.temperature()) - 25).clamp(0, 75) / 5).unwrap_or(0);
        let lvl = u8::try_from(((self.cfg.signal_db + 64.0) / 6.0).round().clamp(0.0, 15.0) as i64)
            .unwrap_or(0);
        let st = self.status().to_le_bytes();
        for e in 0..64u8 {
            let b0 = if e == 0 { 0xE0 } else { e & 0x1F };
            data.extend_from_slice(&[
                b0,
                (t << 4) | t,
                (lvl << 4) | lvl,
                0,
                st[0],
                st[1],
                st[2],
                st[3],
            ]);
        }
        Fragment {
            opcode: opcode::ACTIVITY_LOG,
            data,
        }
    }

    // ---- persistence (key strings "s,m,c,i") ---------------------------

    pub fn to_persisted(&self) -> Persisted {
        Persisted {
            values: self
                .values
                .iter()
                .map(|(k, v)| (key_str(k), v.clone()))
                .collect(),
            raw: self
                .raw
                .iter()
                .map(|(k, v)| (key_str(k), hex_compact(v)))
                .collect(),
            presets: self
                .presets
                .iter()
                .enumerate()
                .filter_map(|(n, p)| p.as_ref().map(|p| (n as u8, PresetFile::from(p))))
                .collect(),
            last: self.last.as_ref().map(PresetFile::from),
        }
    }

    pub fn load_persisted(&mut self, p: Persisted) {
        for (k, v) in p.values {
            if let Some(k) = parse_key(&k) {
                self.values.insert(k, v);
            }
        }
        for (k, v) in p.raw {
            if let (Some(k), Some(b)) = (parse_key(&k), unhex(&v)) {
                self.raw.insert(k, b);
            }
        }
        self.presets = vec![None; usize::from(PRESET_SLOTS) + 1];
        for (n, f) in p.presets {
            if (1..=PRESET_SLOTS).contains(&n) {
                self.presets[usize::from(n)] = Some(f.into());
            }
        }
        self.last = p.last.map(Into::into);
        if self.cfg.start_locked {
            self.values
                .insert(K_CURRENT_USER, Value::Int(i64::from(user::LOCKED)));
        }
    }
}

fn level_right(lvl: u8) -> u32 {
    match u32::from(lvl) {
        user::USER => access::USER_ACCESS_RIGHTS,
        user::LOCKED => access::LOCKED_ACCESS_RIGHTS,
        user::ADMIN => access::ADMIN_ACCESS_RIGHTS,
        _ => access::DEVELOPER_ACCESS_RIGHTS,
    }
}

pub fn ipv4(v: i64) -> String {
    let v = v as u32;
    format!(
        "{}.{}.{}.{}",
        v >> 24,
        (v >> 16) & 255,
        (v >> 8) & 255,
        v & 255
    )
}

/// Trace form of a value: decoded with the member's format.
pub fn describe_value(k: Key, bytes: &[u8]) -> String {
    if k.struct_id == S::FIR_BLOCK || (k.struct_id == S::UI_CONTROL) {
        return format!(
            "<{} bytes: {}>",
            bytes.len(),
            if bytes.len() > 16 {
                format!("{} ..", hex(&bytes[..16]))
            } else {
                hex(bytes)
            }
        );
    }
    let fmt = k.member_id.format();
    match fmt {
        Format::Str(n) => format!("{:?}", sanitize(bytes, n)),
        _ => match value::decode(fmt, bytes) {
            Ok(v) => v.to_string(),
            Err(_) => format!("<short value {}>", hex(bytes)),
        },
    }
}

fn describe_fragment(f: &Fragment) -> String {
    if f.opcode == opcode::ACTIVITY_LOG {
        return format!("ACTIVITY_LOG page {}", f.data.first().copied().unwrap_or(0));
    }
    match f.key_value() {
        Some((k, v)) => format!("{k} = {}", describe_value(k, v)),
        None => format!("op{} {}", f.opcode, hex(&f.data)),
    }
}

pub fn describe_item(it: &RawItem) -> String {
    match it.op {
        opcode::GET => format!("GET {}", it.key),
        opcode::SET => format!("SET {} = {}", it.key, describe_value(it.key, &it.value)),
        opcode::FACTORY => format!("FACTORY {} = {}", it.key, describe_value(it.key, &it.value)),
        op => format!("op{op} {}", it.key),
    }
}

fn key_str(k: &Key) -> String {
    format!(
        "{},{},{},{}",
        k.struct_id.0, k.member_id.0, k.channel, k.index
    )
}

fn parse_key(s: &str) -> Option<Key> {
    let p: Vec<u8> = s
        .split(',')
        .map(|x| x.trim().parse().ok())
        .collect::<Option<_>>()?;
    (p.len() == 4).then(|| key(p[0], p[1], p[2], p[3]))
}

fn hex_compact(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    s.len().is_multiple_of(2).then_some(())?;
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PresetFile {
    pub name: String,
    pub values: BTreeMap<String, Value>,
    #[serde(default)]
    pub raw: BTreeMap<String, String>,
}

impl From<&Preset> for PresetFile {
    fn from(p: &Preset) -> Self {
        Self {
            name: p.name.clone(),
            values: p
                .snap
                .values
                .iter()
                .map(|(k, v)| (key_str(k), v.clone()))
                .collect(),
            raw: p
                .snap
                .raw
                .iter()
                .map(|(k, v)| (key_str(k), hex_compact(v)))
                .collect(),
        }
    }
}

impl From<PresetFile> for Preset {
    fn from(f: PresetFile) -> Self {
        Preset {
            name: f.name,
            snap: Snapshot {
                values: f
                    .values
                    .into_iter()
                    .filter_map(|(k, v)| Some((parse_key(&k)?, v)))
                    .collect(),
                raw: f
                    .raw
                    .into_iter()
                    .filter_map(|(k, v)| Some((parse_key(&k)?, unhex(&v)?)))
                    .collect(),
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Persisted {
    pub values: BTreeMap<String, Value>,
    #[serde(default)]
    pub raw: BTreeMap<String, String>,
    #[serde(default)]
    pub presets: BTreeMap<u8, PresetFile>,
    #[serde(default)]
    pub last: Option<PresetFile>,
}
