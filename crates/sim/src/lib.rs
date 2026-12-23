//! Simulator of an ALLDSP SBD44 MK2 + D4 DSP amp module (Sinbosen D4-3500)
//! speaking the ALLDSP MK2 Ethernet control protocol (`docs/protocol.md`).
//!
//! - TCP control server (protocol.md 2, 3, 4) with stream reassembly
//! - UDP announcement broadcast (1.1) and TCP probe answer (1.2)
//! - NEVER-SEND detection (1.3): recorded in [`SimHandle::violations`]
//! - key store seeded from `dspctl_proto::model::SBD44_D4` (5.2)
//! - presets, commands, login, synthetic meters, faults, persistence

mod device;
mod stream;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Context;
use dspctl_proto::{Announcement, Key, Reply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, trace, warn};

pub use device::{FORBIDDEN_COMMANDS, PRESET_SLOTS};
pub use dspctl_proto::value::Value;

use device::{Device, DeviceCfg, Rng, describe_item};
use stream::{Event, Splitter, ddn, hex};

/// Skin id of the SBD44 family (1.1).
pub const SKIN: [u8; 3] = [1, 10, 51];
/// A partial frame older than this is answered with a DDN error (2.5).
const PARTIAL_TIMEOUT: Duration = Duration::from_millis(250);
const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// Client-robustness faults (all off by default).
#[derive(Debug, Clone, Default)]
pub struct Faults {
    /// Percentage (0-100) of DDW replies silently not sent.
    pub drop_reply_pct: u8,
    /// Added before every reply.
    pub extra_latency: Duration,
    /// Send each reply in several small TCP writes.
    pub split_replies: bool,
}

/// One fixed meter block, for deterministic replies in tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MeterFrame {
    pub vu_in: [i8; 4],
    pub vu_out: [i8; 4],
    pub gr_in: [i8; 4],
    pub gr_out: [i8; 4],
    /// ADC fragment `adc, hi, lo` (4.3).
    pub adc: [u8; 3],
}

impl MeterFrame {
    /// The synthetic meter block of protocol.md section 8.
    pub const DOC_EXAMPLE: MeterFrame = MeterFrame {
        vu_in: [-94, -81, -82, -81],
        vu_out: [-108, -108, -91, -90],
        gr_in: [0; 4],
        gr_out: [0; 4],
        adc: [0x18, 0x18, 0x00],
    };
}

#[derive(Debug, Clone)]
pub struct SimConfig {
    /// TCP control address (default 0.0.0.0:50675).
    pub bind: SocketAddr,
    /// UDP broadcast target for the announcement, e.g. 255.255.255.255:50774.
    pub announce: Option<SocketAddr>,
    pub announce_interval: Duration,
    pub mac: String,
    pub serial: u32,
    /// Put the "67890Q" MK2 marker into the announcement (1.1). Off by
    /// default like the captured AD42, so the vendor client sends its first
    /// request legacy-framed.
    pub mk2_marker: bool,
    /// Login passwords per user level (1 Factory, 2 Developer, 3 Admin, 4 User).
    pub passwords: Vec<(u32, String)>,
    /// Start as Locked (5) instead of Admin (3).
    pub start_locked: bool,
    /// Reject SETs and commands outside the current user's access rights.
    pub enforce_rights: bool,
    pub state_file: Option<PathBuf>,
    pub faults: Faults,
    /// Mean synthetic input level in dB.
    pub signal_db: f64,
    /// Replace synthetic meters with a fixed block.
    pub fixed_meters: Option<MeterFrame>,
    /// Also put meters into replies to pure-GET requests (protocol.md E3
    /// style). Off by default: the real capture G3 shows RSPs only.
    pub meters_in_get_replies: bool,
    pub seed: u64,
    /// The unit serves one controller at a time (protocol.md 11.7): while a
    /// session is open, further TCP connections are accepted and closed at
    /// once, so a discovery probe fails.
    pub single_controller: bool,
    /// After a session ends the unit accepts the next connection only after
    /// this long (about 1 s on the real unit). Needs `single_controller`.
    pub reconnect_cooldown: Duration,
    /// Extra delay of the first reply on each connection (about 200 ms on
    /// the real unit).
    pub first_reply_delay: Duration,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                dspctl_proto::CONTROL_PORT,
            ),
            announce: None,
            announce_interval: Duration::from_secs(1),
            mac: "02:d4:35:00:00:01".into(),
            serial: 0x00_35_00,
            mk2_marker: false,
            passwords: vec![
                (1, "factory".into()),
                (2, "dev".into()),
                (3, "admin".into()),
                (4, "user".into()),
            ],
            start_locked: false,
            enforce_rights: false,
            state_file: None,
            faults: Faults::default(),
            signal_db: -18.0,
            fixed_meters: None,
            meters_in_get_replies: false,
            seed: 0x005E_EDD4_3500,
            single_controller: true,
            reconnect_cooldown: Duration::from_secs(1),
            first_reply_delay: Duration::from_millis(200),
        }
    }
}

