//! The preset folder and the unit's preset slots as one library.
//!
//! Every preset file names the unit slot it belongs to (`[meta] slot = N`).
//! The folder is the source of truth: saving a file stores it into its slot
//! when a unit is connected (apply, store, recall, verify), and nothing is
//! written to a unit without an explicit action.
//!
//! The protocol has no way to read a stored preset's parameters without
//! recalling it (the vendor's own "backup all presets" recalls every slot,
//! docs/device-model.md 7.4; reading flash needs firmware-update mode, which
//! dspctl never enters). So the unit side is tracked with a local **ledger**
//! per unit (MAC): for every slot this app stored and verified, the content
//! hash and name of what was stored. A slot's status comes from the ledger
//! and the unit's preset name list; a slot whose name changed, or that the
//! ledger does not know, is `Unknown` until "Verify slot" (recall + diff,
//! then back to the previously active slot) resolves it.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use dspctl_client::session::{PRESET_NUMBER, STARTUP_PRESET};
use dspctl_client::sync::{self, StoreReport, Verify, slot_name_key};
use dspctl_client::{UnitHandle, defaults};
use dspctl_proto::Key;
use dspctl_proto::model::{self, Model};
use dspctl_proto::setup::{Setup, skin_id};
use dspctl_proto::value::Value;
use serde::{Deserialize, Serialize};

use crate::{backup, preset};

/// What this app last stored into one slot and verified.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlotRecord {
    /// [`content_hash`] of the file stored.
    pub hash: String,
    /// The slot name the unit got (and reported) at that time.
    pub name: String,
    /// File name it came from.
    #[serde(default)]
    pub file: Option<String>,
    /// UTC time of the verification.
    #[serde(default)]
    pub at: String,
    /// Stored without the check (no recall): confirmed on the slot's next
    /// load. The base copy is not updated until then.
    #[serde(default)]
    pub unverified: bool,
}

/// Ledger of one unit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UnitLedger {
    /// Skin id of the unit.
    #[serde(default)]
    pub model: String,
    /// Read-only (factory) slots 1..=N, as last read.
    #[serde(default)]
    pub readonly_presets: u8,
    #[serde(default)]
    pub slots: BTreeMap<u8, SlotRecord>,
}

/// Sync ledger of every unit this app stored presets to, by MAC.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub units: BTreeMap<String, UnitLedger>,
    /// MAC of the unit seen last (offline status is shown against it).
    #[serde(default)]
    pub last_unit: Option<String>,
}

/// Ledger file: next to the learned-defaults cache
/// (`$DSPCTL_DATA_DIR/ledger.json`, else `<data dir>/dspctl/ledger.json`).
pub fn ledger_path() -> PathBuf {
    let d = defaults::cache_dir();
    d.parent()
        .map(Path::to_path_buf)
        .unwrap_or(d)
        .join("ledger.json")
}

/// The copy of `slot` as this device last synced it (the merge base), next
/// to the ledger: `bases/<mac>/<slot>.toml`.
fn base_path(ledger: &Path, mac: &str, slot: u8) -> PathBuf {
    let dir = ledger.parent().map(Path::to_path_buf).unwrap_or_default();
    dir.join("bases")
        .join(mac.replace(':', "-"))
        .join(format!("{slot}.toml"))
}

pub fn save_base(ledger: &Path, mac: &str, slot: u8, setup: &Setup, model: &Model) {
    let p = base_path(ledger, mac, slot);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(p, preset::without_session(setup).to_toml(model));
}

pub fn load_base(ledger: &Path, mac: &str, slot: u8) -> Option<Setup> {
    let t = std::fs::read_to_string(base_path(ledger, mac, slot)).ok()?;
    Setup::from_toml(&t).ok()
}

impl Ledger {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(tmp, path)
    }

    pub fn unit(&self, mac: &str) -> Option<&UnitLedger> {
        self.units.get(mac)
    }

    /// Ledger of the last unit seen, for offline status.
    pub fn last(&self) -> Option<&UnitLedger> {
        self.last_unit.as_deref().and_then(|m| self.units.get(m))
    }

    /// Remember a unit (model, read-only slot count) as the last one seen.
    pub fn touch(&mut self, mac: &str, model: &Model, readonly_presets: u8) {
        let u = self.units.entry(mac.to_string()).or_default();
        u.model = skin_id(model);
        u.readonly_presets = readonly_presets;
        self.last_unit = Some(mac.to_string());
    }

    /// A verified store (or verify) of `slot`.
    pub fn record(&mut self, mac: &str, slot: u8, rec: SlotRecord) {
        self.units
            .entry(mac.to_string())
            .or_default()
            .slots
            .insert(slot, rec);
    }

    /// The slot's content is not known any more.
    pub fn forget(&mut self, mac: &str, slot: u8) {
        if let Some(u) = self.units.get_mut(mac) {
            u.slots.remove(&slot);
        }
    }
}

