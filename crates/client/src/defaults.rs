//! A unit's own defaults (its empty preset), learned from the unit and cached.
//!
//! Complete setup files reset every parameter they do not list. The values
//! they reset to must be the unit's, not dspctl's guesses: units differ per
//! model, firmware and channel (input sources, routing, compressor types).
//! [`learn`] asks the unit to load its empty preset (a live-state change like
//! a preset recall; stored presets are untouched), reads every parameter and
//! returns them as a [`Setup`]. The result is cached per skin id and firmware
//! build, so it is learned once per model and firmware.

use std::path::{Path, PathBuf};
use std::time::Duration;

use dspctl_proto::key::command;
use dspctl_proto::model::Model;
use dspctl_proto::setup::{Setup, skin_id};

use crate::{Error, Event, Result, UnitHandle};

/// Cache directory: `$DSPCTL_DATA_DIR/defaults`, else the platform data dir
/// (`$XDG_DATA_HOME`, `%APPDATA%`, `~/.local/share`) + `dspctl/defaults`.
pub fn cache_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("DSPCTL_DATA_DIR") {
        return PathBuf::from(d).join("defaults");
    }
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("dspctl").join("defaults")
}

/// Firmware build of the connected unit (`unit.build`), read if needed.
pub async fn firmware_build(h: &UnitHandle) -> Result<i64> {
    let p = h
        .model()
        .global_params()
        .into_iter()
        .find(|p| p.def.id == "unit.build")
        .ok_or_else(|| Error::Unsupported("no unit.build parameter".into()))?;
    if h.state().int(&p.key).is_none() {
        h.read_wait(&[p.key]).await?;
    }
    h.state().int(&p.key).ok_or(Error::Timeout)
}

/// Cache file for a model and firmware build.
pub fn cache_file(dir: &Path, model: &Model, build: i64) -> PathBuf {
    dir.join(format!("{}-build{build}.toml", skin_id(model)))
}

/// Cached defaults for the connected unit, if learned before.
pub async fn cached(h: &UnitHandle, dir: &Path) -> Result<Option<Setup>> {
    let file = cache_file(dir, h.model(), firmware_build(h).await?);
    Ok(std::fs::read_to_string(&file)
        .ok()
        .and_then(|t| Setup::from_toml(&t).ok()))
}

/// Load the unit's empty preset, read every parameter and cache the result.
/// Changes the live sound to the empty preset; the caller applies a setup
/// or recalls a preset afterwards.
pub async fn learn(h: &UnitHandle, dir: &Path) -> Result<Setup> {
    let build = firmware_build(h).await?;
    h.command(command::LOAD_EMPTY_PRESET).await?;
    // The unit rebuilds its DSP state; give it the same settle time as a recall.
    tokio::time::sleep(Duration::from_secs(1)).await;
    read_everything(h).await?;
    let st = h.state();
    let mut setup = Setup::from_values(h.model(), &st.values, Some("unit empty preset".into()));
    // Unit settings are not part of a preset.
    setup.values.retain(|path, _| !path.starts_with("unit."));
    std::fs::create_dir_all(dir)?;
    std::fs::write(
        cache_file(dir, h.model(), build),
        format!(
            "# Empty preset learned from the unit (firmware build {build}).\n{}",
            setup.to_toml(h.model())
        ),
    )?;
    Ok(setup)
}

/// Cached defaults, or learn them when `allow_learn` (which changes the live
/// sound). `Ok(None)` when not cached and learning is not allowed.
pub async fn get(h: &UnitHandle, dir: &Path, allow_learn: bool) -> Result<Option<Setup>> {
    if let Some(s) = cached(h, dir).await? {
        return Ok(Some(s));
    }
    if allow_learn {
        return learn(h, dir).await.map(Some);
    }
    Ok(None)
}

async fn read_everything(h: &UnitHandle) -> Result<()> {
    let mut rx = h.subscribe();
    h.read_all(false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(Event::SyncComplete)) => return Ok(()),
            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(_)) => return Err(Error::Closed),
            Err(_) => return Err(Error::Timeout),
        }
    }
}
