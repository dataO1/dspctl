//! One TCP session per unit: request/response loop, write queue with echo
//! confirmation, polling and meters. See docs/protocol.md sections 2-4.
//!
//! Design notes (choices on points the protocol leaves open):
//!
//! - One tokio task owns the socket. Exactly one request is outstanding.
//! - Writes are queued and coalesced per key (last value wins while unsent).
//!   A write is confirmed by the RSP echo in the reply to the frame that
//!   carried it. Retryable writes are re-sent up to [`WRITE_RETRIES`] times
//!   when the echo is missing; "once" writes (commands, names, passwords,
//!   PIN, access rights, IP/subnet; see [`is_once`]) are sent in a frame of
//!   their own and are never re-sent: not by the write retry, and not by the
//!   transport resend either. If the reply to a once-frame is lost the
//!   session waits the full resend window, reconnects and reports the write
//!   as failed (unconfirmed).
//! - `Event::Value` is emitted when a cached value changes, for every key
//!   answered on behalf of [`UnitHandle::read`] / [`UnitHandle::read_all`]
//!   (even if unchanged), and for every confirmed write. Internal refresh
//!   reads emit only on change.
//! - String values are cached with trailing spaces/NULs removed.
//! - Command keys (struct 11) and CHECK_PASSWORD/CHECK_PIN are never cached
//!   or published as values. Any echo confirms a command.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use dspctl_proto::frame::opcode;
use dspctl_proto::key::{Format, MemberId, OUTPUT_BASE, StructId, access, command, user};
use dspctl_proto::model::{self, Kind, Model, status};
use dspctl_proto::value::{self, Value};
use dspctl_proto::{Announcement, Item, Key, Reply, RequestBuilder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

use crate::{ConnectOptions, ConnectionState, Error, Event, Result, State, discovery, model_for};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for [`connect`] to finish the bootstrap read.
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(15);
/// Total send attempts of a retryable SET whose echo is missing.
pub const WRITE_RETRIES: u32 = 3;
/// GET attempts for a key the unit does not answer before giving up.
pub const GET_RETRIES: u32 = 5;
/// Resends of the identical frame after DDN/DDM/DDC NACKs before reconnecting.
const NACK_RESENDS: u32 = 5;
/// Largest request the SBD44 accepts in one piece. Measured on a real unit
/// (fw 3.9.3): a 772-byte request is refused with DDN code 2 (only 741 bytes
/// taken), so stay well below.
pub const MAX_REQUEST_BYTES: usize = 512;
/// The unit answers only ~780 bytes of RSPs per reply; a PEQ GET returns all
/// five band members. More GETs per request are silently dropped.
pub const MAX_GETS_PER_REQUEST: usize = 16;
/// Time the unit needs to release a closed control connection.
const RECONNECT_SETTLE: Duration = Duration::from_secs(1);
/// Attempts for the initial connect (see `connect`).
const CONNECT_ATTEMPTS: u32 = 3;
/// Time the unit needs after a load command before reads see the preset.
const LOAD_SETTLE: Duration = Duration::from_millis(1000);
const NACK_DELAY: Duration = Duration::from_millis(50);
/// Vendor refresh of HW status flags, mutes and current user while idle.
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
/// Minimum spacing of `Event::Meters` (20 Hz).
const METER_EVENT_MIN: Duration = Duration::from_millis(50);
const LOGIN_REREAD_DELAY: Duration = Duration::from_millis(500);
const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(5);
const EVENT_CAPACITY: usize = 4096;
/// Sent before an orderly close (docs/protocol.md 1.3, benign).
pub const RESET_CONNECTION: &[u8; 16] = b"DDRESETCONNECTIO";

const fn key(s: StructId, m: MemberId, ch: u8, n: u8) -> Key {
    Key::new(s, m, ch, n)
}

pub const SW_VERSION: Key = key(StructId::GLOBAL, MemberId::SW_VERSION, 0, 0);
pub const BUILD_NUMBER: Key = key(StructId::GLOBAL, MemberId::BUILD_NUMBER, 0, 0);
pub const MODEL_FIRMWARE: Key = key(StructId::GLOBAL, MemberId::MODEL_FIRMWARE, 0, 0);
pub const CURRENT_USER: Key = key(StructId::GLOBAL, MemberId::CURRENT_USER, 0, 0);
pub const ACCESS_RIGHTS: Key = key(StructId::GLOBAL, MemberId::ACCESS_RIGHTS, 0, 0);
pub const HW_STATUS: Key = key(StructId::GLOBAL, MemberId::HARDWARE_STATUS_FLAGS, 0, 0);
pub const UNIT_NAME: Key = key(StructId::GLOBAL, MemberId::SHORT_NAME, 0, 0);
pub const STARTUP_PRESET: Key = key(StructId::GLOBAL, MemberId::STARTUP_PRESET, 0, 0);
pub const IP: Key = key(StructId::GLOBAL, MemberId::IP, 0, 0);
pub const SUBNET_MASK: Key = key(StructId::GLOBAL, MemberId::SUBNET_MASK, 0, 0);
pub const CHECK_PASSWORD: Key = key(StructId::GLOBAL, MemberId::CHECK_PASSWORD, 0, 0);
pub const PRESET_NUMBER: Key = key(StructId::PRESET_GLOBAL, MemberId::PRESET_NUMBER, 0, 0);
pub const PRESET_NAME: Key = key(StructId::PRESET_GLOBAL, MemberId::SHORT_NAME, 0, 0);

/// Keys read on every (re)connect (docs/protocol.md 7, recommendation).
pub const BOOTSTRAP_KEYS: [Key; 9] = [
    SW_VERSION,
    BUILD_NUMBER,
    MODEL_FIRMWARE,
    CURRENT_USER,
    ACCESS_RIGHTS,
    HW_STATUS,
    UNIT_NAME,
    PRESET_NUMBER,
    PRESET_NAME,
];

/// Command key `(11,26,0,code)`.
pub const fn command_key(code: u8) -> Key {
    key(StructId::COMMAND, MemberId::COMMAND, 0, code)
}

/// Writes that go on the wire exactly once (docs/protocol.md 1.3 flash-wear
/// note and 10.2): commands, names, passwords, PIN, access rights, network.
pub fn is_once(k: &Key) -> bool {
    k.struct_id == StructId::COMMAND
        || matches!(
            k.member_id,
            MemberId::SHORT_NAME
                | MemberId::LONG_NAME
                | MemberId::CONNECTOR_NAME
                | MemberId::MODEL_NAME
                | MemberId::SET_PASSWORD
                | MemberId::CHECK_PASSWORD
                | MemberId::ACCESS_RIGHTS
                | MemberId::USER_ACCESS_RIGHTS
                | MemberId::PIN
                | MemberId::CHECK_PIN
                | MemberId::IP
                | MemberId::SUBNET_MASK
        )
}

/// Link flag `(10,25,first_of_pair,2)` of the channel pair `ch` belongs to.
pub const fn link_key(ch: u8) -> Key {
    key(StructId::LINK, MemberId::LINK, ch & !1, 2)
}

/// Whether the unit copies a write of `k` onto the partner channel while the
/// pair is linked. Struct exclusions follow the vendor (device-model U15):
/// link, names, globals, presets, mixer, commands, UI, HPF/LPF gain and Q,
/// and mute.
pub fn link_mirrored(model: &Model, k: &Key) -> bool {
    let excluded = matches!(
        k.struct_id,
        StructId::LINK
            | StructId::CHANNEL
            | StructId::GLOBAL
            | StructId::PRESET_GLOBAL
            | StructId::MIXER
            | StructId::COMMAND
            | StructId::UI_CONTROL
            | StructId::MUTE
            | StructId::FIR
            | StructId::FIR_BLOCK
    ) || (matches!(k.struct_id, StructId::HPF | StructId::LPF)
        && matches!(k.member_id, MemberId::GAIN | MemberId::Q));
    let valid = k.channel < model.inputs
        || (k.channel >= OUTPUT_BASE && k.channel < OUTPUT_BASE + model.outputs);
    !excluded && valid
}

/// Keys never cached or published (pulses and typed secrets).
fn is_private(k: &Key) -> bool {
    k.struct_id == StructId::COMMAND
        || (k.struct_id == StructId::GLOBAL
            && matches!(k.member_id, MemberId::CHECK_PASSWORD | MemberId::CHECK_PIN))
}

/// GET substitutions of the vendor (docs/protocol.md 3.3).
fn wire_get_key(k: Key) -> Key {
    // A GET of any PEQ member returns the whole band (type, freq, Q, gain,
    // on), measured on a real unit; one GET per band is enough.
    if k.struct_id == StructId::PEQ {
        return key(StructId::PEQ, MemberId::FREQ, k.channel, k.index);
    }
    if k.struct_id != StructId::GLOBAL {
        return k;
    }
    match k.member_id {
        MemberId::PIN | MemberId::MODEL_NUMBER | MemberId::MODEL_FIRMWARE => ACCESS_RIGHTS,
        MemberId::BUILD_NUMBER | MemberId::MODEL_NAME => SW_VERSION,
        MemberId::AMP_READINGS | MemberId::AMP_READINGS_2 => CURRENT_USER,
        _ => k,
    }
}

/// Encode a string per docs/protocol.md 5.1: keep ASCII letters, digits and
/// `#$%&*"+!?/-_.,^@<>=;:{}[]|()` and space, truncate, pad with spaces.
/// Returns the wire bytes and the value as the unit should echo it.
pub fn encode_text(s: &str, len: usize) -> (Vec<u8>, Value) {
    const EXTRA: &str = "#$%&*\"+!?/-_.,^@<>=;:{}[]|() ";
    let mut b: Vec<u8> = s
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || EXTRA.contains(*c))
        .map(|c| c as u8)
        .take(len)
        .collect();
    let norm = String::from_utf8_lossy(&b).trim_end().to_string();
    b.resize(len, b' ');
    (b, Value::Str(norm))
}

