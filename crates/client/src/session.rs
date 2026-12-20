//! One TCP session per unit: request/response loop, write queue with echo
//! confirmation, polling and meters. See docs/protocol.md sections 2-4.

use std::net::SocketAddr;

use dspctl_proto::model::Model;
use dspctl_proto::value::Value;
use dspctl_proto::{Announcement, Key};
use tokio::sync::broadcast;

use crate::{ConnectOptions, ConnectionState, Event, Result, State};

/// Handle to a running session. Cheap to clone; the session stops when the
/// last handle is dropped or [`UnitHandle::close`] is called.
#[derive(Clone)]
pub struct UnitHandle {
    // implementation-defined
}

impl UnitHandle {
    pub fn addr(&self) -> SocketAddr {
        todo!()
    }
    pub fn announcement(&self) -> &Announcement {
        todo!()
    }
    pub fn model(&self) -> &'static Model {
        todo!()
    }
    pub fn connection_state(&self) -> ConnectionState {
        todo!()
    }
    /// Snapshot of the cache.
    pub fn state(&self) -> State {
        todo!()
    }
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        todo!()
    }
    /// Queue reads of the given keys.
    pub fn read(&self, _keys: &[Key]) {
        todo!()
    }
    /// Queue a read of every parameter of the model (plus preset names when
    /// `with_presets`). Emits [`Event::SyncComplete`] when done.
    pub fn read_all(&self, _with_presets: bool) {
        todo!()
    }
    /// Validate (model ranges, forbidden keys, layer) and queue a write.
    /// Coalesces with a pending write of the same key.
    pub fn set(&self, _key: Key, _value: Value) -> Result<()> {
        todo!()
    }
    /// Enable fast polling for meters.
    pub fn want_meters(&self, _on: bool) {
        todo!()
    }
    /// Recall preset `n` (1..=presets): SET (9,18)=n, then command 1, then
    /// re-read everything.
    pub async fn recall_preset(&self, _n: u8) -> Result<()> {
        todo!()
    }
    /// Store current settings into slot `n`, optionally renaming it first.
    pub async fn store_preset(&self, _n: u8, _name: Option<&str>) -> Result<()> {
        todo!()
    }
    /// Send one allowed command pulse (standby, wake, locate, ...).
    pub async fn command(&self, _code: u8) -> Result<()> {
        todo!()
    }
    /// Log in by writing CHECK_PASSWORD, then re-read user level and rights.
    pub async fn login(&self, _password: &str) -> Result<()> {
        todo!()
    }
    /// Write a value and wait until the unit echoes it.
    pub async fn set_confirmed(&self, _key: Key, _value: Value) -> Result<Value> {
        todo!()
    }
    pub async fn close(&self) {
        todo!()
    }
}

pub(crate) async fn connect(_addr: SocketAddr, _announcement: Option<Announcement>, _opts: ConnectOptions) -> Result<UnitHandle> {
    todo!()
}