/// Content hash of a preset file: FNV-1a 64 over its canonical rendering
/// ([`Setup::to_toml`]), so formatting and comments do not matter but every
/// value, the name, the slot and the mode do.
pub fn content_hash(setup: &Setup, model: &Model) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in preset::without_session(setup).to_toml(model).bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// One `.toml` file in the preset folder.
#[derive(Debug, Clone)]
pub struct PresetFile {
    pub path: PathBuf,
    /// File name.
    pub name: String,
    pub setup: Option<Setup>,
    /// Model named by the file (None: unknown or not named).
    pub model: Option<&'static Model>,
    /// Why it cannot be used (parse error, unknown model).
    pub error: Option<String>,
}

impl PresetFile {
    pub fn read(path: &Path) -> Self {
        let name = path
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_default();
        let parsed = std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|t| Setup::from_toml(&t));
        match parsed {
            Ok(s) => {
                let (model, error) = match preset::model_of(&s) {
                    Ok(m) => (Some(m), None),
                    Err(e) => (None, Some(e.to_string())),
                };
                PresetFile {
                    path: path.to_path_buf(),
                    name,
                    setup: Some(s),
                    model,
                    error,
                }
            }
            Err(e) => PresetFile {
                path: path.to_path_buf(),
                name,
                setup: None,
                model: None,
                error: Some(format!("not a valid setup file: {e}")),
            },
        }
    }

    pub fn slot(&self) -> Option<u8> {
        self.setup.as_ref().and_then(|s| s.slot)
    }

    /// "ALLDSP SBD44 + D4 (1_10_51) · slot 7"
    pub fn describe(&self) -> String {
        match (&self.error, self.model, self.setup.as_ref()) {
            (Some(e), _, _) => e.clone(),
            (None, Some(m), Some(s)) => format!(
                "{} ({}) · {}",
                m.name,
                skin_id(m),
                s.slot
                    .map(|n| format!("slot {n}"))
                    .unwrap_or_else(|| "no slot".into())
            ),
            _ => String::new(),
        }
    }
}

/// Every `.toml` file in `dir`, by file name.
pub fn scan(dir: &Path) -> Vec<PresetFile> {
    let mut paths = backup::list(dir);
    paths.sort();
    paths.iter().map(|p| PresetFile::read(p)).collect()
}

/// Status of one slot: the folder vs the unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotStatus {
    /// The unit holds what the file says (verified by this app, name
    /// unchanged since).
    InSync,
    /// The file changed since it was last stored (or was never stored).
    Pending,
    /// A named user slot on the unit without a file.
    UnitOnly,
    /// A file for a slot that is empty on the unit.
    FileOnly,
    /// The unit's slot holds something the ledger cannot vouch for.
    Unknown,
    /// A read-only factory slot: never written; a file there is an export.
    Factory,
    /// More than one file claims the slot: nothing can be synced for it.
    Duplicate,
}

impl SlotStatus {
    pub fn label(self) -> &'static str {
        match self {
            SlotStatus::InSync => "in sync",
            SlotStatus::Pending => "pending",
            SlotStatus::UnitOnly => "unit only",
            SlotStatus::FileOnly => "file only",
            SlotStatus::Unknown => "unknown",
            SlotStatus::Factory => "factory (read-only)",
            SlotStatus::Duplicate => "duplicate slot",
        }
    }
}

/// The unit's side: slot names (named slots only) and read-only count.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnitView {
    pub names: BTreeMap<u8, String>,
    pub readonly: u8,
}

/// Empty-slot names as the unit reports them.
pub fn is_empty_name(name: &str) -> bool {
    let n = name.trim();
    n.is_empty() || n.eq_ignore_ascii_case("empty") || n.eq_ignore_ascii_case("empty preset")
}

impl UnitView {
    /// From a unit's values (preset names `(9,16,n,0)` and STARTUP_PRESET).
    pub fn from_values(model: &Model, get: impl Fn(&Key) -> Option<Value>) -> Self {
        let names = (1..=model.presets)
            .filter_map(|n| {
                let name = get(&slot_name_key(n))?;
                let name = name.as_str()?.trim().to_string();
                (!is_empty_name(&name)).then_some((n, name))
            })
            .collect();
        let readonly = get(&STARTUP_PRESET)
            .and_then(|v| v.as_int())
            .map(sync::readonly_presets)
            .unwrap_or(0);
        UnitView { names, readonly }
    }
}

/// One row of the library: a slot with its file(s) and the unit's name.
#[derive(Debug, Clone, PartialEq)]
pub struct SlotRow {
    pub slot: u8,
    /// Indexes into the scanned files.
    pub files: Vec<usize>,
    pub unit_name: Option<String>,
    pub status: SlotStatus,
}