fn normalize(v: Value) -> Value {
    match v {
        Value::Str(s) => Value::Str(s.trim_end_matches([' ', '\0']).to_string()),
        v => v,
    }
}

fn values_match(k: &Key, sent: &Value, echo: &Value) -> bool {
    if *k == HW_STATUS
        && let (Some(a), Some(b)) = (sent.as_int(), echo.as_int())
    {
        return (a as u32 ^ b as u32) & !status::READ_ONLY_MASK == 0;
    }
    sent == echo
}

fn fits(fmt: Format, raw: i64) -> bool {
    match fmt {
        Format::I8 => i8::try_from(raw).is_ok(),
        Format::U8 => u8::try_from(raw).is_ok(),
        Format::I16 => i16::try_from(raw).is_ok(),
        Format::U16 => u16::try_from(raw).is_ok(),
        Format::I32 => i32::try_from(raw).is_ok(),
        Format::U32 => u32::try_from(raw).is_ok(),
        Format::Str(_) => false,
    }
}

fn next_id(id: u8) -> u8 {
    if id >= 254 { 1 } else { id + 1 }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn refused(msg: impl Into<String>) -> Error {
    Error::Refused(msg.into())
}

// ---------------------------------------------------------------------------
// Shared state and handle

struct Shared {
    addr: SocketAddr,
    announcement: Announcement,
    model: &'static Model,
    opts: ConnectOptions,
    read_only: AtomicBool,
    state: Mutex<State>,
    conn: Mutex<ConnectionState>,
    events: broadcast::Sender<Event>,
    next_write_id: AtomicU64,
}

impl Shared {
    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn set_conn(&self, c: ConnectionState) {
        let changed = {
            let mut g = lock(&self.conn);
            std::mem::replace(&mut *g, c) != c
        };
        if changed {
            self.emit(Event::Connection(c));
        }
    }

    /// Worst-case time a confirmed write can take on a healthy link.
    fn confirm_timeout(&self) -> Duration {
        let window = self.opts.resend_after * (self.opts.max_resends + 1);
        (window * (WRITE_RETRIES + 1) + Duration::from_secs(2)).max(Duration::from_secs(5))
    }
}

#[derive(Debug)]
enum Outcome {
    Echoed(Value),
    /// The reply carried no echo for the key.
    NoEcho,
    /// The frame's reply was lost (connection dropped).
    Lost,
    Closed,
}

struct WriteReq {
    id: u64,
    key: Key,
    value: Value,
    bytes: Vec<u8>,
    waiter: Option<oneshot::Sender<Outcome>>,
}

enum Cmd {
    Read(Vec<Key>, Option<oneshot::Sender<()>>),
    ReadAll(bool),
    Write(WriteReq),
    Cancel(u64),
    WantMeters(bool),
    /// Drop DSP values from the cache (after a preset recall).
    ClearDsp,
    Close(oneshot::Sender<()>),
}

/// Handle to a running session. Cheap to clone; the session stops when the
/// last handle is dropped or [`UnitHandle::close`] is called.
#[derive(Clone)]
pub struct UnitHandle {
    sh: Arc<Shared>,
    tx: mpsc::UnboundedSender<Cmd>,
}

impl std::fmt::Debug for UnitHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnitHandle")
            .field("addr", &self.sh.addr)
            .field("mac", &self.sh.announcement.mac)
            .finish()
    }
}

