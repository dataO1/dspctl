//! Making a unit match a setup, with verification.
//!
//! [`plan`] resolves a setup against a model: the listed values plus, for a
//! complete setup, a reset of every other resettable parameter to the unit's
//! learned defaults (never the generic model defaults), links first.
//! [`changes`] compares a plan with a unit's values. [`apply`] writes only
//! what differs (links first and confirmed, because a linked pair copies
//! every write onto its partner) and waits for the echoes. [`verify`]
//! re-reads every planned key and diffs. [`apply_store_verify`] adds the
//! preset store: store, recall the slot, re-read, diff; only "0 differ"
//! counts as success. `comp.*` values are derived by the unit from the
//! limiter on every recall (docs/protocol.md 11.11); after a recall they are
//! reported apart and never "fixed".

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use dspctl_proto::Key;
use dspctl_proto::key::{MemberId, StructId};
use dspctl_proto::model::{Model, Param};
use dspctl_proto::setup::{Issue, Setup, Write, links_first};
use dspctl_proto::value::Value;

use crate::session::STARTUP_PRESET;
use crate::{Error, Event, Result, UnitHandle};

/// Startup preset low byte meaning "last setting" (docs/protocol.md 5.2).
pub const STARTUP_LAST: i64 = 252;
/// Time the unit gets to rebuild its DSP state after a recall before the
/// verification read (the same settle as learning defaults).
const RECALL_SETTLE: Duration = Duration::from_secs(1);
/// Time the unit needs after a store command before a recall sees it.
pub const STORE_SETTLE: Duration = Duration::from_secs(3);

/// Writes that make a unit match a setup.
#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// Listed values, then resets (complete setups), links first.
    pub writes: Vec<Write>,
    pub issues: Vec<Issue>,
    /// A complete setup was planned without the unit's defaults: `writes`
    /// holds only the listed values and the resets are unknown.
    pub defaults_missing: bool,
}

/// Plan a setup for a model. `unit_defaults` are the unit's own learned
/// defaults (`crate::defaults`); without them a complete setup cannot reset
/// what it does not list and `defaults_missing` is set.
pub fn plan(setup: &Setup, model: &Model, unit_defaults: Option<&Setup>) -> Plan {
    let (mut writes, issues) = setup.resolve(model);
    let mut defaults_missing = false;
    if !setup.partial {
        match unit_defaults {
            Some(d) => setup.fill_defaults(model, d, &mut writes),
            None => defaults_missing = true,
        }
    }
    mirror_linked(model, &mut writes);
    links_first(&mut writes);
    Plan {
        writes,
        issues,
        defaults_missing,
    }
}

/// On a pair that ends up linked the unit copies every write onto the
/// partner, so a partner value the setup does not list (a reset) would be
/// overwritten anyway: plan the listed value for it instead. Both sides
/// listed with different values are left as they are (the verification
/// reports them).
pub fn mirror_linked(model: &Model, writes: &mut [Write]) {
    use crate::session::{link_key, link_mirrored};
    let linked = |w: &[Write], ch: u8| {
        w.iter()
            .find(|x| x.param.key == link_key(ch))
            .is_some_and(|x| x.value == Value::Int(1))
    };
    let listed: Vec<(Key, Value)> = writes
        .iter()
        .filter(|w| !w.default && link_mirrored(model, &w.param.key))
        .filter(|w| linked(writes, w.param.key.channel))
        .map(|w| (w.param.key, w.value.clone()))
        .collect();
    for (k, v) in listed {
        let pk = Key {
            channel: k.channel ^ 1,
            ..k
        };
        if let Some(p) = writes.iter_mut().find(|w| w.param.key == pk && w.default) {
            p.value = v;
        }
    }
}

/// Values the unit derives itself on every preset load (compressor block 0
/// from the limiter).
pub fn is_derived(path: &str) -> bool {
    path.contains(".comp.")
}

/// One planned value that differs from the unit.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub path: String,
    pub param: Param,
    /// What the unit has (None: not read).
    pub unit: Option<Value>,
    pub want: Value,
    /// A reset of a value the setup does not list.
    pub default: bool,
}