/// Slot status for `model`'s files against a unit (`None`: offline, status
/// against the ledger of the last unit only). Rows are by slot; slots with
/// neither a file nor a unit name are left out.
pub fn status(
    files: &[PresetFile],
    model: &Model,
    unit: Option<&UnitView>,
    ledger: Option<&UnitLedger>,
) -> Vec<SlotRow> {
    let mut by_slot: BTreeMap<u8, Vec<usize>> = BTreeMap::new();
    for (i, f) in files.iter().enumerate() {
        if let (Some(m), Some(n)) = (f.model, f.slot())
            && std::ptr::eq(m, model)
            && f.error.is_none()
        {
            by_slot.entry(n).or_default().push(i);
        }
    }
    let readonly = unit
        .map(|u| u.readonly)
        .or(ledger.map(|l| l.readonly_presets))
        .unwrap_or(0);
    let mut slots: Vec<u8> = by_slot.keys().copied().collect();
    if let Some(u) = unit {
        slots.extend(u.names.keys().copied());
    }
    slots.sort();
    slots.dedup();
    let mut rows = Vec::new();
    for n in slots {
        let fs = by_slot.get(&n).cloned().unwrap_or_default();
        let unit_name = unit.and_then(|u| u.names.get(&n).cloned());
        let rec = ledger.and_then(|l| l.slots.get(&n));
        let file_hash = |i: usize| {
            files[i]
                .setup
                .as_ref()
                .map(|s| content_hash(s, model))
                .unwrap_or_default()
        };
        let status = if fs.len() > 1 {
            SlotStatus::Duplicate
        } else if n <= readonly {
            SlotStatus::Factory
        } else {
            match (fs.first().copied(), unit, &unit_name) {
                (Some(i), Some(_), None) => {
                    let _ = i;
                    SlotStatus::FileOnly
                }
                (Some(i), Some(_), Some(name)) => match rec {
                    Some(r) if r.name.trim() == name.trim() => {
                        if r.hash == file_hash(i) {
                            SlotStatus::InSync
                        } else {
                            SlotStatus::Pending
                        }
                    }
                    _ => SlotStatus::Unknown,
                },
                // Offline: only the ledger.
                (Some(i), None, _) => match rec {
                    Some(r) if r.hash == file_hash(i) => SlotStatus::InSync,
                    _ => SlotStatus::Pending,
                },
                (None, _, Some(_)) => SlotStatus::UnitOnly,
                (None, _, None) => continue,
            }
        };
        rows.push(SlotRow {
            slot: n,
            files: fs,
            unit_name,
            status,
        });
    }
    rows
}

/// What the preset section in the menu shows. Built from the open file and
/// the slot rows only, so it is the same with or without a unit (only the
/// slot status text and the unit actions follow the connection).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Section {
    pub open: bool,
    pub name: String,
    /// "1_10_51 · slot 7 · pending"
    pub sub: String,
    pub dirty: bool,
    /// Save / Save as / Close.
    pub can_save: bool,
    /// Send to unit / Sync…
    pub unit_actions: bool,
}

pub fn section(draft: Option<&preset::Draft>, rows: &[SlotRow], connected: bool) -> Section {
    let Some(d) = draft else {
        return Section::default();
    };
    let slot = match d.setup.slot {
        Some(n) => match rows.iter().find(|r| r.slot == n) {
            Some(r) => format!("slot {n} · {}", r.status.label()),
            None => format!("slot {n}"),
        },
        None => "no slot".into(),
    };
    Section {
        open: true,
        name: d.file_name(),
        sub: format!("{} · {slot}", skin_id(d.model)),
        dirty: d.is_dirty(),
        can_save: true,
        unit_actions: connected,
    }
}

/// Files claiming the same slot (same model): `(slot, file names)`.
pub fn duplicates(files: &[PresetFile]) -> Vec<(u8, Vec<String>)> {
    let mut m: BTreeMap<(String, u8), Vec<String>> = BTreeMap::new();
    for f in files {
        if let (Some(md), Some(n)) = (f.model, f.slot()) {
            m.entry((skin_id(md), n)).or_default().push(f.name.clone());
        }
    }
    m.into_iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|((_, n), v)| (n, v))
        .collect()
}

/// What "Sync all to unit" does: every pending or file-only slot, in slot
/// order; `overwrite` lists the named slots that will be replaced (shown
/// in the confirmation); `skipped` the slots it leaves alone and why.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncAllPlan {
    /// (slot, file index)
    pub push: Vec<(u8, usize)>,
    /// (slot, the unit's current name)
    pub overwrite: Vec<(u8, String)>,
    pub skipped: Vec<(u8, SlotStatus)>,
}

pub fn sync_all_plan(rows: &[SlotRow]) -> SyncAllPlan {
    let mut p = SyncAllPlan::default();
    let mut rows: Vec<&SlotRow> = rows.iter().collect();
    rows.sort_by_key(|r| r.slot);
    for r in rows {
        match r.status {
            SlotStatus::Pending | SlotStatus::FileOnly => {
                p.push.push((r.slot, r.files[0]));
                if let Some(n) = &r.unit_name {
                    p.overwrite.push((r.slot, n.clone()));
                }
            }
            SlotStatus::Unknown | SlotStatus::Duplicate => p.skipped.push((r.slot, r.status)),
            _ => {}
        }
    }
    p
}

/// A unit's identity for the ledger.
#[derive(Debug, Clone)]
pub struct UnitId {
    pub mac: String,
    pub model: &'static Model,
}