impl SimConfig {
    /// Config for tests: loopback, ephemeral port, no announce, short
    /// connection delays (one controller at a time stays on).
    pub fn local() -> Self {
        Self {
            bind: "127.0.0.1:0".parse().expect("static addr"),
            reconnect_cooldown: Duration::from_millis(50),
            first_reply_delay: Duration::ZERO,
            ..Self::default()
        }
    }

    pub fn announcement(&self) -> Vec<u8> {
        Announcement::build(&self.mac, self.serial, SKIN, self.mk2_marker)
    }
}

/// One-controller-at-a-time bookkeeping.
#[derive(Default)]
struct Gate {
    active: usize,
    last_close: Option<Instant>,
}

struct Shared {
    dev: Mutex<Device>,
    cfg: SimConfig,
    save: Notify,
    gate: Mutex<Gate>,
}

impl Shared {
    fn dev(&self) -> MutexGuard<'_, Device> {
        self.dev.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn gate(&self) -> MutexGuard<'_, Gate> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Decide whether a new connection is served (protocol.md 11.7).
    fn admit(&self) -> bool {
        let mut g = self.gate();
        if self.cfg.single_controller
            && (g.active > 0
                || g.last_close
                    .is_some_and(|t| t.elapsed() < self.cfg.reconnect_cooldown))
        {
            return false;
        }
        g.active += 1;
        true
    }

    fn released(&self) {
        let mut g = self.gate();
        g.active = g.active.saturating_sub(1);
        g.last_close = Some(Instant::now());
    }

    fn after_change(&self, dev: &mut Device) {
        if dev.take_dirty() && self.cfg.state_file.is_some() {
            self.save.notify_one();
        }
    }

    fn save_now(&self) {
        let Some(path) = &self.cfg.state_file else {
            return;
        };
        let json = {
            let dev = self.dev();
            serde_json::to_string_pretty(&dev.to_persisted())
        };
        let res = json.map_err(anyhow::Error::from).and_then(|j| {
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, j)?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        });
        match res {
            Ok(()) => debug!(target: "dspctl_sim", "state saved to {}", path.display()),
            Err(e) => {
                warn!(target: "dspctl_sim", "saving state to {} failed: {e:#}", path.display())
            }
        }
    }
}

pub struct SimHandle {
    addr: SocketAddr,
    shared: Arc<Shared>,
    stop: Option<watch::Sender<bool>>,
    tasks: Vec<JoinHandle<()>>,
}