impl Change {
    /// `out1.gain: -3.00 dB -> 0.00 dB (default)`
    pub fn describe(&self) -> String {
        format!(
            "{}: {} -> {}{}",
            self.path,
            show(&self.param, self.unit.as_ref()),
            show(&self.param, Some(&self.want)),
            if self.default { " (default)" } else { "" }
        )
    }
}

/// A value in engineering units for people.
pub fn show(p: &Param, v: Option<&Value>) -> String {
    match v {
        None => "?".into(),
        Some(Value::Str(s)) => format!("{:?}", s.trim_end()),
        Some(Value::Int(i)) => p.def.display(*i),
    }
}

/// Planned writes whose value differs from `unit`, in plan order.
pub fn changes(writes: &[Write], unit: impl Fn(&Key) -> Option<Value>) -> Vec<Change> {
    writes
        .iter()
        .filter_map(|w| {
            let cur = unit(&w.param.key);
            (cur.as_ref() != Some(&w.value)).then(|| Change {
                path: w.path.clone(),
                param: w.param,
                unit: cur,
                want: w.value.clone(),
                default: w.default,
            })
        })
        .collect()
}

/// Read keys and wait until every one was answered (fresh values, not the
/// cache).
pub async fn read_keys(h: &UnitHandle, keys: &[Key]) -> Result<()> {
    let mut rx = h.subscribe();
    let want: BTreeSet<Key> = keys.iter().copied().collect();
    let mut got = BTreeSet::new();
    h.read(keys);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10 + keys.len() as u64 / 3);
    while got.len() < want.len() {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(Event::Value(k, _))) if want.contains(&k) => {
                got.insert(k);
            }
            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(_)) => return Err(Error::Closed),
            Err(_) => {
                let st = h.state();
                if want.iter().all(|k| st.values.contains_key(k)) {
                    break;
                }
                return Err(Error::Timeout);
            }
        }
    }
    Ok(())
}

/// Read every parameter of the model (and the preset slot names).
pub async fn full_read(h: &UnitHandle, with_presets: bool) -> Result<()> {
    let mut rx = h.subscribe();
    h.read_all(with_presets);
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

/// Outcome of [`apply`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ApplyReport {
    /// Planned writes.
    pub total: usize,
    /// Writes sent (values that differed).
    pub changed: usize,
    /// (path, reason) for writes the unit clamped or did not confirm.
    pub problems: Vec<(String, String)>,
}

/// Write the planned values that differ from the unit: links first, each
/// confirmed before anything else is written, then the rest; waits for the
/// unit's echo of every write.
pub async fn apply(h: &UnitHandle, writes: &[Write]) -> Result<ApplyReport> {
    if h.is_read_only() {
        return Err(Error::Refused("session is read-only".into()));
    }
    let keys: Vec<Key> = writes.iter().map(|w| w.param.key).collect();
    read_keys(h, &keys).await?;
    let st = h.state();
    let todo: Vec<&Write> = writes
        .iter()
        .filter(|w| st.get(&w.param.key) != Some(&w.value))
        .collect();
    tracing::debug!("apply: {} of {} values differ", todo.len(), writes.len());
    let mut rx = h.subscribe();
    let (links, rest): (Vec<&Write>, Vec<&Write>) =
        todo.iter().partition(|w| w.path.ends_with(".link"));
    for w in &links {
        h.set_confirmed(w.param.key, w.value.clone())
            .await
            .map_err(|e| Error::Refused(format!("{}: {e}", w.path)))?;
    }
    for w in &rest {
        h.set(w.param.key, w.value.clone())
            .map_err(|e| Error::Refused(format!("{}: {e}", w.path)))?;
    }
    let want: BTreeMap<Key, Value> = todo
        .iter()
        .map(|w| (w.param.key, w.value.clone()))
        .collect();
    let mut problems: Vec<(Key, String)> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20 + want.len() as u64 / 10);
    loop {
        let st = h.state();
        let pending = want
            .iter()
            .filter(|(k, v)| st.get(k) != Some(v) && !problems.iter().any(|(pk, _)| pk == *k))
            .count();
        if pending == 0 {
            break;
        }
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(Event::WriteMismatch { key, echoed, .. })) if want.contains_key(&key) => {
                problems.push((key, format!("unit applied {echoed}")))
            }
            Ok(Ok(Event::WriteFailed(key))) if want.contains_key(&key) => {
                problems.push((key, "not confirmed".into()))
            }
            Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(_)) => return Err(Error::Closed),
            Err(_) => return Err(Error::Timeout),
        }
    }
    let path_of = |k: &Key| {
        todo.iter()
            .find(|w| w.param.key == *k)
            .map(|w| w.path.clone())
            .unwrap_or_else(|| k.to_string())
    };
    Ok(ApplyReport {
        total: writes.len(),
        changed: todo.len(),
        problems: problems
            .into_iter()
            .map(|(k, why)| (path_of(&k), why))
            .collect(),
    })
}