/// Store one file into its slot (verified) and record the outcome in the
/// ledger: a verified store is remembered, anything else forgets the slot.
#[allow(clippy::too_many_arguments)]
pub async fn push(
    h: UnitHandle,
    setup: Setup,
    file_model: &'static Model,
    file_name: String,
    slot: u8,
    defaults_dir: PathBuf,
    ledger: PathBuf,
    read_only: bool,
) -> Result<StoreReport, String> {
    let name = preset_name(&setup, &file_name);
    let mac = h.announcement().mac.clone();
    let r = preset::save_to_slot(
        h.clone(),
        setup.clone(),
        file_model,
        defaults_dir,
        read_only,
        slot,
        name.clone(),
    )
    .await;
    let mut l = Ledger::load(&ledger);
    let ro = h
        .state()
        .int(&STARTUP_PRESET)
        .map(sync::readonly_presets)
        .unwrap_or(0);
    l.touch(&mac, file_model, ro);
    match &r {
        Ok(rep) if rep.ok() => {
            let reported = h
                .state()
                .text(&slot_name_key(slot))
                .map(|s| s.trim().to_string())
                .unwrap_or(name);
            save_base(&ledger, &mac, slot, &setup, file_model);
            l.record(
                &mac,
                slot,
                SlotRecord {
                    hash: content_hash(&setup, file_model),
                    name: reported,
                    file: Some(file_name),
                    at: backup::utc_now(),
                    unverified: false,
                },
            );
        }
        Ok(_) => l.forget(&mac, slot),
        // Refused before anything was written: the slot is unchanged.
        Err(e) if e.contains("Nothing was sent") => {}
        Err(_) => l.forget(&mac, slot),
    }
    l.save(&ledger)
        .map_err(|e| format!("Cannot write the sync ledger {}: {e}", ledger.display()))?;
    r
}

/// Silent Save: store the preset into its slot without the recall check
/// (no audio change). The ledger records it as unverified; the base copy
/// stays until the slot's next load confirms it.
#[allow(clippy::too_many_arguments)]
pub async fn push_silent(
    h: UnitHandle,
    setup: Setup,
    file_model: &'static Model,
    file_name: String,
    slot: u8,
    defaults_dir: PathBuf,
    ledger: PathBuf,
    read_only: bool,
) -> Result<(), String> {
    let name = preset_name(&setup, &file_name);
    let mac = h.announcement().mac.clone();
    let r = preset::store_live(
        h.clone(),
        setup.clone(),
        file_model,
        defaults_dir,
        read_only,
        slot,
        name.clone(),
    )
    .await;
    let mut l = Ledger::load(&ledger);
    match &r {
        Ok(()) => {
            let reported = h
                .state()
                .text(&slot_name_key(slot))
                .map(|s| s.trim().to_string())
                .unwrap_or(name);
            l.record(
                &mac,
                slot,
                SlotRecord {
                    hash: content_hash(&setup, file_model),
                    name: reported,
                    file: Some(file_name),
                    at: backup::utc_now(),
                    unverified: true,
                },
            );
        }
        Err(e) if e.contains("Nothing was sent") => {}
        Err(_) => l.forget(&mac, slot),
    }
    l.save(&ledger)
        .map_err(|e| format!("Cannot write the sync ledger {}: {e}", ledger.display()))?;
    r
}

/// One preset the connect-time sync stores.
#[derive(Debug, Clone)]
pub struct SyncJob {
    pub slot: u8,
    pub setup: Setup,
    pub model: &'static Model,
    pub file_name: String,
    /// The unit has a preset in the slot (load it and merge).
    pub on_unit: bool,
}

/// Outcome of one job: the merged preset (write it to the file when it
/// differs) and the values where both sides changed (the amp won).
#[derive(Debug, Clone)]
pub struct SyncDone {
    pub slot: u8,
    pub file_name: String,
    pub merged: Setup,
    pub conflicts: Vec<String>,
    pub result: Result<(), String>,
}