impl SimHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Current value of a key as a GET would return it (computed keys such
    /// as ACCESS_RIGHTS and preset slot names included). `None` for unknown
    /// keys and opaque byte keys (FIR blocks, UI_CONTROL).
    pub fn value(&self, key: Key) -> Option<Value> {
        self.shared.dev().value(key)
    }

    /// Set a value directly (no clamping, no side effects).
    pub fn set_value(&self, key: Key, value: Value) {
        let mut d = self.shared.dev();
        d.set_value(key, value);
        self.shared.after_change(&mut d);
    }

    /// Remove a key: the unit stops answering GETs of it, e.g. MODEL_FIRMWARE
    /// `(13,49,0,0)` for a unit that does not report its model firmware.
    pub fn remove_value(&self, key: Key) {
        let mut d = self.shared.dev();
        d.remove_value(key);
        self.shared.after_change(&mut d);
    }

    /// Value of a key stored in preset slot `n` (`None`: empty slot or key
    /// not part of a preset).
    pub fn preset_value(&self, n: u8, key: Key) -> Option<Value> {
        self.shared.dev().preset_value(n, key)
    }

    /// Power-cycle the unit's state: DSP values come back from the startup
    /// preset slot, or stay as they are for "last setting" (protocol.md 5.2,
    /// `(13,43)`). Open connections are not dropped; close sessions first,
    /// as a real power cycle would.
    pub fn power_cycle(&self) {
        let mut d = self.shared.dev();
        d.power_cycle();
        self.shared.after_change(&mut d);
    }

    /// NEVER-SEND violations seen so far (protocol.md 1.3).
    pub fn violations(&self) -> Vec<String> {
        self.shared.dev().violations.clone()
    }

    /// Number of request frames (MK2 or legacy) processed.
    pub fn requests_seen(&self) -> usize {
        self.shared.dev().requests
    }

    /// The 42-byte announcement this unit broadcasts.
    pub fn announcement(&self) -> Vec<u8> {
        self.shared.cfg.announcement()
    }

    /// Stop all tasks, close connections and save the state file.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(true);
        }
        for t in self.tasks.drain(..) {
            let _ = t.await;
        }
        self.shared.save_now();
    }
}

impl Drop for SimHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(true);
        }
    }
}

pub async fn spawn(cfg: SimConfig) -> anyhow::Result<SimHandle> {
    let listener = TcpListener::bind(cfg.bind)
        .await
        .with_context(|| format!("binding {}", cfg.bind))?;
    let addr = listener.local_addr()?;
    let (ip, subnet) = match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => (0, 0), // DHCP (5.2)
        IpAddr::V4(v4) if v4.is_loopback() => (u32::from(v4), 0xFF00_0000),
        IpAddr::V4(v4) => (u32::from(v4), 0xFFFF_FF00),
        IpAddr::V6(_) => (0, 0),
    };
    let mut dev = Device::new(DeviceCfg {
        passwords: cfg.passwords.clone(),
        start_locked: cfg.start_locked,
        enforce_rights: cfg.enforce_rights,
        signal_db: cfg.signal_db,
        fixed_meters: cfg.fixed_meters,
        meters_in_get_replies: cfg.meters_in_get_replies,
        ip,
        subnet,
        seed: cfg.seed,
    });
    if let Some(path) = &cfg.state_file
        && path.exists()
    {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let p =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        dev.load_persisted(p);
        info!(target: "dspctl_sim", "state loaded from {}", path.display());
    }
    let shared = Arc::new(Shared {
        dev: Mutex::new(dev),
        cfg: cfg.clone(),
        save: Notify::new(),
        gate: Mutex::new(Gate::default()),
    });
    let (tx, rx) = watch::channel(false);
    let mut tasks = vec![tokio::spawn(accept_loop(
        listener,
        shared.clone(),
        rx.clone(),
    ))];
    if let Some(target) = cfg.announce {
        tasks.push(tokio::spawn(announce_loop(
            target,
            shared.clone(),
            rx.clone(),
        )));
    }
    if cfg.state_file.is_some() {
        tasks.push(tokio::spawn(save_loop(shared.clone(), rx.clone())));
    }
    info!(target: "dspctl_sim", "SBD44 D4 simulator listening on {addr} (MAC {}, serial {})", cfg.mac, cfg.serial);
    Ok(SimHandle {
        addr,
        shared,
        stop: Some(tx),
        tasks,
    })
}