impl UnitHandle {
    pub fn addr(&self) -> SocketAddr {
        self.sh.addr
    }
    pub fn announcement(&self) -> &Announcement {
        &self.sh.announcement
    }
    pub fn model(&self) -> &'static Model {
        self.sh.model
    }
    pub fn connection_state(&self) -> ConnectionState {
        *lock(&self.sh.conn)
    }
    /// `true` when writes are refused: requested in [`ConnectOptions`], or
    /// forced because the unit did not report MODEL_FIRMWARE at bootstrap.
    pub fn is_read_only(&self) -> bool {
        self.sh.read_only.load(Ordering::Relaxed)
    }
    /// Snapshot of the cache.
    pub fn state(&self) -> State {
        lock(&self.sh.state).clone()
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.sh.events.subscribe()
    }
    /// Queue reads of the given keys.
    pub fn read(&self, keys: &[Key]) {
        let _ = self.tx.send(Cmd::Read(keys.to_vec(), None));
    }
    /// Read keys and wait until each is answered (or given up).
    pub async fn read_wait(&self, keys: &[Key]) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Read(keys.to_vec(), Some(tx)))?;
        match timeout(self.sh.confirm_timeout(), rx).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => Err(Error::Closed),
            Err(_) => Err(Error::Timeout),
        }
    }
    /// Queue a read of every parameter of the model (plus preset names when
    /// `with_presets`). Emits [`Event::SyncComplete`] when done.
    pub fn read_all(&self, with_presets: bool) {
        let _ = self.tx.send(Cmd::ReadAll(with_presets));
    }
    /// Validate (model ranges, forbidden keys, layer) and queue a write.
    /// Coalesces with a pending write of the same key.
    pub fn set(&self, key: Key, value: Value) -> Result<()> {
        let (v, b) = self.prepare(key, &value, false)?;
        self.queue(key, v, b, None).map(|_| ())
    }
    /// Write `value` to `key` and, when the pair containing `key`'s channel is
    /// linked ((10,25,first_of_pair,2) = 1), to the partner channel too.
    /// Struct exclusions follow the vendor (device-model U15): link, names,
    /// globals, presets, mixer, commands, UI, HPF/LPF gain and Q, and mute.
    pub fn set_linked(&self, key: Key, value: Value) -> Result<()> {
        let partner = self.linked_partner(&key);
        let (v, b) = self.prepare(key, &value, false)?;
        let second = match partner {
            Some(pk) => Some((pk, self.prepare(pk, &value, false)?)),
            None => None,
        };
        self.queue(key, v, b, None)?;
        if let Some((pk, (v, b))) = second {
            self.queue(pk, v, b, None)?;
        }
        Ok(())
    }
    /// Enable fast polling for meters.
    pub fn want_meters(&self, on: bool) {
        let _ = self.tx.send(Cmd::WantMeters(on));
    }
    /// Recall preset `n` (1..=presets): SET (9,18)=n, then command 1, then
    /// re-read everything.
    pub async fn recall_preset(&self, n: u8) -> Result<()> {
        self.check_preset_slot(n)?;
        if let Some(name) =
            self.state()
                .text(&key(StructId::PRESET_GLOBAL, MemberId::SHORT_NAME, n, 0))
        {
            let empty =
                name.eq_ignore_ascii_case("empty") || name.eq_ignore_ascii_case("empty preset");
            let rights = self.state().int(&ACCESS_RIGHTS).unwrap_or(0) as u32;
            if empty && rights & access::LOAD_EMPTY_PRESET == 0 {
                return Err(refused(format!("preset {n} is empty")));
            }
        }
        self.select_preset(n).await?;
        self.command(command::LOAD_PRESET).await?;
        // The unit echoes the load command before the preset is loaded: a
        // read right away returns the previous preset's values (seen on a
        // real SBD44: PEQs stayed on the old preset after a switch).
        sleep(LOAD_SETTLE).await;
        self.send(Cmd::ClearDsp)?;
        self.read_all(false);
        Ok(())
    }
    /// Store current settings into slot `n`, optionally renaming it first.
    pub async fn store_preset(&self, n: u8, name: Option<&str>) -> Result<()> {
        self.check_preset_slot(n)?;
        let st = self.state();
        let ro = st
            .int(&STARTUP_PRESET)
            .map(|v| (v >> 8) & 0xFF)
            .unwrap_or(0);
        let level = st.int(&CURRENT_USER).unwrap_or(i64::from(user::LOCKED));
        if level > i64::from(user::DEVELOPER) && i64::from(n) <= ro {
            return Err(refused(format!("preset {n} is read-only (slots 1..={ro})")));
        }
        if let Some(name) = name {
            self.set_confirmed(PRESET_NAME, Value::Str(name.to_string()))
                .await?;
        }
        self.select_preset(n).await?;
        self.command(command::SAVE_PRESET).await?;
        self.read(&[key(StructId::PRESET_GLOBAL, MemberId::SHORT_NAME, n, 0)]);
        Ok(())
    }
    /// Send one allowed command pulse (standby, wake, locate, ...). Sent
    /// exactly once; any echo confirms it.
    pub async fn command(&self, code: u8) -> Result<()> {
        self.set_confirmed(command_key(code), Value::Int(1))
            .await
            .map(|_| ())
    }
    /// Log in by writing CHECK_PASSWORD, then re-read user level and rights.
    pub async fn login(&self, password: &str) -> Result<()> {
        match self
            .write_wait(CHECK_PASSWORD, Value::Str(password.to_string()), true)
            .await?
        {
            Outcome::Echoed(_) | Outcome::NoEcho => {}
            Outcome::Lost => return Err(Error::Timeout),
            Outcome::Closed => return Err(Error::Closed),
        }
        sleep(LOGIN_REREAD_DELAY).await;
        self.read_wait(&[CURRENT_USER, ACCESS_RIGHTS]).await
    }
    /// Write a value and wait until the unit echoes it. Returns the echoed
    /// value, which differs from `value` when the unit clamped it.
    pub async fn set_confirmed(&self, key: Key, value: Value) -> Result<Value> {
        self.confirmed(key, value, false).await
    }
    /// Set IP and subnet mask, then apply them (command 14). `0.0.0.0` /
    /// `0.0.0.0` selects DHCP. The unit moves to the new address afterwards;
    /// this session will then lose its connection.
    pub async fn set_network(&self, ip: Ipv4Addr, mask: Ipv4Addr) -> Result<()> {
        let dhcp = ip.is_unspecified() && mask.is_unspecified();
        if !dhcp {
            if ip.is_unspecified() || mask.is_unspecified() {
                return Err(refused(
                    "IP and mask must both be 0.0.0.0 (DHCP) or both set",
                ));
            }
            if ip.octets()[3] > 223 {
                return Err(refused("last octet of the IP must be <= 223"));
            }
            let m = u32::from(mask);
            if m.leading_ones() + m.trailing_zeros() != 32 {
                return Err(refused("subnet mask is not contiguous"));
            }
        }
        for (k, v) in [(IP, u32::from(ip)), (SUBNET_MASK, u32::from(mask))] {
            let echo = self.confirmed(k, Value::Int(i64::from(v)), true).await?;
            if echo != Value::Int(i64::from(v)) {
                return Err(refused(format!("unit answered {k} = {echo}")));
            }
        }
        self.command(command::ACTIVATE_NEW_NETWORK_SETTINGS).await
    }
    /// Read-modify-write of the HW status flags (13,35). Read-only bits
    /// (`status::READ_ONLY_MASK`) and PREPARE_FOR_FIRMWARE_UPDATE are refused.
    pub async fn set_status_bits(&self, set: u32, clear: u32) -> Result<()> {
        if (set | clear) & status::READ_ONLY_MASK != 0 {
            return Err(refused("read-only status bits"));
        }
        if (set | clear) & status::PREPARE_FOR_FIRMWARE_UPDATE != 0 {
            return Err(refused("firmware-update flag"));
        }
        self.read_wait(&[HW_STATUS]).await?;
        let cur = self.state().int(&HW_STATUS).ok_or(Error::Timeout)? as u32;
        if cur & status::PREPARE_FOR_FIRMWARE_UPDATE != 0 {
            return Err(refused(
                "unit reports the firmware-update flag; not touching status",
            ));
        }
        let new = (cur & status::READ_ONLY_MASK) | ((cur | set) & !clear & !status::READ_ONLY_MASK);
        self.confirmed(HW_STATUS, Value::Int(i64::from(new)), true)
            .await
            .map(|_| ())
    }
    pub async fn close(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Cmd::Close(tx)).is_ok() {
            let _ = timeout(Duration::from_secs(3), rx).await;
        }
    }

    // ---- internals ----

    fn send(&self, c: Cmd) -> Result<()> {
        self.tx.send(c).map_err(|_| Error::Closed)
    }

    fn check_preset_slot(&self, n: u8) -> Result<()> {
        if n == 0 || n > self.sh.model.presets {
            return Err(refused(format!(
                "preset {n} out of range 1..={}",
                self.sh.model.presets
            )));
        }
        Ok(())
    }

    async fn select_preset(&self, n: u8) -> Result<()> {
        let echo = self
            .set_confirmed(PRESET_NUMBER, Value::Int(i64::from(n)))
            .await?;
        if echo != Value::Int(i64::from(n)) {
            return Err(refused(format!(
                "unit selected preset {echo} instead of {n}"
            )));
        }
        Ok(())
    }

    fn linked_partner(&self, k: &Key) -> Option<Key> {
        if !link_mirrored(self.sh.model, k) {
            return None;
        }
        (self.state().int(&link_key(k.channel)) == Some(1)).then_some(Key {
            channel: k.channel ^ 1,
            ..*k
        })
    }

    /// Validate a write and encode it. `internal` unlocks keys that are only
    /// written through dedicated flows (network, status flags, login).
    fn prepare(&self, k: Key, v: &Value, internal: bool) -> Result<(Value, Vec<u8>)> {
        let sh = &self.sh;
        if sh.read_only.load(Ordering::Relaxed) {
            return Err(refused("session is read-only"));
        }
        if k.struct_id.0 >= StructId::ADC_READING.0 {
            return Err(refused("client-side pseudo key"));
        }
        if k.struct_id == StructId::GLOBAL && !internal {
            match k.member_id {
                MemberId::IP | MemberId::SUBNET_MASK => return Err(refused("use set_network")),
                MemberId::HARDWARE_STATUS_FLAGS => return Err(refused("use set_status_bits")),
                MemberId::CHECK_PASSWORD => return Err(refused("use login")),
                _ => {}
            }
        }
        if k == CHECK_PASSWORD {
            return match v {
                Value::Str(s) => {
                    let (b, v) = encode_text(s, 8);
                    Ok((v, b))
                }
                Value::Int(_) => Err(refused("password must be text")),
            };
        }
        let param = sh.model.param(&k);
        let fmt = k.member_id.format();
        match (fmt, v) {
            (Format::Str(n), Value::Str(s)) => {
                model::check_write(sh.model, &k, 0).map_err(Error::Refused)?;
                let (b, v) = encode_text(s, n);
                Ok((v, b))
            }
            (Format::Str(_), Value::Int(_)) => Err(refused(format!("{k} expects text"))),
            (_, Value::Str(_)) => Err(refused(format!("{k} expects a number"))),
            (_, Value::Int(raw)) => {
                if let Some(Kind::Enum(opts)) = param.map(|p| p.def.kind)
                    && !opts.iter().any(|(o, _)| o == raw)
                {
                    return Err(refused(format!("{raw} is not a valid option for {k}")));
                }
                let raw = model::check_write(sh.model, &k, *raw).map_err(Error::Refused)?;
                if !fits(fmt, raw) {
                    return Err(refused(format!("{raw} does not fit {k}")));
                }
                if k == STARTUP_PRESET {
                    // Bits 8-15 are the read-only preset count: never change them.
                    let cur = lock(&sh.state).int(&k);
                    match cur {
                        Some(c) if (c ^ raw) & !0xFF == 0 => {}
                        _ => {
                            return Err(refused(
                                "startup preset: only the low byte may change (read it first)",
                            ));
                        }
                    }
                }
                Ok((Value::Int(raw), value::encode(fmt, &Value::Int(raw))))
            }
        }
    }

    fn queue(
        &self,
        k: Key,
        value: Value,
        bytes: Vec<u8>,
        waiter: Option<oneshot::Sender<Outcome>>,
    ) -> Result<u64> {
        if is_once(&k) && self.connection_state() != ConnectionState::Connected {
            return Err(refused("not connected"));
        }
        let id = self.sh.next_write_id.fetch_add(1, Ordering::Relaxed);
        self.send(Cmd::Write(WriteReq {
            id,
            key: k,
            value,
            bytes,
            waiter,
        }))?;
        Ok(id)
    }

    async fn write_wait(&self, k: Key, v: Value, internal: bool) -> Result<Outcome> {
        let (v, b) = self.prepare(k, &v, internal)?;
        let (tx, rx) = oneshot::channel();
        let id = self.queue(k, v, b, Some(tx))?;
        match timeout(self.sh.confirm_timeout(), rx).await {
            Ok(Ok(o)) => Ok(o),
            Ok(Err(_)) => Err(Error::Closed),
            Err(_) => {
                let _ = self.send(Cmd::Cancel(id));
                Err(Error::Timeout)
            }
        }
    }

    async fn confirmed(&self, k: Key, v: Value, internal: bool) -> Result<Value> {
        match self.write_wait(k, v, internal).await? {
            Outcome::Echoed(v) => Ok(v),
            Outcome::NoEcho | Outcome::Lost => Err(Error::Timeout),
            Outcome::Closed => Err(Error::Closed),
        }
    }
}

