//! Discovery, session handling and a live state cache for ALLDSP units.
//!
//! This file is the API contract shared by the CLI and the GUI. Signatures of
//! the public items below are stable; implementations live in the modules.

pub mod discovery;
pub mod session;
pub mod state;

use std::net::SocketAddr;
use std::time::Duration;

pub use dspctl_proto as proto;
use dspctl_proto::model::Model;
use dspctl_proto::value::Value;
use dspctl_proto::{Announcement, Key};

pub use discovery::{local_ipv4_subnets, subnet_hosts};
pub use session::UnitHandle;
pub use state::{Meters, State};

/// A unit found on the network.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Discovered {
    pub addr: SocketAddr,
    pub announcement: Announcement,
    /// Supported model for this skin id, if any.
    #[serde(skip)]
    pub model: Option<&'static Model>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ConnectionState {
    Connecting,
    /// Connected, initial read in progress.
    Syncing,
    Connected,
    /// Lost; the session retries on its own.
    Reconnecting,
    Closed,
}

/// Events published by a session.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A value was read from (or confirmed by) the unit.
    Value(Key, Value),
    /// A write was echoed with a different value (clamped/refused by the unit).
    WriteMismatch {
        key: Key,
        sent: Value,
        echoed: Value,
    },
    /// A write was not confirmed after retries.
    WriteFailed(Key),
    Meters(Meters),
    Connection(ConnectionState),
    /// All keys requested by a full read have been answered.
    SyncComplete,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("protocol: {0}")]
    Proto(#[from] dspctl_proto::Error),
    #[error("refused: {0}")]
    Refused(String),
    #[error("timeout")]
    Timeout,
    #[error("session closed")]
    Closed,
    #[error("unsupported unit: skin {0}")]
    Unsupported(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Options for [`connect`].
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Idle poll interval while meters are wanted (vendor: ~60 ms).
    pub meter_interval: Duration,
    /// Idle poll interval without meters.
    pub idle_interval: Duration,
    /// Time to wait for a reply before resending the identical frame.
    pub resend_after: Duration,
    /// Resends before the connection is considered lost and re-opened.
    pub max_resends: u32,
    /// Allow writes to the speaker (developer) layer.
    pub installer_mode: bool,
    /// Never write; reads only.
    pub read_only: bool,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            meter_interval: Duration::from_millis(60),
            idle_interval: Duration::from_millis(250),
            resend_after: Duration::from_millis(300),
            max_resends: 3,
            installer_mode: false,
            read_only: false,
        }
    }
}

/// Connect to a unit. `announcement` (from discovery or a probe) selects the
/// model; without it the unit is probed first.
pub async fn connect(
    addr: SocketAddr,
    announcement: Option<Announcement>,
    opts: ConnectOptions,
) -> Result<UnitHandle> {
    session::connect(addr, announcement, opts).await
}

/// Ask one address for its announcement (TCP probe on port 50675). Sends only
/// the 9-byte probe, never anything else.
pub async fn probe(addr: SocketAddr, timeout: Duration) -> Result<Announcement> {
    discovery::probe(addr, timeout).await
}

/// Discover units: listen for UDP announcements and probe the given hosts.
/// Returns everything seen within `duration`.
pub async fn discover(probe_hosts: &[SocketAddr], duration: Duration) -> Result<Vec<Discovered>> {
    discovery::discover(probe_hosts, duration).await
}

/// Model for an announcement, if dspctl supports it.
pub fn model_for(a: &Announcement) -> Option<&'static Model> {
    dspctl_proto::model::MODELS
        .iter()
        .copied()
        .find(|m| m.matches(a.skin))
}