async fn stopped(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>, mut rx: watch::Receiver<bool>) {
    let mut conns = tokio::task::JoinSet::new();
    let mut n: u64 = 0;
    loop {
        tokio::select! {
            _ = stopped(&mut rx) => break,
            r = listener.accept() => match r {
                Ok((sock, peer)) => {
                    n += 1;
                    if !shared.admit() {
                        info!(target: "dspctl_sim", "connection {n} from {peer} refused: unit busy");
                        drop(sock);
                        continue;
                    }
                    info!(target: "dspctl_sim", "connection {n} from {peer}");
                    conns.spawn(serve_conn(sock, peer, shared.clone(), rx.clone(), n));
                }
                Err(e) => warn!(target: "dspctl_sim", "accept failed: {e}"),
            },
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
    while conns.join_next().await.is_some() {}
}

async fn announce_loop(target: SocketAddr, shared: Arc<Shared>, mut rx: watch::Receiver<bool>) {
    let sock = match UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => s,
        Err(e) => {
            warn!(target: "dspctl_sim", "announce socket: {e}");
            return;
        }
    };
    if let Err(e) = sock.set_broadcast(true) {
        warn!(target: "dspctl_sim", "SO_BROADCAST: {e}");
    }
    let pkt = shared.cfg.announcement();
    let mut tick = tokio::time::interval(shared.cfg.announce_interval);
    let mut warned = false;
    info!(target: "dspctl_sim", "announcing to {target} every {:?}", shared.cfg.announce_interval);
    loop {
        tokio::select! {
            _ = stopped(&mut rx) => break,
            _ = tick.tick() => {
                match sock.send_to(&pkt, target).await {
                    Ok(_) => { trace!(target: "dspctl_sim", "announce sent to {target}"); warned = false; }
                    Err(e) if !warned => { warn!(target: "dspctl_sim", "announce to {target} failed: {e}"); warned = true; }
                    Err(_) => {}
                }
            }
        }
    }
}

async fn save_loop(shared: Arc<Shared>, mut rx: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stopped(&mut rx) => break,
            _ = shared.save.notified() => {
                tokio::select! {
                    _ = stopped(&mut rx) => break,
                    _ = tokio::time::sleep(SAVE_DEBOUNCE) => shared.save_now(),
                }
            }
        }
    }
}

async fn serve_conn(
    sock: TcpStream,
    peer: SocketAddr,
    shared: Arc<Shared>,
    mut rx: watch::Receiver<bool>,
    conn: u64,
) {
    let _ = sock.set_nodelay(true);
    let (mut rd, mut wr) = sock.into_split();
    let mut sp = Splitter::default();
    let mut rng = Rng::new(shared.cfg.seed ^ conn.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut buf = vec![0u8; 4096];
    let mut first_reply = true;
    'outer: loop {
        while let Some(ev) = sp.next_event() {
            match handle_event(ev, peer, &shared, &mut wr, &mut rng, &mut first_reply).await {
                Ok(true) => {}
                Ok(false) => break 'outer,
                Err(e) => {
                    debug!(target: "dspctl_sim", "{peer}: write failed: {e}");
                    break 'outer;
                }
            }
        }
        let partial = sp.has_partial();
        let read = tokio::select! {
            _ = stopped(&mut rx) => break,
            r = async {
                if partial {
                    tokio::time::timeout(PARTIAL_TIMEOUT, rd.read(&mut buf)).await.ok()
                } else {
                    Some(rd.read(&mut buf).await)
                }
            } => r,
        };
        match read {
            None => {
                if let Some(ev) = sp.flush_incomplete()
                    && handle_event(ev, peer, &shared, &mut wr, &mut rng, &mut first_reply)
                        .await
                        .is_err()
                {
                    break;
                }
            }
            Some(Ok(0)) => break,
            Some(Ok(n)) => {
                trace!(target: "dspctl_sim", "{peer} rx {n} bytes: {}", hex(&buf[..n]));
                sp.push(&buf[..n]);
            }
            Some(Err(e)) => {
                debug!(target: "dspctl_sim", "{peer}: read failed: {e}");
                break;
            }
        }
    }
    let _ = wr.shutdown().await;
    shared.released();
    info!(target: "dspctl_sim", "connection {conn} from {peer} closed");
}

