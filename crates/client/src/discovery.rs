//! Unit discovery. Only ever sends the 9-byte TCP probe; never any of the
//! vendor's bootloader/firmware fallbacks (docs/protocol.md 1.3).

use std::net::SocketAddr;
use std::time::Duration;

use dspctl_proto::Announcement;

use crate::{Discovered, Result};

pub(crate) async fn probe(_addr: SocketAddr, _timeout: Duration) -> Result<Announcement> {
    todo!()
}

pub(crate) async fn discover(_probe_hosts: &[SocketAddr], _duration: Duration) -> Result<Vec<Discovered>> {
    todo!()
}
