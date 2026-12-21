//! `dspctl-sim`: run a simulated SBD44 D4 unit on the network.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::Parser;
use dspctl_sim::{Faults, SimConfig};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "dspctl-sim",
    about = "Simulated ALLDSP SBD44 MK2 + D4 unit (Sinbosen D4-3500)"
)]
struct Args {
    /// TCP control address.
    #[arg(long, default_value = "0.0.0.0:50675")]
    bind: SocketAddr,
    /// UDP broadcast target for the 1 s announcement.
    #[arg(
        long,
        default_value = "255.255.255.255:50774",
        conflicts_with = "no_announce"
    )]
    announce: SocketAddr,
    /// Do not broadcast announcements.
    #[arg(long)]
    no_announce: bool,
    /// MAC address reported in the announcement.
    #[arg(long)]
    mac: Option<String>,
    /// Serial number (24 bit).
    #[arg(long)]
    serial: Option<u32>,
    /// Add the "67890Q" MK2 marker to the announcement.
    #[arg(long)]
    mk2_marker: bool,
    /// Load state from this JSON file at start and save it on change.
    #[arg(long)]
    state_file: Option<PathBuf>,
    /// Start with user level Locked instead of Admin.
    #[arg(long)]
    start_locked: bool,
    /// Reject SETs and commands outside the current user's access rights.
    #[arg(long)]
    enforce_rights: bool,
    /// Drop this percentage of replies.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=100))]
    drop_pct: u8,
    /// Delay every reply by this many milliseconds.
    #[arg(long, default_value_t = 0)]
    latency_ms: u64,
    /// Send replies in several small TCP writes.
    #[arg(long)]
    split_replies: bool,
    /// Mean synthetic input level in dB.
    #[arg(long, default_value_t = -18.0, allow_negative_numbers = true)]
    signal_db: f64,
    /// Put meters into replies to pure-GET requests too.
    #[arg(long)]
    meters_in_get_replies: bool,
    /// Serve several controllers at once (the real unit serves one).
    #[arg(long)]
    multi_controller: bool,
    /// Milliseconds after a session ends before the next connection is
    /// accepted (real unit: about 1000).
    #[arg(long, default_value_t = 1000)]
    cooldown_ms: u64,
    /// Milliseconds the first reply on a connection is delayed (real unit:
    /// about 200).
    #[arg(long, default_value_t = 200)]
    first_reply_ms: u64,
    /// -v: trace every request and reply; -vv: also hex frames.
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let a = Args::parse();
    let default = match a.verbose {
        0 => "info",
        1 => "info,dspctl_sim=debug",
        _ => "info,dspctl_sim=trace",
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default)),
        )
        .init();

    let d = SimConfig::default();
    let cfg = SimConfig {
        bind: a.bind,
        announce: (!a.no_announce).then_some(a.announce),
        mac: a.mac.unwrap_or(d.mac.clone()),
        serial: a.serial.unwrap_or(d.serial) & 0xFF_FFFF,
        mk2_marker: a.mk2_marker,
        state_file: a.state_file,
        start_locked: a.start_locked,
        enforce_rights: a.enforce_rights,
        faults: Faults {
            drop_reply_pct: a.drop_pct,
            extra_latency: Duration::from_millis(a.latency_ms),
            split_replies: a.split_replies,
        },
        signal_db: a.signal_db,
        meters_in_get_replies: a.meters_in_get_replies,
        single_controller: !a.multi_controller,
        reconnect_cooldown: Duration::from_millis(a.cooldown_ms),
        first_reply_delay: Duration::from_millis(a.first_reply_ms),
        ..d
    };
    let sim = dspctl_sim::spawn(cfg).await?;
    tokio::signal::ctrl_c().await?;
    tracing::info!("Ctrl-C: saving state and exiting");
    let v = sim.violations();
    if !v.is_empty() {
        tracing::warn!("{} NEVER-SEND violation(s) recorded this session", v.len());
    }
    sim.shutdown().await;
    Ok(())
}