/// Result of re-reading planned values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Verify {
    /// Planned values compared.
    pub total: usize,
    /// Values that differ from the plan.
    pub differ: Vec<Change>,
    /// `comp.*` values that differ after a preset load: the unit derives
    /// them from the limiter. Reported, not counted, never rewritten.
    pub derived: Vec<Change>,
}

impl Verify {
    pub fn ok(&self) -> bool {
        self.differ.is_empty()
    }
    /// "0 of 888 differ"
    pub fn summary(&self) -> String {
        format!("{} of {} differ", self.differ.len(), self.total)
    }
}

/// Re-read every planned key and compare. `after_recall`: the unit has just
/// loaded a preset, so differing `comp.*` values are reported apart.
pub async fn verify(h: &UnitHandle, writes: &[Write], after_recall: bool) -> Result<Verify> {
    let keys: Vec<Key> = writes.iter().map(|w| w.param.key).collect();
    read_keys(h, &keys).await?;
    let st = h.state();
    let (derived, differ): (Vec<Change>, Vec<Change>) = changes(writes, |k| st.get(k).cloned())
        .into_iter()
        .partition(|c| after_recall && is_derived(&c.path));
    Ok(Verify {
        total: writes.len(),
        differ,
        derived,
    })
}

/// Write the plan to the unit's live state and verify. Nothing is stored:
/// the unit keeps it until the next recall or power cycle (with a fixed
/// startup preset; see [`startup`]).
pub async fn send(h: &UnitHandle, writes: &[Write]) -> Result<(ApplyReport, Verify)> {
    let a = apply(h, writes).await?;
    let v = verify(h, writes, false).await?;
    Ok((a, v))
}

/// Outcome of [`apply_store_verify`].
#[derive(Debug, Clone, PartialEq)]
pub struct StoreReport {
    pub slot: u8,
    pub apply: ApplyReport,
    /// Diff after recalling the slot. Success only if it is empty.
    pub verify: Verify,
}

impl StoreReport {
    pub fn ok(&self) -> bool {
        self.verify.ok()
    }
}

/// Apply, store into `slot` (renamed to `name` first), recall that slot,
/// re-read and diff. The store succeeded only if [`StoreReport::ok`].
pub async fn apply_store_verify(
    h: &UnitHandle,
    writes: &[Write],
    slot: u8,
    name: Option<&str>,
) -> Result<StoreReport> {
    apply_store_verify_with(h, writes, writes, slot, name).await
}

/// [`apply_store_verify`] that checks only `stored` after the recall (the
/// values a slot keeps; `writes` may hold more, e.g. session values).
pub async fn apply_store_verify_with(
    h: &UnitHandle,
    writes: &[Write],
    stored: &[Write],
    slot: u8,
    name: Option<&str>,
) -> Result<StoreReport> {
    let apply = apply(h, writes).await?;
    store_checked(h, slot, name).await?;
    load_checked(h, slot).await?;
    tokio::time::sleep(RECALL_SETTLE).await;
    let verify = verify(h, stored, true).await?;
    Ok(StoreReport {
        slot,
        apply,
        verify,
    })
}

/// Written to the current preset name before a load. A real load replaces
/// it with the slot's name, so a load the unit echoed but did not do shows.
const LOAD_MARK: &str = "dspctl loading";
/// Load attempts in [`load_checked`] before giving up.
const LOAD_ATTEMPTS: u32 = 3;

