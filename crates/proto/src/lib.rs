//! Wire protocol of ALLDSP "ALLControl" DSP modules (MK2, TCP port 50675).
//!
//! Clean-room implementation written from the protocol description in
//! `docs/protocol.md`. Nothing in this crate does I/O.

pub mod announce;
pub mod cipher;
pub mod frame;
pub mod key;
pub mod model;
pub mod setup;
pub mod value;

pub use announce::Announcement;
pub use frame::{Fragment, Item, Reply, Request, RequestBuilder};
pub use key::{Key, MemberId, StructId};

/// TCP control port of every unit.
pub const CONTROL_PORT: u16 = 50675;
/// UDP ports units broadcast their announcement to.
pub const ANNOUNCE_PORTS: [u16; 2] = [50674, 50774];

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("frame too short ({0} bytes)")]
    Short(usize),
    #[error("bad signature {0:02x?}")]
    Signature([u8; 3]),
    #[error("length field {field} does not match frame length {actual}")]
    Length { field: usize, actual: usize },
    #[error("checksum mismatch")]
    Checksum,
    #[error("truncated fragment at offset {0}")]
    Truncated(usize),
    #[error("value of {0} bytes does not fit the member format")]
    ValueSize(usize),
}
