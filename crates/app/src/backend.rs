//! Tokio side of the app: one runtime, the session event pump and a helper
//! that runs async client calls and hands results back to the UI thread.
//!
//! Client events are collected in an [`Inbox`] by a pump task. The UI thread
//! drains it from a slint timer (see `ui.rs`), so a burst of events (a full
//! read, 60 ms meter polls) never floods the event loop; meters are applied
//! at most at the configured rate (<= 20 Hz).

use std::sync::{Arc, Mutex, OnceLock};

use dspctl_client::{ConnectionState, Event, Meters, UnitHandle};
use dspctl_proto::Key;
use dspctl_proto::value::Value;
use tokio::runtime::Runtime;
use tokio::sync::broadcast::error::RecvError;

pub fn runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("dspctl-net")
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

#[derive(Default)]
pub struct Inbox {
    /// Session generation the pending items belong to.
    pub sess: u64,
    pub values: Vec<(Key, Value)>,
    pub meters: Option<Meters>,
    pub conn: Option<ConnectionState>,
    /// (message, is_error)
    pub toasts: Vec<(String, bool)>,
    pub synced: bool,
    /// Keys whose write was not confirmed (re-read by the UI thread).
    pub failed: Vec<Key>,
}

pub type SharedInbox = Arc<Mutex<Inbox>>;

pub fn lock(i: &SharedInbox) -> std::sync::MutexGuard<'_, Inbox> {
    i.lock().unwrap_or_else(|e| e.into_inner())
}

/// Forward a session's events into the inbox until the session ends or a
/// newer session (generation) replaces it.
pub fn spawn_pump(
    handle: &UnitHandle,
    inbox: SharedInbox,
    sess: u64,
    describe: impl Fn(&Key) -> String + Send + 'static,
) {
    let mut rx = handle.subscribe();
    runtime().spawn(async move {
        loop {
            let ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            };
            let mut ib = lock(&inbox);
            if ib.sess != sess {
                break;
            }
            match ev {
                Event::Value(k, v) => ib.values.push((k, v)),
                Event::WriteMismatch { key, sent, echoed } => {
                    ib.toasts.push((
                        format!(
                            "The unit adjusted {}: sent {sent}, unit has {echoed}.",
                            describe(&key)
                        ),
                        true,
                    ));
                    ib.values.push((key, echoed));
                }
                Event::WriteFailed(key) => {
                    ib.toasts.push((
                        format!(
                            "Write not confirmed by the unit: {}. Value re-read.",
                            describe(&key)
                        ),
                        true,
                    ));
                    ib.failed.push(key);
                }
                Event::Meters(m) => ib.meters = Some(m),
                Event::Connection(c) => ib.conn = Some(c),
                Event::SyncComplete => ib.synced = true,
            }
        }
    });
}

/// Run `fut` on the runtime and call `then` with its output on the UI thread.
pub fn spawn<T, F>(fut: F, then: impl FnOnce(T) + Send + 'static)
where
    T: Send + 'static,
    F: std::future::Future<Output = T> + Send + 'static,
{
    runtime().spawn(async move {
        let r = fut.await;
        let _ = slint::invoke_from_event_loop(move || then(r));
    });
}