/// Store into `slot` and wait for the flash write; with a `name`, check that
/// the slot now carries it. A real SBD44 echoed store and load commands it
/// did not carry out (2026-12-24: slot 7 kept its old content and name while
/// every command was echoed), so the echo alone proves nothing.
pub async fn store_checked(h: &UnitHandle, slot: u8, name: Option<&str>) -> Result<()> {
    h.store_preset(slot, name).await?;
    // The unit echoes the store command before the flash write is done; a
    // recall right away loads the slot's old content.
    tokio::time::sleep(STORE_SETTLE).await;
    read_keys(h, &[slot_name_key(slot)]).await?;
    if let Some(want) = name {
        let got = h
            .state()
            .text(&slot_name_key(slot))
            .map(|s| s.trim().to_string());
        if got.as_deref() != Some(want.trim()) {
            return Err(Error::Refused(format!(
                "the unit did not store preset {slot} (its name is still {:?})",
                got.unwrap_or_default()
            )));
        }
    }
    Ok(())
}

/// Load preset `n` and confirm the unit really loaded it: the current preset
/// name is set to [`LOAD_MARK`] first and must change to the slot's name.
/// Retries with a longer wait; reads taken after an unconfirmed load would
/// show the previous preset's values.
pub async fn load_checked(h: &UnitHandle, n: u8) -> Result<()> {
    use crate::session::PRESET_NAME;
    for attempt in 0..LOAD_ATTEMPTS {
        h.set_confirmed(PRESET_NAME, Value::Str(LOAD_MARK.into()))
            .await?;
        h.recall_preset(n).await?;
        tokio::time::sleep(RECALL_SETTLE * attempt).await;
        read_keys(h, &[PRESET_NAME]).await?;
        let now = h.state().text(&PRESET_NAME).map(|s| s.trim().to_string());
        if now.as_deref() != Some(LOAD_MARK) {
            return Ok(());
        }
        tracing::warn!(
            "preset {n}: load echoed but not done (attempt {})",
            attempt + 1
        );
    }
    Err(Error::Refused(format!("the unit did not load preset {n}")))
}

/// Key of a preset slot's name `(9,16,slot,0)`.
pub const fn slot_name_key(slot: u8) -> Key {
    Key::new(StructId::PRESET_GLOBAL, MemberId::SHORT_NAME, slot, 0)
}

/// Startup preset as read from the unit (fresh read): the raw value. Low
/// byte: slot loaded at power-up, [`STARTUP_LAST`] = last setting; bits
/// 8-15: number of read-only presets.
pub async fn startup(h: &UnitHandle) -> Result<i64> {
    read_keys(h, &[STARTUP_PRESET]).await?;
    h.state().int(&STARTUP_PRESET).ok_or(Error::Timeout)
}

/// Set the power-up preset (1..=presets, or [`STARTUP_LAST`]); returns the
/// raw value the unit confirmed.
pub async fn set_startup(h: &UnitHandle, slot: i64) -> Result<i64> {
    if slot != STARTUP_LAST && !(1..=i64::from(h.model().presets)).contains(&slot) {
        return Err(Error::Refused(format!(
            "startup preset {slot} out of range"
        )));
    }
    let cur = startup(h).await?;
    let new = (cur & !0xFF) | slot;
    let echo = h.set_confirmed(STARTUP_PRESET, Value::Int(new)).await?;
    echo.as_int().ok_or(Error::Timeout)
}

/// Slot loaded at power-up; `None` for "last setting".
pub fn startup_slot(raw: i64) -> Option<u8> {
    match raw & 0xFF {
        STARTUP_LAST => None,
        s => Some(s as u8),
    }
}

/// Number of read-only (factory) preset slots, from the startup preset.
pub fn readonly_presets(raw: i64) -> u8 {
    ((raw >> 8) & 0xFF) as u8
}