/// Returns Ok(false) when the connection should be closed.
async fn handle_event(
    ev: Event,
    peer: SocketAddr,
    shared: &Shared,
    wr: &mut OwnedWriteHalf,
    rng: &mut Rng,
    first_reply: &mut bool,
) -> std::io::Result<bool> {
    match ev {
        Event::Probe(b) => {
            debug!(target: "dspctl_sim", "{peer} discovery probe {}: answering with announcement", hex(&b));
            wr.write_all(&shared.cfg.announcement()).await?;
        }
        Event::ResetConnection => {
            info!(target: "dspctl_sim", "{peer} sent DDRESETCONNECTIO: closing connection");
            return Ok(false);
        }
        Event::NeverSend { what, bytes } => {
            let dump = if bytes.len() > 48 {
                format!("{} .. ({} bytes)", hex(&bytes[..48]), bytes.len())
            } else {
                hex(&bytes)
            };
            shared.dev().violation(format!("{peer}: {what}: {dump}"));
        }
        Event::Bad {
            code,
            n1,
            n2,
            msg,
            bytes,
        } => {
            warn!(target: "dspctl_sim", "{peer} bad input, DDN code {code}: {msg}");
            debug!(target: "dspctl_sim", "{peer} full dump ({} bytes): {}", bytes.len(), hex(&bytes));
            wr.write_all(&ddn(code, n1, n2)).await?;
        }
        Event::Request(f) => {
            let items = match &f.items {
                Ok(items) => items.clone(),
                Err(e) => {
                    warn!(target: "dspctl_sim", "{peer} #{} unparseable items ({e}); frame: {}", f.pc_id, hex(&f.bytes));
                    Vec::new()
                }
            };
            if tracing::enabled!(target: "dspctl_sim", tracing::Level::DEBUG) {
                let desc: Vec<String> = items.iter().map(describe_item).collect();
                debug!(
                    target: "dspctl_sim",
                    "{peer} rx #{} hw={}{}: {}",
                    f.pc_id,
                    f.hw_id,
                    if f.legacy { " (legacy framing)" } else { "" },
                    if desc.is_empty() { "poll".to_string() } else { desc.join(", ") }
                );
                trace!(target: "dspctl_sim", "{peer} rx frame: {}", hex(&f.bytes));
            }
            let answer = {
                let mut d = shared.dev();
                let r = d.handle(&items);
                shared.after_change(&mut d);
                r
            };
            let Some((fragments, summary)) = answer else {
                debug!(target: "dspctl_sim", "{peer} #{}: answer too large, no reply", f.pc_id);
                return Ok(true);
            };
            let reply = Reply {
                header: [0; 4],
                pc_id: f.pc_id,
                hw_id: 0,
                fragments,
            }
            .encode();
            let faults = &shared.cfg.faults;
            if faults.drop_reply_pct > 0 && rng.unit() * 100.0 < f64::from(faults.drop_reply_pct) {
                debug!(target: "dspctl_sim", "{peer} tx #{} DROPPED (fault injection)", f.pc_id);
                return Ok(true);
            }
            debug!(target: "dspctl_sim", "{peer} tx #{} ({} bytes): {summary}", f.pc_id, reply.len());
            trace!(target: "dspctl_sim", "{peer} tx frame: {}", hex(&reply));
            // The first reply on a new connection is slow (protocol.md 11.7).
            if std::mem::take(first_reply) && !shared.cfg.first_reply_delay.is_zero() {
                tokio::time::sleep(shared.cfg.first_reply_delay).await;
            }
            if !faults.extra_latency.is_zero() {
                tokio::time::sleep(faults.extra_latency).await;
            }
            if faults.split_replies {
                let mut rest = reply.as_slice();
                while !rest.is_empty() {
                    let n = (1 + (rng.next_u64() % 7) as usize).min(rest.len());
                    wr.write_all(&rest[..n]).await?;
                    wr.flush().await?;
                    rest = &rest[n..];
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            } else {
                wr.write_all(&reply).await?;
            }
        }
    }
    Ok(true)
}