/// Connect-time sync of presets changed on this device: the unit goes to
/// standby (outputs off, like the vendor's preset backup), each slot is
/// loaded, merged with the file against the last synced copy, stored and
/// checked, then `return_to` is loaded and the unit wakes again (only if
/// it was awake before).
pub async fn sync_slots(
    h: UnitHandle,
    jobs: Vec<SyncJob>,
    return_to: Option<u8>,
    defaults_dir: PathBuf,
    ledger: PathBuf,
    read_only: bool,
) -> Result<Vec<SyncDone>, String> {
    if read_only || h.is_read_only() {
        return Err("The unit is connected read-only.".into());
    }
    let mac = h.announcement().mac.clone();
    sync::read_keys(&h, &[dspctl_client::session::HW_STATUS])
        .await
        .map_err(|e| format!("Reading the unit failed: {e}"))?;
    let was_standby = h
        .state()
        .int(&dspctl_client::session::HW_STATUS)
        .is_some_and(|v| v as u32 & dspctl_proto::model::status::STANDBY != 0);
    if !was_standby {
        h.command(dspctl_proto::key::command::GOTO_STANDBY)
            .await
            .map_err(|e| format!("Standby failed: {e}. Nothing was synced."))?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let mut done = Vec::new();
    for j in jobs {
        let mut merged = j.setup.clone();
        let mut conflicts = Vec::new();
        if j.on_unit {
            let loaded = async {
                sync::load_checked(&h, j.slot)
                    .await
                    .map_err(|e| e.to_string())?;
                sync::full_read(&h, false).await.map_err(|e| e.to_string())
            }
            .await;
            if let Err(e) = loaded {
                done.push(SyncDone {
                    slot: j.slot,
                    file_name: j.file_name,
                    merged,
                    conflicts,
                    result: Err(format!("Loading preset {} failed: {e}", j.slot)),
                });
                continue;
            }
            let amp = preset::from_unit(&h, j.setup.name.clone(), Some(j.slot));
            if let Ok(Some(d)) = defaults::cached(&h, &defaults_dir).await {
                let base = load_base(&ledger, &mac, j.slot);
                let m = preset::merge3(j.model, &d, base.as_ref(), &j.setup, &amp);
                merged = m.setup;
                conflicts = m.conflicts;
            }
        }
        let r = push(
            h.clone(),
            merged.clone(),
            j.model,
            j.file_name.clone(),
            j.slot,
            defaults_dir.clone(),
            ledger.clone(),
            false,
        )
        .await
        .and_then(|rep| {
            if rep.ok() {
                Ok(())
            } else {
                Err(format!(
                    "Preset {} stored but not verified: {}",
                    j.slot,
                    rep.verify.summary()
                ))
            }
        });
        done.push(SyncDone {
            slot: j.slot,
            file_name: j.file_name,
            merged,
            conflicts,
            result: r,
        });
    }
    if let Some(n) = return_to {
        let _ = sync::load_checked(&h, n).await;
    }
    // The caller opens the active slot from this state.
    let _ = sync::full_read(&h, false).await;
    if !was_standby {
        let _ = h.command(dspctl_proto::key::command::EXIT_STANDBY).await;
    }
    Ok(done)
}

/// Preset name stored into a slot: `[meta] name`, else the file stem.
pub fn preset_name(setup: &Setup, file_name: &str) -> String {
    let n = setup
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| file_name.trim_end_matches(".toml").to_string());
    preset::clean_name(&n)
}

/// Result of [`sync_all`]: per slot, the store report or the error.
pub type SyncAllResult = Vec<(u8, Result<StoreReport, String>)>;

/// Sync all: back up the unit's live state, store every planned file into
/// its slot (verified, in slot order), then recall the slot that was active
/// before. `items`: (slot, setup, file name).
#[allow(clippy::too_many_arguments)]
pub async fn sync_all(
    h: UnitHandle,
    items: Vec<(u8, Setup, String)>,
    file_model: &'static Model,
    defaults_dir: PathBuf,
    backup_dir: PathBuf,
    ledger: PathBuf,
    read_only: bool,
) -> Result<(PathBuf, SyncAllResult), String> {
    let backup = backup_live(&h, &backup_dir).await?;
    let prev = active_slot(&h);
    let mut out = Vec::new();
    for (slot, setup, file) in items {
        let r = push(
            h.clone(),
            setup,
            file_model,
            file,
            slot,
            defaults_dir.clone(),
            ledger.clone(),
            read_only,
        )
        .await;
        out.push((slot, r));
    }
    restore_slot(&h, prev).await;
    Ok((backup, out))
}

/// Read the unit and write its live state as a backup file.
pub async fn backup_live(h: &UnitHandle, backup_dir: &Path) -> Result<PathBuf, String> {
    sync::full_read(h, true)
        .await
        .map_err(|e| format!("Reading the unit failed: {e}. Nothing was written."))?;
    let st = h.state();
    let values: HashMap<Key, Value> = st.values.iter().map(|(k, v)| (*k, v.clone())).collect();
    let name = st
        .text(&dspctl_client::session::UNIT_NAME)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unit".into());
    let (text, _) = backup::export(h.model(), &values, &format!("{name} before sync"));
    let file = backup_dir.join(backup::file_name(&format!("{name}-before-sync")));
    std::fs::create_dir_all(backup_dir)
        .and_then(|_| std::fs::write(&file, text))
        .map_err(|e| {
            format!(
                "Cannot write the backup {}: {e}. Nothing was written.",
                file.display()
            )
        })?;
    Ok(file)
}

fn active_slot(h: &UnitHandle) -> Option<u8> {
    h.state()
        .int(&PRESET_NUMBER)
        .filter(|n| (1..=i64::from(h.model().presets)).contains(n))
        .map(|n| n as u8)
}

/// Recall the slot that was active before (if it holds a preset).
async fn restore_slot(h: &UnitHandle, prev: Option<u8>) {
    if let Some(p) = prev {
        let named = h
            .state()
            .text(&slot_name_key(p))
            .is_some_and(|n| !is_empty_name(n));
        if named && sync::load_checked(h, p).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = sync::full_read(h, false).await;
        }
    }
}