/// Model a setup must be planned with: its `[meta] model` must name `model`.
pub fn model_matches(setup: &Setup, model: &Model) -> bool {
    setup
        .model
        .as_deref()
        .is_none_or(|m| m == dspctl_proto::setup::skin_id(model))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_proto::model::SBD44_D4;
    use dspctl_proto::setup::EngValue;

    fn unit_defaults() -> Setup {
        // Stand-in for a learned empty preset: pairs linked like the real one.
        let mut d = Setup::defaults(&SBD44_D4);
        for ch in ["in1", "in3", "out1", "out3"] {
            d.values.insert(format!("{ch}.link"), EngValue::Bool(true));
        }
        d
    }

    #[test]
    fn plan_puts_links_first_and_marks_resets() {
        let s = Setup::from_toml(
            "[out1]\ngain = -3.0\nlink = false\n[out1.peq.1]\ngain = -2.0\n[out1.limiter]\nthreshold = 20.0\n",
        )
        .unwrap();
        let d = unit_defaults();
        let p = plan(&s, &SBD44_D4, Some(&d));
        assert!(!p.defaults_missing);
        // Every link write precedes every other write.
        let first_other = p
            .writes
            .iter()
            .position(|w| !w.path.ends_with(".link"))
            .unwrap();
        assert!(
            p.writes[first_other..]
                .iter()
                .all(|w| !w.path.ends_with(".link"))
        );
        assert_eq!(p.writes[0].path, "out1.link");
        assert!(!p.writes[0].default);
        // Listed values are not defaults, resets are; comp.* is never reset.
        let get = |path: &str| p.writes.iter().find(|w| w.path == path);
        assert!(!get("out1.gain").unwrap().default);
        assert!(get("out2.gain").unwrap().default);
        assert!(get("in1.link").unwrap().default);
        assert!(get("out1.comp.ratio").is_none());
        assert!(p.writes.iter().all(|w| !w.path.starts_with("unit.")));
        // The output limiter cap holds (clamped, reported).
        assert_eq!(
            get("out1.limiter.threshold").unwrap().value,
            Value::Int(1260)
        );
        assert!(p.issues.iter().any(|i| matches!(i, Issue::Clamped { .. })));
    }

    #[test]
    fn linked_partner_resets_take_the_listed_value() {
        let d = unit_defaults();
        // In 1+2 stay linked (default); only in1.gain is listed.
        let s =
            Setup::from_toml("[in1]\ngain = -4.0\n[out1]\nlink = false\ngain = -3.0\n").unwrap();
        let p = plan(&s, &SBD44_D4, Some(&d));
        let get = |path: &str| {
            p.writes
                .iter()
                .find(|w| w.path == path)
                .unwrap()
                .value
                .clone()
        };
        assert_eq!(
            get("in2.gain"),
            Value::Int(-400),
            "copied by the unit anyway"
        );
        assert_eq!(
            get("out2.gain"),
            Value::Int(0),
            "out1+2 unlinked: reset stays"
        );
        // Mixer and names are never mirrored.
        assert_eq!(get("in2.mute"), get("in1.mute"));
    }

    #[test]
    fn plan_without_defaults_lists_only_the_file() {
        let s = Setup::from_toml("[in1]\ngain = -6.0\n").unwrap();
        let p = plan(&s, &SBD44_D4, None);
        assert!(p.defaults_missing);
        assert_eq!(p.writes.len(), 1);
        let partial = Setup::from_toml("[meta]\nmode = \"partial\"\n[in1]\ngain = -6.0\n").unwrap();
        assert!(!plan(&partial, &SBD44_D4, None).defaults_missing);
    }

    #[test]
    fn changes_only_lists_differences() {
        let s = Setup::from_toml("[meta]\nmode = \"partial\"\n[in1]\ngain = -6.0\nmute = true\n")
            .unwrap();
        let p = plan(&s, &SBD44_D4, None);
        let gain = p
            .writes
            .iter()
            .find(|w| w.path == "in1.gain")
            .unwrap()
            .param
            .key;
        let mute = p
            .writes
            .iter()
            .find(|w| w.path == "in1.mute")
            .unwrap()
            .param
            .key;
        let unit = |k: &Key| {
            if *k == gain {
                Some(Value::Int(-600))
            } else if *k == mute {
                Some(Value::Int(0))
            } else {
                None
            }
        };
        let c = changes(&p.writes, unit);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].path, "in1.mute");
        assert_eq!(c[0].describe(), "in1.mute: off -> on");
    }

    #[test]
    fn startup_helpers() {
        assert_eq!(startup_slot(0x0507), Some(7));
        assert_eq!(startup_slot(0x05FC), None);
        assert_eq!(readonly_presets(0x0507), 5);
        assert!(is_derived("out1.comp.ratio"));
        assert!(!is_derived("out1.limiter.release"));
        let s = Setup::from_toml("[meta]\nmodel = \"1_2_3\"\n").unwrap();
        assert!(!model_matches(&s, &SBD44_D4));
        assert!(model_matches(&Setup::default(), &SBD44_D4));
    }
}
