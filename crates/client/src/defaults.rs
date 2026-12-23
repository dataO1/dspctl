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

/// Cached defaults of a model without a unit (offline editing): the cache
/// file of the highest firmware build learned for this skin id, with that
/// build. `None` when no unit of this model was ever learned. Never falls
/// back to the generic model defaults.
pub fn cached_offline(dir: &Path, model: &Model) -> Option<(i64, Setup)> {
    let prefix = format!("{}-build", skin_id(model));
    let mut builds: Vec<(i64, PathBuf)> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            let build = name.strip_prefix(&prefix)?.strip_suffix(".toml")?;
            Some((build.parse().ok()?, p))
        })
        .collect();
    builds.sort_by_key(|(b, _)| std::cmp::Reverse(*b));
    builds.into_iter().find_map(|(b, p)| {
        let setup = Setup::from_toml(&std::fs::read_to_string(p).ok()?).ok()?;
        (!setup.values.is_empty()).then_some((b, setup))
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_proto::model::SBD44_D4;

    #[test]
    fn offline_lookup_picks_the_highest_build_of_the_model() {
        let dir = std::env::temp_dir().join(format!("dspctl-defaults-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(cached_offline(&dir, &SBD44_D4).is_none());
        std::fs::create_dir_all(&dir).unwrap();
        assert!(cached_offline(&dir, &SBD44_D4).is_none());
        let m = &SBD44_D4;
        let file = |gain: f64| format!("[in1]\ngain = {gain:.1}\n");
        std::fs::write(cache_file(&dir, m, 100), file(-1.0)).unwrap();
        std::fs::write(cache_file(&dir, m, 51023), file(-2.0)).unwrap();
        std::fs::write(dir.join("1_2_3-build99999.toml"), file(-3.0)).unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        let (build, s) = cached_offline(&dir, m).unwrap();
        assert_eq!(build, 51023);
        assert_eq!(
            s.values.get("in1.gain"),
            Some(&dspctl_proto::setup::EngValue::Number(-2.0))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