pub(crate) async fn connect(
    addr: SocketAddr,
    announcement: Option<Announcement>,
    opts: ConnectOptions,
) -> Result<UnitHandle> {
    // The unit serves one controller and needs a moment to release a
    // connection that was just closed (measured on a real SBD44), so a
    // connect right after another session ends can fail once. Retry.
    let mut last = Error::Closed;
    for attempt in 0..CONNECT_ATTEMPTS {
        if attempt > 0 {
            tracing::debug!("{addr}: connect attempt {} after: {last}", attempt + 1);
            sleep(RECONNECT_SETTLE).await;
        }
        match connect_once(addr, announcement.clone(), opts.clone()).await {
            Ok(h) => return Ok(h),
            Err(e @ Error::Unsupported(_)) => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

async fn connect_once(
    addr: SocketAddr,
    announcement: Option<Announcement>,
    opts: ConnectOptions,
) -> Result<UnitHandle> {
    let ann = match announcement {
        Some(a) => a,
        None => {
            let a = discovery::probe(addr, PROBE_TIMEOUT).await?;
            // The unit needs ~1 s to release the probe connection.
            sleep(RECONNECT_SETTLE).await;
            a
        }
    };
    let model = model_for(&ann).ok_or_else(|| Error::Unsupported(ann.skin_id()))?;
    let (events, _) = broadcast::channel(EVENT_CAPACITY);
    let sh = Arc::new(Shared {
        addr,
        announcement: ann,
        model,
        read_only: AtomicBool::new(opts.read_only),
        opts,
        state: Mutex::new(State::default()),
        conn: Mutex::new(ConnectionState::Connecting),
        events,
        next_write_id: AtomicU64::new(1),
    });
    let (tx, rx) = mpsc::unbounded_channel();
    let (ctx, crx) = oneshot::channel();
    let session = Session::new(sh.clone(), rx, ctx);
    tokio::spawn(session.run());
    let handle = UnitHandle { sh, tx };
    match timeout(BOOTSTRAP_TIMEOUT, crx).await {
        Ok(Ok(Ok(()))) => Ok(handle),
        Ok(Ok(Err(e))) => Err(e),
        Ok(Err(_)) => Err(Error::Closed),
        Err(_) => {
            handle.close().await;
            Err(Error::Timeout)
        }
    }
}

// ---------------------------------------------------------------------------
// Session task

struct PendingWrite {
    key: Key,
    value: Value,
    bytes: Vec<u8>,
    once: bool,
    attempts: u32,
    in_flight: bool,
    ids: Vec<u64>,
    waiters: Vec<oneshot::Sender<Outcome>>,
}

impl PendingWrite {
    fn resolve(self, o: impl Fn() -> Outcome) {
        for w in self.waiters {
            let _ = w.send(o());
        }
    }
}

struct PendingGet {
    retries: u32,
    notify: bool,
    in_flight: bool,
}

enum BatchKind {
    Bootstrap,
    Sync,
    Waiter(oneshot::Sender<()>),
}

struct Batch {
    remaining: HashSet<Key>,
    kind: BatchKind,
}

enum Exit {
    Close(Option<oneshot::Sender<()>>),
    Lost,
    Fatal(Error),
}

enum Parsed {
    Reply(Reply),
    /// DDN/DDM/DDC; DDN carries an error code at byte 5.
    Nack(Option<u8>),
    Bad,
}

/// Pull one frame out of the receive buffer: skips garbage up to the next
/// `DDW`/`DDN`/`DDM`/`DDC`, reassembles `DDW` frames by their length field.
/// A NACK clears the buffer (no data reply follows it for this request).
fn parse(buf: &mut Vec<u8>) -> Option<Parsed> {
    let pos = buf
        .windows(3)
        .position(|w| w[0] == b'D' && w[1] == b'D' && matches!(w[2], b'W' | b'N' | b'M' | b'C'));
    let Some(pos) = pos else {
        let keep = buf.len().min(2);
        let drop = buf.len() - keep;
        if drop > 0 {
            tracing::trace!("dropping {drop} garbage bytes");
            buf.drain(..drop);
        }
        return None;
    };
    if pos > 0 {
        tracing::trace!("dropping {pos} garbage bytes");
        buf.drain(..pos);
    }
    if buf[2] != b'W' {
        let code = (buf[2] == b'N' && buf.len() >= 10).then(|| buf[5]);
        tracing::debug!(
            "NACK frame {:?} code {code:?}",
            String::from_utf8_lossy(&buf[..3])
        );
        buf.clear();
        return Some(Parsed::Nack(code));
    }
    let n = Reply::frame_len(buf)?;
    if buf.len() < n {
        return None;
    }
    let frame: Vec<u8> = buf.drain(..n).collect();
    Some(match Reply::decode(&frame) {
        Ok(r) => Parsed::Reply(r),
        Err(e) => {
            tracing::debug!("bad reply: {e}");
            Parsed::Bad
        }
    })
}

struct Session {
    sh: Arc<Shared>,
    rx: mpsc::UnboundedReceiver<Cmd>,
    writes: Vec<PendingWrite>,
    gets: HashMap<Key, PendingGet>,
    get_order: VecDeque<Key>,
    batches: Vec<Batch>,
    want_meters: bool,
    bootstrapping: bool,
    last_refresh: Instant,
    last_meter_event: Option<Instant>,
    temps: BTreeMap<u8, i32>,
    connect_tx: Option<oneshot::Sender<Result<()>>>,
    fatal: Option<Error>,
    my_id: u8,
    hw_id: u8,
    rxbuf: Vec<u8>,
    /// Current request size limit (shrinks after a size NACK).
    max_request: usize,
    /// Set when the last exchange ended in a size NACK.
    size_nack: bool,
    /// Writes whose echo never came: the value sent, checked by a read-back
    /// before anything is reported (the unit applies writes it does not
    /// always echo when replies are busy).
    verify: HashMap<Key, Value>,
}

impl Session {
    fn new(
        sh: Arc<Shared>,
        rx: mpsc::UnboundedReceiver<Cmd>,
        connect_tx: oneshot::Sender<Result<()>>,
    ) -> Self {
        Self {
            sh,
            rx,
            writes: Vec::new(),
            gets: HashMap::new(),
            get_order: VecDeque::new(),
            batches: Vec::new(),
            want_meters: false,
            bootstrapping: false,
            last_refresh: Instant::now(),
            last_meter_event: None,
            temps: BTreeMap::new(),
            connect_tx: Some(connect_tx),
            fatal: None,
            verify: HashMap::new(),
            my_id: 1,
            hw_id: 0,
            rxbuf: Vec::new(),
            max_request: MAX_REQUEST_BYTES,
            size_nack: false,
        }
    }

    async fn run(mut self) {
        let addr = self.sh.addr;
        let mut backoff = BACKOFF_MIN;
        let mut first = true;
        loop {
            self.sh.set_conn(if first {
                ConnectionState::Connecting
            } else {
                ConnectionState::Reconnecting
            });
            let res = self.open(first).await;
            match res {
                Ok(mut s) => {
                    first = false;
                    backoff = BACKOFF_MIN;
                    match self.serve(&mut s).await {
                        Exit::Close(ack) => {
                            Self::say_goodbye(&mut s).await;
                            self.shutdown(ack);
                            return;
                        }
                        Exit::Fatal(e) => {
                            tracing::error!("{addr}: {e}");
                            Self::say_goodbye(&mut s).await;
                            if let Some(tx) = self.connect_tx.take() {
                                let _ = tx.send(Err(e));
                            }
                            self.shutdown(None);
                            return;
                        }
                        Exit::Lost => {
                            tracing::warn!("{addr}: connection lost, reconnecting");
                            let _ = s.shutdown().await;
                            self.requeue_in_flight();
                            sleep(RECONNECT_SETTLE).await;
                        }
                    }
                }
                Err(e @ Error::Unsupported(_)) => {
                    tracing::error!("{addr}: {e}");
                    self.shutdown(None);
                    return;
                }
                Err(e) => {
                    if first {
                        if let Some(tx) = self.connect_tx.take() {
                            let _ = tx.send(Err(e));
                        }
                        self.shutdown(None);
                        return;
                    }
                    tracing::debug!("{addr}: reconnect failed: {e}");
                }
            }
            // Back off, still serving commands (close, queued writes).
            let until = Instant::now() + backoff;
            backoff = (backoff * 2).min(BACKOFF_MAX);
            loop {
                tokio::select! {
                    c = self.rx.recv() => match c {
                        None => { self.shutdown(None); return; }
                        Some(Cmd::Close(ack)) => { self.shutdown(Some(ack)); return; }
                        Some(c) => self.handle(c),
                    },
                    _ = sleep_until(until) => break,
                }
            }
        }
    }

    /// Open the control connection. On reconnects the unit is probed first
    /// and must still carry the same MAC.
    async fn open(&mut self, first: bool) -> Result<TcpStream> {
        let addr = self.sh.addr;
        if !first {
            let a = discovery::probe(addr, PROBE_TIMEOUT).await?;
            if a.mac != self.sh.announcement.mac {
                return Err(Error::Unsupported(format!(
                    "a different unit ({}) now answers at {addr}",
                    a.mac
                )));
            }
            sleep(RECONNECT_SETTLE).await;
        }
        let s = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| Error::Timeout)??;
        s.set_nodelay(true).ok();
        Ok(s)
    }

    async fn say_goodbye(s: &mut TcpStream) {
        let _ = timeout(Duration::from_millis(200), s.write_all(RESET_CONNECTION)).await;
        let _ = s.shutdown().await;
    }

    fn shutdown(&mut self, ack: Option<oneshot::Sender<()>>) {
        for w in std::mem::take(&mut self.writes) {
            w.resolve(|| Outcome::Closed);
        }
        self.batches.clear();
        self.sh.set_conn(ConnectionState::Closed);
        if let Some(a) = ack {
            let _ = a.send(());
        }
    }

    async fn serve(&mut self, s: &mut TcpStream) -> Exit {
        self.my_id = 1;
        self.hw_id = self.sh.announcement.hw_packet_id;
        self.rxbuf.clear();
        self.sh.set_conn(ConnectionState::Syncing);
        self.bootstrapping = true;
        self.queue_gets(&BOOTSTRAP_KEYS, false, Some(BatchKind::Bootstrap));
        let mut last_exchange = Instant::now();
        loop {
            loop {
                match self.rx.try_recv() {
                    Ok(Cmd::Close(ack)) => return Exit::Close(Some(ack)),
                    Ok(c) => self.handle(c),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Exit::Close(None),
                }
            }
            if let Some(e) = self.fatal.take() {
                return Exit::Fatal(e);
            }
            if !self.bootstrapping && self.last_refresh.elapsed() >= REFRESH_INTERVAL {
                self.queue_refresh();
            }
            let (frame, once) = match self.build() {
                Some(f) => f,
                None => {
                    let o = &self.sh.opts;
                    let iv = if self.want_meters {
                        o.meter_interval
                    } else {
                        o.idle_interval
                    };
                    tokio::select! {
                        c = self.rx.recv() => {
                            match c {
                                None => return Exit::Close(None),
                                Some(Cmd::Close(ack)) => return Exit::Close(Some(ack)),
                                Some(c) => self.handle(c),
                            }
                            continue;
                        }
                        _ = sleep_until(last_exchange + iv) => {}
                    }
                    (RequestBuilder::new().build(self.hw_id, self.my_id), false)
                }
            };
            match self.exchange(s, &frame, once).await {
                Some(reply) => {
                    self.hw_id = reply.hw_id;
                    self.my_id = next_id(self.my_id);
                    last_exchange = Instant::now();
                    self.process_reply(reply);
                }
                None if std::mem::take(&mut self.size_nack) => {
                    self.requeue_in_flight();
                }
                None => return Exit::Lost,
            }
        }
    }

    /// Send one frame and wait for its reply. Resends the identical bytes
    /// after `resend_after` (not for once-frames), and after NACKs. `None`
    /// means the connection is considered lost.
    async fn exchange(&mut self, s: &mut TcpStream, bytes: &[u8], once: bool) -> Option<Reply> {
        let (resend_after, max_resends) = (self.sh.opts.resend_after, self.sh.opts.max_resends);
        let start = Instant::now();
        s.write_all(bytes).await.ok()?;
        let hard = start + resend_after * (max_resends + 1);
        let mut deadline = start + resend_after;
        let (mut resends, mut nacks) = (0u32, 0u32);
        let mut chunk = vec![0u8; 8192];
        loop {
            while let Some(p) = parse(&mut self.rxbuf) {
                match p {
                    Parsed::Reply(r) if r.pc_id == self.my_id => return Some(r),
                    Parsed::Reply(r) => {
                        tracing::debug!("stale reply {} (expecting {})", r.pc_id, self.my_id)
                    }
                    Parsed::Nack(Some(2 | 5)) => {
                        // The unit could not take the request in one piece:
                        // resending the same bytes cannot help. Shrink.
                        self.max_request = (bytes.len() / 2).max(64);
                        tracing::warn!(
                            "unit refused a {}-byte request; limiting to {}",
                            bytes.len(),
                            self.max_request
                        );
                        self.size_nack = true;
                        return None;
                    }
                    Parsed::Nack(_) => {
                        nacks += 1;
                        if nacks > NACK_RESENDS {
                            return None;
                        }
                        sleep(NACK_DELAY).await;
                        s.write_all(bytes).await.ok()?;
                        deadline = Instant::now() + resend_after;
                    }
                    Parsed::Bad => {}
                }
            }
            match timeout_at(deadline, s.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return None,
                Ok(Ok(n)) => self.rxbuf.extend_from_slice(&chunk[..n]),
                Err(_) if once => {
                    if Instant::now() >= hard {
                        return None;
                    }
                    deadline = hard;
                }
                Err(_) if resends < max_resends => {
                    resends += 1;
                    tracing::debug!("no reply to {}, resend {resends}", self.my_id);
                    s.write_all(bytes).await.ok()?;
                    deadline = Instant::now() + resend_after;
                }
                Err(_) => return None,
            }
        }
    }

    fn handle(&mut self, c: Cmd) {
        match c {
            Cmd::Read(keys, waiter) => self.queue_gets(&keys, true, waiter.map(BatchKind::Waiter)),
            Cmd::ReadAll(with_presets) => {
                let m = self.sh.model;
                let mut keys: Vec<Key> = m.all_params().iter().map(|p| p.key).collect();
                if with_presets {
                    keys.extend(m.preset_name_keys());
                }
                self.queue_gets(&keys, true, Some(BatchKind::Sync));
            }
            Cmd::Write(req) => self.add_write(req),
            Cmd::Cancel(id) => {
                if let Some(i) = self
                    .writes
                    .iter()
                    .position(|w| !w.in_flight && w.ids.contains(&id))
                {
                    let w = &mut self.writes[i];
                    w.ids.retain(|x| *x != id);
                    if w.ids.is_empty() {
                        self.writes.remove(i).resolve(|| Outcome::Closed);
                    }
                }
            }
            Cmd::WantMeters(on) => self.want_meters = on,
            Cmd::ClearDsp => {
                lock(&self.sh.state).values.retain(|k, _| {
                    k.struct_id == StructId::GLOBAL
                        || (k.struct_id == StructId::PRESET_GLOBAL
                            && k.member_id == MemberId::SHORT_NAME
                            && k.channel > 0)
                });
            }
            Cmd::Close(_) => unreachable!("handled by the caller"),
        }
    }

    fn add_write(&mut self, r: WriteReq) {
        // A new value replaces any read-back check of an older one.
        self.verify.remove(&r.key);
        if let Some(w) = self
            .writes
            .iter_mut()
            .find(|w| !w.in_flight && w.key == r.key)
        {
            w.value = r.value;
            w.bytes = r.bytes;
            w.attempts = 0;
            w.ids.push(r.id);
            w.waiters.extend(r.waiter);
            return;
        }
        self.writes.push(PendingWrite {
            key: r.key,
            once: is_once(&r.key),
            value: r.value,
            bytes: r.bytes,
            attempts: 0,
            in_flight: false,
            ids: vec![r.id],
            waiters: r.waiter.into_iter().collect(),
        });
    }

    fn queue_gets(&mut self, keys: &[Key], notify: bool, kind: Option<BatchKind>) {
        let mut set = HashSet::new();
        for &k in keys {
            if k.struct_id.0 >= StructId::ADC_READING.0 || k.struct_id == StructId::COMMAND {
                continue;
            }
            let g = self.gets.entry(k).or_insert_with(|| {
                self.get_order.push_back(k);
                PendingGet {
                    retries: 0,
                    notify: false,
                    in_flight: false,
                }
            });
            g.notify |= notify;
            set.insert(k);
        }
        if let Some(kind) = kind {
            self.batches.push(Batch {
                remaining: set,
                kind,
            });
            self.check_batches();
        }
    }

    fn queue_refresh(&mut self) {
        self.last_refresh = Instant::now();
        let mut keys = vec![HW_STATUS, CURRENT_USER];
        keys.extend(
            self.sh
                .model
                .channels()
                .map(|ch| key(StructId::MUTE, MemberId::MUTE, ch, 0)),
        );
        self.queue_gets(&keys, false, None);
    }

    /// Assemble the next request: due SETs first (in queue order), then GETs,
    /// up to MAX_REQUEST_LEN. A once-write travels alone. Writes are held
    /// back while the bootstrap read runs.
    fn build(&mut self) -> Option<(Vec<u8>, bool)> {
        let mut b = RequestBuilder::new();
        let mut once = false;
        if !self.bootstrapping {
            for w in self.writes.iter_mut() {
                if w.once {
                    if b.is_empty() {
                        b.push(Item::Set(w.key, w.bytes.clone()));
                        w.in_flight = true;
                        once = true;
                    }
                    break;
                }
                let item = Item::Set(w.key, w.bytes.clone());
                if !b.fits(&item, self.max_request) {
                    break;
                }
                b.push(item);
                w.in_flight = true;
            }
        }
        if !once {
            let mut wire = HashSet::new();
            let mut gets = 0usize;
            for k in &self.get_order {
                let Some(g) = self.gets.get_mut(k) else {
                    continue;
                };
                let wk = wire_get_key(*k);
                if wire.contains(&wk) {
                    g.in_flight = true;
                    continue;
                }
                let item = Item::Get(wk);
                if gets >= MAX_GETS_PER_REQUEST || !b.fits(&item, self.max_request) {
                    break;
                }
                b.push(item);
                gets += 1;
                wire.insert(wk);
                g.in_flight = true;
            }
        }
        (!b.is_empty()).then(|| (b.build(self.hw_id, self.my_id), once))
    }

    fn requeue_in_flight(&mut self) {
        for g in self.gets.values_mut() {
            g.in_flight = false;
        }
        let mut kept = Vec::new();
        for mut w in std::mem::take(&mut self.writes) {
            if !w.in_flight {
                kept.push(w);
                continue;
            }
            w.in_flight = false;
            w.attempts += 1;
            if w.once || w.attempts >= WRITE_RETRIES {
                tracing::warn!("write {} unconfirmed (connection lost)", w.key);
                if !is_private(&w.key) || w.key.struct_id == StructId::COMMAND {
                    self.sh.emit(Event::WriteFailed(w.key));
                }
                w.resolve(|| Outcome::Lost);
            } else {
                kept.push(w);
            }
        }
        self.writes = kept;
    }

    fn store(&self, k: Key, v: Value, notify: bool) {
        let changed = {
            let mut st = lock(&self.sh.state);
            st.values.insert(k, v.clone()).as_ref() != Some(&v)
        };
        if changed || notify {
            self.sh.emit(Event::Value(k, v));
        }
    }

    fn process_reply(&mut self, r: Reply) {
        let mut rsps: Vec<(Key, Value)> = Vec::new();
        let mut meters_changed = false;
        {
            let mut st = lock(&self.sh.state);
            let i8s = |d: &[u8]| d.iter().map(|&b| b as i8).collect::<Vec<i8>>();
            for f in &r.fragments {
                match f.opcode {
                    opcode::VU_DATA_IN => st.meters.vu_in = i8s(&f.data),
                    opcode::VU_DATA_OUT => st.meters.vu_out = i8s(&f.data),
                    opcode::GR_DATA_IN => st.meters.gr_in = i8s(&f.data),
                    opcode::GR_DATA_OUT => st.meters.gr_out = i8s(&f.data),
                    opcode::VU_DATA_READING => {
                        let (v, i) = crate::state::amp_readings(&f.data);
                        st.meters.out_voltage = v;
                        st.meters.out_current = i;
                    }
                    opcode::ADC => {
                        // docs/protocol.md 4.3: adc >= 24, t = adc - 24; t < 16 are unit sensors.
                        if let [adc, hi, lo, ..] = f.data[..]
                            && (24..40).contains(&adc)
                        {
                            let t = adc - 24;
                            self.temps.insert(t, i32::from(hi));
                            self.temps.insert(t + 1, i32::from(lo));
                            st.meters.temperature = self.temps.values().max().copied();
                        }
                    }
                    opcode::RSP => {
                        let Some((mut k, vb)) = f.key_value() else {
                            continue;
                        };
                        // Preset slot names come back with the preset count
                        // in `index` (e.g. (9,16,6,100) for a GET of
                        // (9,16,6,0)), measured on a real SBD44.
                        if k.struct_id == StructId::PRESET_GLOBAL
                            && k.member_id == MemberId::SHORT_NAME
                            && k.channel > 0
                        {
                            k.index = 0;
                        }
                        // Empty slots: the first byte is 0 and the following
                        // non-zero bytes list further empty slot numbers
                        // (protocol.md 5.2; seen on a real SBD44).
                        if k.struct_id == StructId::PRESET_GLOBAL
                            && k.member_id == MemberId::SHORT_NAME
                            && k.channel > 0
                            && vb.first() == Some(&0)
                        {
                            rsps.push((k, Value::Str(String::new())));
                            for &n in vb[1..].iter().filter(|&&n| n != 0) {
                                rsps.push((
                                    key(StructId::PRESET_GLOBAL, MemberId::SHORT_NAME, n, 0),
                                    Value::Str(String::new()),
                                ));
                            }
                            continue;
                        }
                        if matches!(k.struct_id, StructId::FIR | StructId::FIR_BLOCK) {
                            continue;
                        }
                        match value::decode(k.member_id.format(), vb) {
                            Ok(v) => rsps.push((k, normalize(v))),
                            Err(e) => tracing::debug!("undecodable RSP {k}: {e}"),
                        }
                        continue;
                    }
                    _ => continue,
                }
                meters_changed = true;
            }
        }
        if meters_changed {
            let now = Instant::now();
            if self
                .last_meter_event
                .is_none_or(|t| now - t >= METER_EVENT_MIN)
            {
                self.last_meter_event = Some(now);
                let m = lock(&self.sh.state).meters.clone();
                self.sh.emit(Event::Meters(m));
            }
        }

        let echoes: HashMap<Key, Value> = rsps.iter().cloned().collect();

        // Writes carried by this frame.
        let (in_flight, queued): (Vec<_>, Vec<_>) = std::mem::take(&mut self.writes)
            .into_iter()
            .partition(|w| w.in_flight);
        self.writes = queued;
        let confirmed: HashSet<Key> = in_flight.iter().map(|w| w.key).collect();
        let mut retry = Vec::new();
        let mut verify_gets: Vec<Key> = Vec::new();
        for mut w in in_flight {
            w.in_flight = false;
            let superseded = self.writes.iter().position(|q| q.key == w.key);
            if matches!(w.key.struct_id, StructId::PRESET_GLOBAL) || w.once {
                tracing::debug!(
                    "SET {} = {} -> echo {:?}",
                    w.key,
                    w.value,
                    echoes.get(&w.key)
                );
            }
            match echoes.get(&w.key) {
                Some(echo) => {
                    if !is_private(&w.key) && superseded.is_none() {
                        if !values_match(&w.key, &w.value, echo) {
                            self.sh.emit(Event::WriteMismatch {
                                key: w.key,
                                sent: w.value.clone(),
                                echoed: echo.clone(),
                            });
                        }
                        self.store(w.key, echo.clone(), true);
                    }
                    let e = echo.clone();
                    w.resolve(|| Outcome::Echoed(e.clone()));
                }
                // A newer value for the key is queued: it decides, this one
                // is history (a drag sends many in a row).
                None if !w.once && superseded.is_some() => {
                    let p = superseded.unwrap_or_default();
                    let q = &mut self.writes[p];
                    q.ids.append(&mut w.ids);
                    q.waiters.append(&mut w.waiters);
                }
                None if w.once || w.attempts + 1 >= WRITE_RETRIES => {
                    if w.once || is_private(&w.key) {
                        tracing::warn!("write {} not echoed by the unit", w.key);
                        if w.key != CHECK_PASSWORD {
                            self.sh.emit(Event::WriteFailed(w.key));
                        }
                    } else {
                        // Read it back; report only if the unit has another value.
                        tracing::debug!("write {} not echoed, verifying by read-back", w.key);
                        self.verify.insert(w.key, w.value.clone());
                        verify_gets.push(w.key);
                    }
                    w.resolve(|| Outcome::NoEcho);
                }
                None => {
                    w.attempts += 1;
                    match superseded {
                        Some(p) => {
                            let q = &mut self.writes[p];
                            q.ids.append(&mut w.ids);
                            q.waiters.append(&mut w.waiters);
                        }
                        None => retry.push(w),
                    }
                }
            }
        }
        retry.append(&mut self.writes);
        self.writes = retry;
        if !verify_gets.is_empty() {
            self.queue_gets(&verify_gets, false, None);
        }

        // Other values. Ignored while a write to the key is pending (2.6).
        for (k, v) in rsps {
            if confirmed.contains(&k) || is_private(&k) || self.writes.iter().any(|w| w.key == k) {
                continue;
            }
            if let Some(sent) = self.verify.remove(&k) {
                if values_match(&k, &sent, &v) {
                    tracing::debug!("write {k} confirmed by read-back");
                } else {
                    tracing::warn!("write {k}: unit has {v}, sent {sent}");
                    self.sh.emit(Event::WriteFailed(k));
                }
                self.store(k, v, true);
                continue;
            }
            let notify = self.gets.get(&k).is_some_and(|g| g.notify);
            self.store(k, v, notify);
        }

        // GET bookkeeping.
        let mut done = Vec::new();
        for (k, g) in self.gets.iter_mut() {
            if echoes.contains_key(k) {
                done.push(*k);
            } else if g.in_flight {
                g.in_flight = false;
                g.retries += 1;
                if g.retries >= GET_RETRIES {
                    tracing::debug!("giving up on GET {k}");
                    if self.verify.remove(k).is_some() {
                        self.sh.emit(Event::WriteFailed(*k));
                    }
                    done.push(*k);
                }
            }
        }
        if !done.is_empty() {
            for k in &done {
                self.gets.remove(k);
                for b in &mut self.batches {
                    b.remaining.remove(k);
                }
            }
            let gets = &self.gets;
            self.get_order.retain(|k| gets.contains_key(k));
            self.check_batches();
        }
    }

    fn check_batches(&mut self) {
        let (finished, open): (Vec<_>, Vec<_>) = std::mem::take(&mut self.batches)
            .into_iter()
            .partition(|b| b.remaining.is_empty());
        self.batches = open;
        for b in finished {
            match b.kind {
                BatchKind::Sync => self.sh.emit(Event::SyncComplete),
                BatchKind::Waiter(tx) => {
                    let _ = tx.send(());
                }
                BatchKind::Bootstrap => self.bootstrap_done(),
            }
        }
    }

    fn bootstrap_done(&mut self) {
        self.bootstrapping = false;
        let m = self.sh.model;
        let mf = lock(&self.sh.state).int(&MODEL_FIRMWARE);
        match mf {
            Some(v) if !m.model_firmware.contains(&v) => {
                self.fatal = Some(Error::Unsupported(format!(
                    "{} model firmware {v}",
                    self.sh.announcement.skin_id()
                )));
                return;
            }
            None => {
                tracing::warn!(
                    "{}: unit did not report MODEL_FIRMWARE; session is read-only",
                    self.sh.addr
                );
                self.sh.read_only.store(true, Ordering::Relaxed);
            }
            _ => {}
        }
        self.last_refresh = Instant::now();
        self.sh.set_conn(ConnectionState::Connected);
        if let Some(tx) = self.connect_tx.take() {
            let _ = tx.send(Ok(()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_proto::Fragment;

    #[test]
    fn text_encoding() {
        let (b, v) = encode_text("Sub~Left é", 16);
        assert_eq!(b, b"SubLeft         ".to_vec());
        assert_eq!(v, Value::Str("SubLeft".into()));
        let (b, _) = encode_text("averyveryverylongname", 8);
        assert_eq!(b, b"averyver".to_vec());
    }

    #[test]
    fn parse_skips_garbage_and_handles_split() {
        let r = Reply {
            header: [0; 4],
            pc_id: 3,
            hw_id: 0,
            fragments: vec![Fragment {
                opcode: opcode::RSP,
                data: vec![7, 14, 0, 0, 1],
            }],
        };
        let enc = r.encode();
        let mut buf = b"xxD".to_vec();
        assert!(parse(&mut buf).is_none());
        buf.extend_from_slice(&enc[..5]);
        assert!(parse(&mut buf).is_none());
        buf.extend_from_slice(&enc[5..]);
        assert!(matches!(parse(&mut buf), Some(Parsed::Reply(x)) if x == r));
        assert!(buf.is_empty());
        let mut buf = b"DDN\x00\x00\x07\x00\x00\x00\x00".to_vec();
        assert!(matches!(parse(&mut buf), Some(Parsed::Nack(_))));
    }

    #[test]
    fn substitutions() {
        assert_eq!(wire_get_key(MODEL_FIRMWARE), ACCESS_RIGHTS);
        assert_eq!(wire_get_key(BUILD_NUMBER), SW_VERSION);
        assert_eq!(wire_get_key(UNIT_NAME), UNIT_NAME);
    }

    #[test]
    fn ids_wrap() {
        assert_eq!(next_id(253), 254);
        assert_eq!(next_id(254), 1);
    }
}