/// Recall `slot` and read everything: the only way to see a stored preset.
async fn load_slot(h: &UnitHandle, slot: u8) -> Result<(), String> {
    if h.is_read_only() {
        return Err("The unit is connected read-only.".into());
    }
    sync::load_checked(h, slot)
        .await
        .map_err(|e| format!("Recalling preset {slot} failed: {e}"))?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    sync::full_read(h, false)
        .await
        .map_err(|e| format!("Reading preset {slot} failed: {e}"))
}

/// Record that `slot` holds `setup` (verified by the caller against the
/// unit's live state right after recalling the slot).
pub fn record_verified(
    h: &UnitHandle,
    setup: &Setup,
    file_model: &'static Model,
    file_name: String,
    slot: u8,
    ledger: &Path,
) {
    let name = h
        .state()
        .text(&slot_name_key(slot))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    save_base(ledger, &h.announcement().mac, slot, setup, file_model);
    let mut l = Ledger::load(ledger);
    l.record(
        &h.announcement().mac,
        slot,
        SlotRecord {
            hash: content_hash(setup, file_model),
            name,
            file: Some(file_name),
            at: backup::utc_now(),
            unverified: false,
        },
    );
    let _ = l.save(ledger);
}

/// Verify slot: recall it (the audio changes), compare with the file, record
/// the result in the ledger, then recall the slot that was active before.
pub async fn verify_slot(
    h: UnitHandle,
    setup: Setup,
    file_model: &'static Model,
    file_name: String,
    slot: u8,
    defaults_dir: PathBuf,
    ledger: PathBuf,
) -> Result<Verify, String> {
    if !preset::models_match(&setup, file_model, h.announcement().skin) {
        return Err("The file is for another model than this unit.".into());
    }
    let prev = active_slot(&h);
    load_slot(&h, slot).await?;
    let d = defaults::cached(&h, &defaults_dir)
        .await
        .map_err(|e| e.to_string())?;
    if d.is_none() && !setup.partial {
        restore_slot(&h, prev).await;
        return Err("This unit's defaults are not learned; cannot verify a complete file.".into());
    }
    let mut plan = sync::plan(&setup, file_model, d.as_ref());
    preset::slot_writes(&mut plan.writes);
    let v = sync::verify(&h, &plan.writes, true)
        .await
        .map_err(|e| format!("Verifying preset {slot} failed: {e}"));
    let name = h
        .state()
        .text(&slot_name_key(slot))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let mac = h.announcement().mac.clone();
    let mut l = Ledger::load(&ledger);
    if matches!(&v, Ok(v) if v.ok()) {
        save_base(&ledger, &mac, slot, &setup, file_model);
    }
    match &v {
        Ok(v) if v.ok() => l.record(
            &mac,
            slot,
            SlotRecord {
                hash: content_hash(&setup, file_model),
                name,
                file: Some(file_name),
                at: backup::utc_now(),
                unverified: false,
            },
        ),
        _ => l.forget(&mac, slot),
    }
    let _ = l.save(&ledger);
    restore_slot(&h, prev).await;
    v
}

/// Pull slot: recall it (the audio changes), write it as a preset file
/// (into `existing`, else a new file in `dir`), record it in the ledger,
/// then recall the slot that was active before. Returns the file written.
pub async fn pull_slot(
    h: UnitHandle,
    slot: u8,
    dir: PathBuf,
    existing: Option<PathBuf>,
    ledger: PathBuf,
) -> Result<PathBuf, String> {
    let prev = active_slot(&h);
    load_slot(&h, slot).await?;
    let st = h.state();
    let name = st
        .text(&slot_name_key(slot))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let mut s = Setup::from_values(h.model(), &st.values, Some(name.clone()));
    s.values.retain(|p, _| !p.starts_with("unit."));
    s.slot = Some(slot);
    let path = existing.unwrap_or_else(|| new_file_path(&dir, slot, &name));
    let written = std::fs::create_dir_all(&dir)
        .and_then(|_| std::fs::write(&path, s.to_toml(h.model())))
        .map_err(|e| format!("Cannot write {}: {e}", path.display()));
    if written.is_ok() {
        let mac = h.announcement().mac.clone();
        save_base(&ledger, &mac, slot, &s, h.model());
        let mut l = Ledger::load(&ledger);
        l.record(
            &mac,
            slot,
            SlotRecord {
                hash: content_hash(&s, h.model()),
                name,
                file: path.file_name().map(|f| f.to_string_lossy().to_string()),
                at: backup::utc_now(),
                unverified: false,
            },
        );
        let _ = l.save(&ledger);
    }
    restore_slot(&h, prev).await;
    written.map(|_| path)
}

/// A free file name for a pulled slot: `<name>-slotN.toml`.
pub fn new_file_path(dir: &Path, slot: u8, name: &str) -> PathBuf {
    let stem: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stem = stem.trim_matches('_');
    let stem = if stem.is_empty() { "preset" } else { stem };
    let mut p = dir.join(format!("{stem}-slot{slot}.toml"));
    let mut i = 2;
    while p.exists() {
        p = dir.join(format!("{stem}-slot{slot}-{i}.toml"));
        i += 1;
    }
    p
}

/// Model for a library: the unit's, else the last unit's, else the only
/// supported one with files.
pub fn library_model(unit: Option<&'static Model>, ledger: &Ledger) -> Option<&'static Model> {
    unit.or_else(|| ledger.last().and_then(|l| model::by_skin_id(&l.model)))
        .or_else(|| (model::MODELS.len() == 1).then(|| model::MODELS[0]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_proto::model::SBD44_D4;

    fn file(name: &str, text: &str) -> PresetFile {
        let s = Setup::from_toml(text).unwrap();
        let model = preset::model_of(&s).ok();
        PresetFile {
            path: PathBuf::from(name),
            name: name.into(),
            setup: Some(s),
            model,
            error: None,
        }
    }

    fn preset_text(slot: u8, gain: f64) -> String {
        format!(
            "[meta]\nname = \"P{slot}\"\nmodel = {:?}\nslot = {slot}\n[in1]\ngain = {gain:.1}\n",
            skin_id(&SBD44_D4)
        )
    }

    fn rec(f: &PresetFile, name: &str) -> SlotRecord {
        SlotRecord {
            hash: content_hash(f.setup.as_ref().unwrap(), &SBD44_D4),
            name: name.into(),
            file: Some(f.name.clone()),
            at: String::new(),
            unverified: false,
        }
    }

    /// One slot in each status.
    #[test]
    fn status_covers_every_case() {
        let files = vec![
            file("insync.toml", &preset_text(10, -1.0)),
            file("pending.toml", &preset_text(11, -2.0)),
            file("fileonly.toml", &preset_text(12, -3.0)),
            file("unknown.toml", &preset_text(13, -4.0)),
            file("renamed.toml", &preset_text(14, -5.0)),
            file("factory.toml", &preset_text(2, 0.0)),
            file("dup-a.toml", &preset_text(15, 0.0)),
            file("dup-b.toml", &preset_text(15, -1.0)),
            file("noslot.toml", "[meta]\nname = \"x\"\n"),
        ];
        let mut ledger = UnitLedger {
            model: skin_id(&SBD44_D4),
            readonly_presets: 5,
            ..Default::default()
        };
        ledger.slots.insert(10, rec(&files[0], "P10"));
        let mut old = rec(&files[1], "P11");
        old.hash = "0000".into();
        ledger.slots.insert(11, old);
        ledger.slots.insert(14, rec(&files[4], "P14"));
        let unit = UnitView {
            names: [
                (1, "Factory Default"),
                (2, "Preset 2"),
                (10, "P10"),
                (11, "P11"),
                (13, "Someone"),
                (14, "Renamed"),
                (15, "P15"),
                (20, "Live set"),
            ]
            .into_iter()
            .map(|(n, s)| (n, s.to_string()))
            .collect(),
            readonly: 5,
        };
        let rows = status(&files, &SBD44_D4, Some(&unit), Some(&ledger));
        let st = |n: u8| rows.iter().find(|r| r.slot == n).map(|r| r.status);
        assert_eq!(st(10), Some(SlotStatus::InSync));
        assert_eq!(st(11), Some(SlotStatus::Pending));
        assert_eq!(st(12), Some(SlotStatus::FileOnly));
        assert_eq!(st(13), Some(SlotStatus::Unknown), "not in the ledger");
        assert_eq!(
            st(14),
            Some(SlotStatus::Unknown),
            "name changed on the unit"
        );
        assert_eq!(st(2), Some(SlotStatus::Factory));
        assert_eq!(
            st(1),
            Some(SlotStatus::Factory),
            "factory slot without a file"
        );
        assert_eq!(st(15), Some(SlotStatus::Duplicate));
        assert_eq!(st(20), Some(SlotStatus::UnitOnly));
        assert_eq!(st(30), None);
        assert!(rows.windows(2).all(|w| w[0].slot < w[1].slot));
        // Offline: the last unit's ledger only.
        let off = status(&files, &SBD44_D4, None, Some(&ledger));
        let st = |n: u8| off.iter().find(|r| r.slot == n).map(|r| r.status);
        assert_eq!(st(10), Some(SlotStatus::InSync));
        assert_eq!(st(11), Some(SlotStatus::Pending));
        assert_eq!(st(12), Some(SlotStatus::Pending));
        assert_eq!(st(20), None);
    }

    #[test]
    fn preset_section_does_not_depend_on_a_connection() {
        let learned = {
            let mut d = Setup::defaults(&SBD44_D4);
            d.values.retain(|p, _| !p.starts_with("unit."));
            d
        };
        let s = Setup::from_toml(&preset_text(7, -1.0)).unwrap();
        let mut d = preset::Draft::new(
            Some(PathBuf::from("/p/tilt.toml")),
            s,
            &SBD44_D4,
            learned,
            None,
        );
        d.edit(
            Key::new(
                dspctl_proto::key::StructId::GAIN,
                dspctl_proto::key::MemberId::GAIN,
                0,
                0,
            ),
            Value::Int(-300),
        )
        .unwrap();
        let files = vec![file("tilt.toml", &preset_text(7, -1.0))];
        let offline = status(&files, &SBD44_D4, None, None);
        let unit = UnitView::default();
        let online = status(&files, &SBD44_D4, Some(&unit), None);
        let a = section(Some(&d), &offline, false);
        let b = section(Some(&d), &online, true);
        assert!(a.open && b.open && a.dirty && b.dirty && a.can_save && b.can_save);
        assert_eq!(a.name, "tilt.toml");
        assert_eq!(a.name, b.name);
        assert_eq!(a.sub, format!("{} · slot 7 · pending", skin_id(&SBD44_D4)));
        assert_eq!(
            b.sub,
            format!("{} · slot 7 · file only", skin_id(&SBD44_D4))
        );
        assert!(!a.unit_actions && b.unit_actions);
        assert_eq!(section(None, &online, true), Section::default());
    }

    #[test]
    fn sync_all_plan_orders_and_lists_overwrites() {
        let mk = |slot, status, name: Option<&str>| SlotRow {
            slot,
            files: vec![slot as usize],
            unit_name: name.map(str::to_string),
            status,
        };
        let rows = vec![
            mk(30, SlotStatus::FileOnly, None),
            mk(12, SlotStatus::Pending, Some("Old 12")),
            mk(3, SlotStatus::Factory, Some("F")),
            mk(9, SlotStatus::InSync, Some("In")),
            mk(14, SlotStatus::Unknown, Some("Who")),
            mk(15, SlotStatus::Duplicate, None),
            mk(20, SlotStatus::UnitOnly, Some("U")),
            mk(7, SlotStatus::Pending, Some("Old 7")),
        ];
        let p = sync_all_plan(&rows);
        assert_eq!(p.push, vec![(7, 7), (12, 12), (30, 30)]);
        assert_eq!(
            p.overwrite,
            vec![(7, "Old 7".to_string()), (12, "Old 12".to_string())]
        );
        assert_eq!(
            p.skipped,
            vec![(14, SlotStatus::Unknown), (15, SlotStatus::Duplicate)]
        );
    }

    #[test]
    fn duplicate_slots_are_reported() {
        let files = vec![
            file("a.toml", &preset_text(7, 0.0)),
            file("b.toml", &preset_text(7, -1.0)),
            file("c.toml", &preset_text(8, 0.0)),
        ];
        assert_eq!(
            duplicates(&files),
            vec![(7, vec!["a.toml".to_string(), "b.toml".to_string()])]
        );
    }

    #[test]
    fn hash_ignores_formatting_but_not_content() {
        let a = Setup::from_toml(&preset_text(7, -1.0)).unwrap();
        let b = Setup::from_toml(&format!("# comment\n{}\n\n", preset_text(7, -1.0))).unwrap();
        let c = Setup::from_toml(&preset_text(7, -2.0)).unwrap();
        let d = Setup::from_toml(&preset_text(8, -1.0)).unwrap();
        assert_eq!(content_hash(&a, &SBD44_D4), content_hash(&b, &SBD44_D4));
        assert_ne!(content_hash(&a, &SBD44_D4), content_hash(&c, &SBD44_D4));
        assert_ne!(content_hash(&a, &SBD44_D4), content_hash(&d, &SBD44_D4));
    }

    #[test]
    fn ledger_roundtrip_and_unit_view() {
        let dir = std::env::temp_dir().join(format!("dspctl-ledger-{}", std::process::id()));
        let p = dir.join("ledger.json");
        let mut l = Ledger::load(&p);
        assert_eq!(l, Ledger::default());
        l.touch("aa", &SBD44_D4, 5);
        l.record(
            "aa",
            7,
            SlotRecord {
                hash: "h".into(),
                name: "N".into(),
                file: None,
                at: String::new(),
                unverified: false,
            },
        );
        l.save(&p).unwrap();
        let back = Ledger::load(&p);
        assert_eq!(back, l);
        assert_eq!(back.last().unwrap().readonly_presets, 5);
        let mut b2 = back.clone();
        b2.forget("aa", 7);
        assert!(b2.unit("aa").unwrap().slots.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
        let v = UnitView::from_values(&SBD44_D4, |k| {
            if *k == slot_name_key(3) {
                Some(Value::Str("Party".into()))
            } else if *k == slot_name_key(4) {
                Some(Value::Str("Empty".into()))
            } else if *k == STARTUP_PRESET {
                Some(Value::Int((2 << 8) | 1))
            } else {
                None
            }
        });
        assert_eq!(v.names.len(), 1);
        assert_eq!(v.readonly, 2);
    }

    #[test]
    fn pulled_file_names_are_free() {
        let dir = std::env::temp_dir().join(format!("dspctl-pullname-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = new_file_path(&dir, 20, "Live set!");
        assert_eq!(a.file_name().unwrap(), "Live_set-slot20.toml");
        std::fs::write(&a, "").unwrap();
        assert_eq!(
            new_file_path(&dir, 20, "Live set!").file_name().unwrap(),
            "Live_set-slot20-2.toml"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
