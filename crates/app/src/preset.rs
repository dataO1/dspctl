//! Preset files edited without a unit, and their safe sync to a unit.
//!
//! A [`Draft`] is the in-app copy of a setup file (TOML, complete by
//! default). The editor pages show its values: the unit's learned defaults
//! (`dspctl_client::defaults`, cached from an earlier contact with a unit of
//! the file's model) overlaid with what the file lists. Without such a cache
//! a file cannot be edited offline: the generic model defaults are never
//! used. Edits change only the draft (clamped like the unit would, mirrored
//! onto a linked partner like the unit would) and mark it unsaved; saving
//! writes the file with [`Setup::to_toml`].
//!
//! Connecting with a file open never writes by itself: [`prepare`] reads the
//! unit, writes an automatic backup and returns a [`SyncCheck`] (the diff,
//! refusals, the startup-preset warning). [`send`] and [`save_to_slot`]
//! re-check every guard before writing, then use the shared
//! `dspctl_client::sync` apply/store/recall/verify code.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use dspctl_client::session::{STARTUP_PRESET, UNIT_NAME, encode_text, link_key, link_mirrored};
use dspctl_client::sync::{self, ApplyReport, Change, Plan, StoreReport, Verify};
use dspctl_client::{UnitHandle, defaults};
use dspctl_proto::Key;
use dspctl_proto::key::user;
use dspctl_proto::model::{self, Kind, Model, Param};
use dspctl_proto::setup::{self, Issue, Setup, skin_id};
use dspctl_proto::value::Value;

use crate::backup;

/// Why a file cannot be edited offline.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenError {
    Read(String),
    Parse(String),
    UnsupportedModel(String),
    /// The file does not name its model (`[meta] model`).
    NoModel,
    /// No learned defaults for the model: connect to such a unit once.
    NoDefaults {
        model: String,
        dir: PathBuf,
    },
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Read(e) => write!(f, "cannot read the file: {e}"),
            OpenError::Parse(e) => write!(f, "not a valid setup file: {e}"),
            OpenError::UnsupportedModel(m) => write!(
                f,
                "the file is for model {m}, which this dspctl build does not know; it cannot \
                 be edited or sent"
            ),
            OpenError::NoModel => write!(
                f,
                "the file does not name its model ([meta] model = \"<skin id>\"); offline \
                 editing needs it to pick the model and its learned defaults"
            ),
            OpenError::NoDefaults { model, dir } => write!(
                f,
                "no learned defaults for model {model} in {}. Offline editing needs this \
                 model's own defaults, learned once while connected to such a unit (the app \
                 learns them when it applies a complete setup, the CLI with `dspctl defaults \
                 learn --yes`). Connect to the unit first; dspctl never guesses defaults.",
                dir.display()
            ),
        }
    }
}

/// Model named by a setup's `[meta] model`, through the model registry
/// (`model::by_skin_id`). A file must name its model: offline there is no
/// unit to take it from, and dspctl never assumes one.
pub fn model_of(setup: &Setup) -> Result<&'static Model, OpenError> {
    match &setup.model {
        Some(m) => model::by_skin_id(m).ok_or_else(|| OpenError::UnsupportedModel(m.clone())),
        None => Err(OpenError::NoModel),
    }
}

/// Setup paths that belong to the session, not to a preset: speaker
/// alignment depends on where the speakers stand, so it survives preset
/// changes and is never written to preset files or slots by this app.
pub fn is_session_path(path: &str) -> bool {
    path.ends_with(".align_delay")
}

/// Keep only what a preset slot holds: no session values (alignment).
pub fn slot_writes(writes: &mut Vec<setup::Write>) {
    writes.retain(|w| !is_session_path(&w.path));
}

/// `setup` without its session values.
pub fn without_session(setup: &Setup) -> Setup {
    let mut s = setup.clone();
    s.values.retain(|p, _| !is_session_path(p));
    s
}

/// A setup file's text without session values (alignment).
fn strip_session_toml(text: &str) -> String {
    let Ok(mut doc) = text.parse::<toml_edit::DocumentMut>() else {
        return text.to_string();
    };
    fn strip(t: &mut toml_edit::Table, prefix: &str) {
        let keys: Vec<String> = t.iter().map(|(k, _)| k.to_string()).collect();
        for k in keys {
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            if is_session_path(&path) {
                t.remove(&k);
            } else if let Some(sub) = t.get_mut(&k).and_then(|i| i.as_table_mut()) {
                strip(sub, &path);
            }
        }
    }
    strip(doc.as_table_mut(), "");
    doc.to_string()
}

/// `new` written into the layout of `old`: values and tables of `new`,
/// comments and order of `old` where the key exists in both. Keys `new`
/// lacks are removed. `None` when either does not parse.
pub fn merge_toml(old: &str, new: &str) -> Option<String> {
    let mut dst: toml_edit::DocumentMut = old.parse().ok()?;
    let src: toml_edit::DocumentMut = new.parse().ok()?;
    merge_table(dst.as_table_mut(), src.as_table());
    Some(dst.to_string())
}

fn merge_table(dst: &mut toml_edit::Table, src: &toml_edit::Table) {
    use toml_edit::Item;
    let gone: Vec<String> = dst
        .iter()
        .map(|(k, _)| k.to_string())
        .filter(|k| !src.contains_key(k))
        .collect();
    for k in gone {
        dst.remove(&k);
    }
    for (k, sv) in src.iter() {
        match (dst.get_mut(k), sv) {
            (Some(Item::Table(dt)), Item::Table(st)) => merge_table(dt, st),
            (Some(Item::Value(dv)), Item::Value(nv)) => {
                let num = |v: &toml_edit::Value| match v {
                    toml_edit::Value::Integer(i) => Some(*i.value() as f64),
                    toml_edit::Value::Float(f) => Some(*f.value()),
                    _ => None,
                };
                // 149 and 149.0 are the same value: keep the file's spelling.
                let same = match (num(dv), num(nv)) {
                    (Some(a), Some(b)) => a == b,
                    _ => {
                        dv.clone().decorated("", "").to_string()
                            == nv.clone().decorated("", "").to_string()
                    }
                };
                if !same {
                    let decor = dv.decor().clone();
                    *dv = nv.clone();
                    *dv.decor_mut() = decor;
                }
            }
            _ => {
                dst.insert(k, sv.clone());
            }
        }
    }
}

/// The in-app copy of a preset file.
#[derive(Debug, Clone)]
pub struct Draft {
    /// File it was opened from or saved to (`None`: never saved).
    pub path: Option<PathBuf>,
    /// The file content; edits are written into it.
    pub setup: Setup,
    pub model: &'static Model,
    /// Firmware build of the learned defaults the view is based on.
    pub defaults_build: Option<i64>,
    defaults: Setup,
    values: HashMap<Key, Value>,
    paths: HashMap<Key, (String, Param)>,
    dirty: bool,
    /// Values and name as last opened or saved: the base of [`Draft::changes`].
    saved: HashMap<Key, Value>,
    saved_name: Option<String>,
    /// Never saved (a new preset): [`Draft::changes`] says so instead of a diff.
    fresh: bool,
}

impl Draft {
    /// A draft from a parsed setup and the unit defaults to show it on.
    pub fn new(
        path: Option<PathBuf>,
        setup: Setup,
        model: &'static Model,
        defaults: Setup,
        defaults_build: Option<i64>,
    ) -> Self {
        let paths = setup::paths(model)
            .into_iter()
            .filter(|(path, _)| !is_session_path(path))
            .map(|(path, p)| (p.key, (path, p)))
            .collect();
        let setup = without_session(&setup);
        let mut d = Draft {
            path,
            setup,
            model,
            defaults_build,
            defaults,
            values: HashMap::new(),
            paths,
            dirty: false,
            saved: HashMap::new(),
            saved_name: None,
            fresh: false,
        };
        d.rebuild();
        d.snapshot();
        d
    }

    /// Remember the current state as saved.
    fn snapshot(&mut self) {
        self.saved = self.values.clone();
        self.saved_name = self.setup.name.clone();
    }

    /// Unsaved changes, one line each (`out1.gain: -3.00 dB -> 0.00 dB`),
    /// at most `max` lines plus an "… and N more" line.
    pub fn changes(&self, max: usize) -> Vec<String> {
        if self.fresh {
            return vec!["New preset, never saved.".into()];
        }
        let mut lines = Vec::new();
        if self.setup.name != self.saved_name {
            lines.push(format!(
                "name: {:?} -> {:?}",
                self.saved_name.clone().unwrap_or_default(),
                self.setup.name.clone().unwrap_or_default()
            ));
        }
        let mut diff: Vec<(&String, &Param, Option<&Value>, Option<&Value>)> = self
            .paths
            .iter()
            .filter_map(|(k, (path, p))| {
                let (old, new) = (self.saved.get(k), self.values.get(k));
                (old != new).then_some((path, p, old, new))
            })
            .collect();
        diff.sort_by(|a, b| a.0.cmp(b.0));
        let n = diff.len();
        for (path, p, old, new) in diff.into_iter().take(max) {
            lines.push(format!(
                "{path}: {} -> {}",
                sync::show(p, old),
                sync::show(p, new)
            ));
        }
        if n > max {
            lines.push(format!("… and {} more", n - max));
        }
        lines
    }

    /// Open a file for offline editing: needs the learned defaults of the
    /// file's model in `defaults_dir`.
    pub fn open(path: &Path, defaults_dir: &Path) -> Result<Self, OpenError> {
        let text = std::fs::read_to_string(path).map_err(|e| OpenError::Read(e.to_string()))?;
        let setup = Setup::from_toml(&text).map_err(OpenError::Parse)?;
        Self::from_setup(Some(path.to_path_buf()), setup, defaults_dir)
    }

    pub fn from_setup(
        path: Option<PathBuf>,
        setup: Setup,
        defaults_dir: &Path,
    ) -> Result<Self, OpenError> {
        let model = model_of(&setup)?;
        let (build, defaults) =
            defaults::cached_offline(defaults_dir, model).ok_or_else(|| OpenError::NoDefaults {
                model: skin_id(model),
                dir: defaults_dir.to_path_buf(),
            })?;
        Ok(Self::new(path, setup, model, defaults, Some(build)))
    }

    /// A new, empty complete preset: everything at the unit's defaults.
    pub fn new_from_defaults(
        model: &'static Model,
        defaults_dir: &Path,
    ) -> Result<Self, OpenError> {
        let setup = Setup {
            name: Some("New preset".into()),
            values: BTreeMap::new(),
            partial: false,
            model: Some(skin_id(model)),
            slot: None,
            target: None,
        };
        let mut d = Self::from_setup(None, setup, defaults_dir)?;
        d.dirty = true;
        d.fresh = true;
        Ok(d)
    }

    /// View values: learned defaults, overlaid with the file (resolved:
    /// clamped, shelf Q raised).
    fn rebuild(&mut self) {
        let mut values = HashMap::new();
        for (key, (path, p)) in &self.paths {
            if let Some(v) = self
                .defaults
                .values
                .get(path)
                .and_then(|ev| setup::to_raw(p, ev).ok())
            {
                values.insert(*key, v);
            }
        }
        let (writes, _) = self.setup.resolve(self.model);
        // What the unit ends up with on linked pairs: an unlisted partner
        // value follows the listed one (see `sync::mirror_linked`).
        let listed: std::collections::HashSet<Key> = writes.iter().map(|w| w.param.key).collect();
        for w in &writes {
            values.insert(w.param.key, w.value.clone());
        }
        for w in &writes {
            let k = w.param.key;
            if link_mirrored(self.model, &k)
                && values.get(&link_key(k.channel)) == Some(&Value::Int(1))
            {
                let pk = Key {
                    channel: k.channel ^ 1,
                    ..k
                };
                if !listed.contains(&pk) && self.paths.contains_key(&pk) {
                    values.insert(pk, w.value.clone());
                }
            }
        }
        self.values = values;
    }

    /// Every value the editor shows (raw wire values by key).
    pub fn values(&self) -> &HashMap<Key, Value> {
        &self.values
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// A new preset that was never saved.
    pub fn is_fresh(&self) -> bool {
        self.fresh
    }

    pub fn mark_saved(&mut self) {
        self.dirty = false;
        self.fresh = false;
        self.snapshot();
    }

    /// Bind the file to a unit slot and preset name (`[meta] slot`, `name`).
    pub fn set_slot_name(&mut self, slot: Option<u8>, name: Option<String>) {
        if self.setup.slot != slot || self.setup.name != name {
            self.setup.slot = slot;
            self.setup.name = name;
            self.dirty = true;
        }
    }

    /// Setup-file path of a key, if it is part of preset files.
    pub fn path_of(&self, key: &Key) -> Option<&str> {
        self.paths.get(key).map(|(p, _)| p.as_str())
    }

    /// Issues of the file against its model (unknown paths, clamping...).
    pub fn issues(&self) -> Vec<Issue> {
        self.setup.resolve(self.model).1
    }

    /// Edit a value the way the unit would take it: validated and clamped
    /// (output limiter cap included), and copied onto the partner channel
    /// while the pair is linked. Returns every key that changed.
    pub fn edit(&mut self, key: Key, value: Value) -> Result<Vec<(Key, Value)>, String> {
        let (path, p) = self
            .paths
            .get(&key)
            .cloned()
            .ok_or_else(|| format!("{key} is not part of a preset file"))?;
        let value = self
            .validate(&p, value)
            .map_err(|e| format!("{path}: {e}"))?;
        let mut keys = vec![key];
        if link_mirrored(self.model, &key)
            && self.values.get(&link_key(key.channel)) == Some(&Value::Int(1))
        {
            let pk = Key {
                channel: key.channel ^ 1,
                ..key
            };
            if self.paths.contains_key(&pk) {
                keys.push(pk);
            }
        }
        let mut changed = Vec::new();
        for k in keys {
            if self.values.get(&k) == Some(&value) {
                continue;
            }
            let (path, p) = &self.paths[&k];
            if let Some(ev) = setup::to_eng(p, &value) {
                self.setup.values.insert(path.clone(), ev);
            }
            self.values.insert(k, value.clone());
            changed.push((k, value.clone()));
            self.dirty = true;
        }
        Ok(changed)
    }

    /// Record the target curve the preset uses (`[meta] target`).
    pub fn set_target(&mut self, t: Option<String>) {
        if self.setup.target != t {
            self.setup.target = t;
            self.dirty = true;
        }
    }

    /// Replace the content (a merge result); the file changes on save.
    pub fn replace_setup(&mut self, s: Setup) {
        self.setup = without_session(&s);
        self.rebuild();
        self.dirty = true;
    }

    /// Set one value without link mirroring (merges set both partners
    /// themselves).
    fn set_raw(&mut self, key: Key, value: Value) {
        if self.values.get(&key) == Some(&value) {
            return;
        }
        if let Some((path, p)) = self.paths.get(&key)
            && let Some(ev) = setup::to_eng(p, &value)
        {
            self.setup.values.insert(path.clone(), ev);
            self.values.insert(key, value);
            self.dirty = true;
        }
    }

    fn validate(&self, p: &Param, v: Value) -> Result<Value, String> {
        match (p.def.kind, v) {
            (Kind::ReadOnly | Kind::Command, _) => Err("read-only".into()),
            (Kind::Text(n), Value::Str(s)) => Ok(encode_text(&s, n).1),
            (Kind::Text(_), Value::Int(_)) => Err("expects text".into()),
            (_, Value::Str(_)) => Err("expects a number".into()),
            (Kind::Enum(opts), Value::Int(r)) if !opts.iter().any(|(o, _)| *o == r) => {
                Err(format!("{r} is not a valid option"))
            }
            (_, Value::Int(r)) => model::check_write(self.model, &p.key, r).map(Value::Int),
        }
    }

    /// Replace the file content with a unit's current state (complete,
    /// unit settings left out). Name and model stay.
    pub fn pull(&mut self, unit: &HashMap<Key, Value>) {
        let values: BTreeMap<Key, Value> = unit.iter().map(|(k, v)| (*k, v.clone())).collect();
        let mut s = Setup::from_values(self.model, &values, self.setup.name.clone());
        s.values.retain(|p, _| !p.starts_with("unit."));
        s.model = self.setup.model.clone().or(s.model);
        s.slot = self.setup.slot;
        self.setup = s;
        self.rebuild();
        self.dirty = true;
    }

    /// The file text (complete setup format, `[meta]` name and model kept).
    pub fn to_toml(&self) -> String {
        strip_session_toml(&self.setup.to_toml(self.model))
    }

    /// Write the file and remember the path.
    pub fn save_to(&mut self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = self.to_toml();
        // Keep the existing file's comments and layout: only values change.
        let text = std::fs::read_to_string(path)
            .ok()
            .and_then(|old| merge_toml(&old, &text))
            .unwrap_or(text);
        std::fs::write(path, text)?;
        self.path = Some(path.to_path_buf());
        self.mark_saved();
        Ok(())
    }

    /// "test-tilttop.toml" (or "untitled.toml").
    pub fn file_name(&self) -> String {
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| "untitled.toml".into())
    }

    /// "Preset: test-tilttop.toml (unsaved)"
    pub fn title(&self) -> String {
        format!(
            "Preset: {}{}",
            if self.path.is_some() {
                self.file_name()
            } else {
                self.preset_name()
            },
            if self.dirty { " (unsaved)" } else { "" }
        )
    }

    /// Preset name for a store: `[meta] name`, else the file name.
    pub fn preset_name(&self) -> String {
        let n = self
            .setup
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| self.file_name().trim_end_matches(".toml").to_string());
        clean_name(&n)
    }
}

/// A preset slot name as the unit takes it: 16 plain ASCII characters.
pub fn clean_name(s: &str) -> String {
    match encode_text(s.trim(), 16).1 {
        Value::Str(s) => s,
        Value::Int(_) => String::new(),
    }
}

/// What syncing a file to a connected unit would do, and what is allowed.
#[derive(Debug, Clone, Default)]
pub struct SyncCheck {
    pub plan: Plan,
    /// File values that differ from the unit.
    pub changes: Vec<Change>,
    /// Why Send and Save to slot are refused (`None`: allowed).
    pub refusal: Option<String>,
    /// Pull (unit -> file) is possible: same model.
    pub can_pull: bool,
    /// Non-blocking issues and notes.
    pub warnings: Vec<String>,
    /// The unit's startup preset (raw), if read.
    pub startup_raw: Option<i64>,
}

impl SyncCheck {
    /// The unit powers up with "last setting": a temporary send survives a
    /// power cycle.
    pub fn startup_last(&self) -> bool {
        self.startup_raw
            .is_some_and(|r| sync::startup_slot(r).is_none())
    }

    pub fn can_send(&self) -> bool {
        self.refusal.is_none()
    }

    /// Human-readable diff, at most `max` lines.
    pub fn diff_text(&self, max: usize) -> String {
        let mut s = String::new();
        for c in self.changes.iter().take(max) {
            s.push_str(&c.describe());
            s.push('\n');
        }
        if self.changes.len() > max {
            s.push_str(&format!("… and {} more\n", self.changes.len() - max));
        }
        s
    }
}

/// Compare a file with a unit and decide what is allowed. Pure: `unit`
/// gives the unit's current values, `unit_defaults` its learned defaults.
pub fn check(
    setup: &Setup,
    file_model: &Model,
    unit_skin: [u8; 3],
    unit: impl Fn(&Key) -> Option<Value>,
    unit_defaults: Option<&Setup>,
    read_only: bool,
    startup_raw: Option<i64>,
) -> SyncCheck {
    if !models_match(setup, file_model, unit_skin) {
        return SyncCheck {
            refusal: Some(format!(
                "The file is for model {}, this unit reports skin {}. Nothing can be sent or pulled.",
                setup.model.clone().unwrap_or_else(|| skin_id(file_model)),
                unit_skin.map(|b| b.to_string()).join("_")
            )),
            startup_raw,
            ..Default::default()
        };
    }
    let mut plan = sync::plan(setup, file_model, unit_defaults);
    plan.writes.retain(|w| !is_session_path(&w.path));
    let blocking: Vec<String> = plan
        .issues
        .iter()
        .filter(|i| backup::is_blocking(i))
        .map(|i| i.to_string())
        .collect();
    let mut warnings: Vec<String> = plan
        .issues
        .iter()
        .filter(|i| !backup::is_blocking(i))
        .map(|i| i.to_string())
        .collect();
    if plan.defaults_missing {
        warnings.push(
            "This unit's own defaults for its firmware are not learned yet, so the list shows \
             only the values in the file. Send and Save first load the unit's empty preset to \
             learn them (the sound changes), then write the file."
                .into(),
        );
    }
    let refusal = if !blocking.is_empty() {
        let mut t = String::from("The file has errors; Send and Save are refused:");
        for b in blocking.iter().take(8) {
            t.push_str(&format!("\n• {b}"));
        }
        if blocking.len() > 8 {
            t.push_str(&format!("\n… and {} more", blocking.len() - 8));
        }
        Some(t)
    } else if read_only {
        Some(
            "The unit is connected read-only (read-only mode, or it did not report its model \
             firmware): Send and Save are disabled."
                .into(),
        )
    } else {
        None
    };
    let changes = sync::changes(&plan.writes, unit);
    SyncCheck {
        plan,
        changes,
        refusal,
        can_pull: true,
        warnings,
        startup_raw,
    }
}

/// The file's model is the connected unit's: the unit's reported skin
/// matches the file's model (`Model::matches`), and so does `[meta] model`.
pub fn models_match(setup: &Setup, file_model: &Model, unit_skin: [u8; 3]) -> bool {
    file_model.matches(unit_skin) && sync::model_matches(setup, file_model)
}

/// Result of [`prepare`].
#[derive(Debug, Clone)]
pub struct Prepared {
    pub check: SyncCheck,
    /// Everything read from the unit.
    pub unit_values: HashMap<Key, Value>,
    /// The automatic backup written before anything else.
    pub backup: PathBuf,
}

/// Read the whole unit, write an automatic backup of it to `backup_dir`
/// and compare the file with it. Writes nothing to the unit.
pub async fn prepare(
    h: UnitHandle,
    setup: Setup,
    file_model: &'static Model,
    defaults_dir: PathBuf,
    backup_dir: PathBuf,
    read_only: bool,
) -> Result<Prepared, String> {
    sync::full_read(&h, true)
        .await
        .map_err(|e| format!("Reading the unit failed: {e}. Nothing was sent."))?;
    let st = h.state();
    let unit_values: HashMap<Key, Value> = st.values.iter().map(|(k, v)| (*k, v.clone())).collect();
    let name = st
        .text(&UNIT_NAME)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unit".into());
    let (text, _) = backup::export(h.model(), &unit_values, &format!("{name} before sync"));
    let backup = backup_dir.join(backup::file_name(&format!("{name}-before-sync")));
    std::fs::create_dir_all(&backup_dir)
        .and_then(|_| std::fs::write(&backup, text))
        .map_err(|e| {
            format!(
                "Cannot write the automatic backup {}: {e}. Nothing was sent.",
                backup.display()
            )
        })?;
    let unit_defaults = defaults::cached(&h, &defaults_dir)
        .await
        .map_err(|e| format!("Cannot check the unit's defaults: {e}"))?;
    let ro = read_only || h.is_read_only();
    let check = check(
        &setup,
        file_model,
        h.announcement().skin,
        |k| st.get(k).cloned(),
        unit_defaults.as_ref(),
        ro,
        st.int(&STARTUP_PRESET),
    );
    Ok(Prepared {
        check,
        unit_values,
        backup,
    })
}

/// Guards that hold for every write: model, read-only.
fn guard(h: &UnitHandle, setup: &Setup, file_model: &Model, read_only: bool) -> Result<(), String> {
    if !models_match(setup, file_model, h.announcement().skin) {
        let [a, b, c] = h.announcement().skin;
        return Err(format!(
            "The file is for model {}, this unit reports skin {a}_{b}_{c}. Nothing was sent.",
            setup.model.clone().unwrap_or_else(|| skin_id(file_model))
        ));
    }
    if read_only || h.is_read_only() {
        return Err("The unit is connected read-only. Nothing was sent.".into());
    }
    Ok(())
}

/// Plan against the unit's learned defaults (learned now when missing:
/// the unit loads its empty preset first). Blocking issues refuse.
async fn planned(h: &UnitHandle, setup: &Setup, defaults_dir: &Path) -> Result<Plan, String> {
    let d = if setup.partial {
        None
    } else {
        match defaults::get(h, defaults_dir, true).await {
            Ok(Some(d)) => Some(d),
            Ok(None) => return Err("The unit's defaults are unknown. Nothing was sent.".into()),
            Err(e) => return Err(format!("Learning the unit's defaults failed: {e}")),
        }
    };
    let mut plan = sync::plan(setup, h.model(), d.as_ref());
    plan.writes.retain(|w| !is_session_path(&w.path));
    let blocking: Vec<String> = plan
        .issues
        .iter()
        .filter(|i| backup::is_blocking(i))
        .map(|i| i.to_string())
        .collect();
    if !blocking.is_empty() {
        return Err(format!(
            "The file has errors: {}. Nothing was sent.",
            blocking.join("; ")
        ));
    }
    Ok(plan)
}

/// Three-way merge of one preset: `base` is what this device last synced
/// (`None`: unknown, the amp's copy counts as the base, so local wins),
/// `local` the file, `amp` the unit's copy. A value changed on one side
/// only is taken from that side; changed on both to different values, the
/// amp wins (listed in the result). Session values are left out.
pub fn merge3(
    model: &'static Model,
    defaults: &Setup,
    base: Option<&Setup>,
    local: &Setup,
    amp: &Setup,
) -> Merged {
    let view = |s: &Setup| Draft::new(None, s.clone(), model, defaults.clone(), None);
    let mut out = view(local);
    let a = view(amp);
    let b = base.map(view);
    let mut conflicts = Vec::new();
    let mut from_amp = Vec::new();
    let mut local_only = false;
    let keys: Vec<(Key, String)> = out
        .paths
        .iter()
        .map(|(k, (p, _))| (*k, p.clone()))
        .collect();
    for (k, path) in keys {
        // The unit derives comp.* from the limiter: never a change of its own.
        if sync::is_derived(&path) {
            continue;
        }
        let lv = out.values.get(&k).cloned();
        let av = a.values.get(&k).cloned();
        let bv = match &b {
            Some(b) => b.values.get(&k).cloned(),
            None => av.clone(),
        };
        if lv == av {
            continue;
        }
        let local_changed = lv != bv;
        let amp_changed = av != bv;
        if amp_changed {
            if local_changed {
                conflicts.push(path.clone());
            }
            from_amp.push(path.clone());
            if let Some(v) = av {
                out.set_raw(k, v);
            }
        } else {
            local_only = true;
        }
    }
    conflicts.sort();
    from_amp.sort();
    let mut setup = out.setup;
    setup.name = local.name.clone();
    setup.slot = local.slot;
    setup.model = local.model.clone();
    setup.partial = local.partial;
    Merged {
        setup,
        conflicts,
        from_amp,
        local_only,
    }
}

/// Result of [`merge3`].
#[derive(Debug, Clone)]
pub struct Merged {
    pub setup: Setup,
    /// Changed on both sides; the amp's value was taken.
    pub conflicts: Vec<String>,
    /// Values taken from the amp (the file must change when not empty).
    pub from_amp: Vec<String>,
    /// The merged preset has values the amp does not (it must be stored).
    pub local_only: bool,
}

/// The unit's current state as a preset (no unit settings, no session).
pub fn from_unit(h: &UnitHandle, name: Option<String>, slot: Option<u8>) -> Setup {
    let st = h.state();
    let mut s = Setup::from_values(h.model(), &st.values, name);
    s.values
        .retain(|p, _| !p.starts_with("unit.") && !is_session_path(p));
    s.slot = slot;
    s
}

/// Silent store: write the preset to the live state (it already plays
/// when opened, so normally nothing changes), store it into `slot` and wait
/// for the flash write. No recall: the check happens on the slot's next
/// load. The unit's selected preset becomes `slot`.
pub async fn store_live(
    h: UnitHandle,
    setup: Setup,
    file_model: &'static Model,
    defaults_dir: PathBuf,
    read_only: bool,
    slot: u8,
    name: String,
) -> Result<(), String> {
    guard(&h, &setup, file_model, read_only)?;
    sync::read_keys(&h, &[STARTUP_PRESET, dspctl_client::session::CURRENT_USER])
        .await
        .map_err(|e| format!("Reading the unit failed: {e}. Nothing was sent."))?;
    let st = h.state();
    if let Some(why) = slot_refusal(h.model(), |k| st.get(k).cloned(), slot) {
        return Err(format!("{why} Nothing was sent."));
    }
    let name = clean_name(&name);
    if name.is_empty() {
        return Err("A preset needs a name. Nothing was sent.".into());
    }
    let plan = planned(&h, &setup, &defaults_dir).await?;
    sync::apply(&h, &plan.writes)
        .await
        .map_err(|e| format!("Writing preset {slot} failed: {e}"))?;
    h.store_preset(slot, Some(&name))
        .await
        .map_err(|e| format!("Storing preset {slot} failed: {e}"))?;
    tokio::time::sleep(sync::STORE_SETTLE).await;
    Ok(())
}

/// Whether the unit's current state holds everything a slot keeps of
/// `setup` (right after a recall: the slot holds the file).
pub async fn slot_matches(
    h: &UnitHandle,
    setup: &Setup,
    defaults_dir: &Path,
) -> Result<bool, String> {
    let mut plan = planned(h, setup, defaults_dir).await?;
    slot_writes(&mut plan.writes);
    sync::verify(h, &plan.writes, true)
        .await
        .map(|v| v.ok())
        .map_err(|e| format!("Reading the unit failed: {e}"))
}

/// Send (temporary): write the file to the unit's live state, re-read and
/// diff. Nothing is stored.
pub async fn send(
    h: UnitHandle,
    setup: Setup,
    file_model: &'static Model,
    defaults_dir: PathBuf,
    read_only: bool,
) -> Result<(ApplyReport, Verify), String> {
    guard(&h, &setup, file_model, read_only)?;
    let plan = planned(&h, &setup, &defaults_dir).await?;
    sync::send(&h, &plan.writes)
        .await
        .map_err(|e| format!("Send failed: {e}"))
}

/// Why `slot` cannot be stored to (read-only factory slot at this user
/// level, out of range), from the unit's values.
pub fn slot_refusal(
    model: &Model,
    values: impl Fn(&Key) -> Option<Value>,
    slot: u8,
) -> Option<String> {
    if slot == 0 || slot > model.presets {
        return Some(format!(
            "Preset {slot} is out of range 1–{}.",
            model.presets
        ));
    }
    let ro = values(&STARTUP_PRESET)
        .and_then(|v| v.as_int())
        .map(sync::readonly_presets)
        .unwrap_or(0);
    let level = values(&dspctl_client::session::CURRENT_USER)
        .and_then(|v| v.as_int())
        .unwrap_or(i64::from(user::LOCKED));
    (slot <= ro && level > i64::from(user::DEVELOPER))
        .then(|| format!("Preset {slot} is a read-only factory slot (1–{ro}) at this user level."))
}

/// Save to slot: apply, store into `slot` as `name`, recall it, re-read and
/// diff. Success only if the report says 0 differ.
pub async fn save_to_slot(
    h: UnitHandle,
    setup: Setup,
    file_model: &'static Model,
    defaults_dir: PathBuf,
    read_only: bool,
    slot: u8,
    name: String,
) -> Result<StoreReport, String> {
    guard(&h, &setup, file_model, read_only)?;
    sync::read_keys(&h, &[STARTUP_PRESET, dspctl_client::session::CURRENT_USER])
        .await
        .map_err(|e| format!("Reading the unit failed: {e}. Nothing was sent."))?;
    let st = h.state();
    if let Some(why) = slot_refusal(h.model(), |k| st.get(k).cloned(), slot) {
        return Err(format!("{why} Nothing was sent."));
    }
    let name = clean_name(&name);
    if name.is_empty() {
        return Err("A preset needs a name. Nothing was sent.".into());
    }
    let plan = planned(&h, &setup, &defaults_dir).await?;
    // The slot the unit played before: a store that does not verify must
    // not leave the unit on whatever the failed slot recalls (it can be the
    // unit's empty preset: no crossover).
    let prev = h
        .state()
        .int(&dspctl_client::session::PRESET_NUMBER)
        .filter(|n| (1..=i64::from(h.model().presets)).contains(n))
        .map(|n| n as u8);
    let mut last = None;
    for _ in 0..STORE_ATTEMPTS {
        let mut stored = plan.writes.clone();
        slot_writes(&mut stored);
        let r = sync::apply_store_verify_with(&h, &plan.writes, &stored, slot, Some(&name))
            .await
            .map_err(|e| format!("Save to preset {slot} failed: {e}"));
        match r {
            Ok(rep) if rep.ok() => {
                // Values the slot does not keep (off bands) back to the file's.
                let _ = sync::apply(&h, &plan.writes).await;
                return Ok(rep);
            }
            other => last = Some(other),
        }
    }
    if let Some(p) = prev.filter(|p| *p != slot) {
        let _ = h.recall_preset(p).await;
    }
    // Back to the preset's values live (the caller re-applies the session).
    let _ = sync::apply(&h, &plan.writes).await;
    last.unwrap_or_else(|| Err(format!("Save to preset {slot} failed.")))
}

/// Store attempts before Save gives up and returns to the previous preset.
const STORE_ATTEMPTS: usize = 3;

/// Set the unit's power-up preset (slot, or `sync::STARTUP_LAST`).
pub async fn set_startup(h: UnitHandle, slot: i64, read_only: bool) -> Result<i64, String> {
    if read_only || h.is_read_only() {
        return Err("The unit is connected read-only.".into());
    }
    sync::set_startup(&h, slot)
        .await
        .map_err(|e| format!("Setting the startup preset failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_proto::key::{MemberId, OUTPUT_BASE, StructId};
    use dspctl_proto::model::{MODELS, SBD44_D4};
    use dspctl_proto::setup::EngValue;

    /// Stand-in for a learned empty preset: generic values with the real
    /// unit's pair links.
    fn learned() -> Setup {
        let mut d = Setup::defaults(&SBD44_D4);
        d.name = Some("unit empty preset".into());
        for ch in ["in1", "in3", "out1", "out3"] {
            d.values.insert(format!("{ch}.link"), EngValue::Bool(true));
        }
        d.values.retain(|p, _| !p.starts_with("unit."));
        d
    }

    #[test]
    fn merge3_takes_each_side_and_lets_the_amp_win_conflicts() {
        let base = draft(
            "[meta]\nmodel = \"1_10_51\"\n[out1]\nlink = false\ngain = -3.0\n[out2]\ngain = -3.0\n[out3]\nlink = false\ngain = -3.0\n",
        );
        let local = draft(
            "[meta]\nmodel = \"1_10_51\"\n[out1]\nlink = false\ngain = -1.0\n[out2]\ngain = -3.0\n[out3]\nlink = false\ngain = -5.0\n",
        );
        let amp = draft(
            "[meta]\nmodel = \"1_10_51\"\n[out1]\nlink = false\ngain = -3.0\n[out2]\ngain = -2.0\n[out3]\nlink = false\ngain = -6.0\n",
        );
        let m = merge3(
            &SBD44_D4,
            &learned(),
            Some(&base.setup),
            &local.setup,
            &amp.setup,
        );
        let v = draft(&m.setup.to_toml(&SBD44_D4));
        let g = |ch: u8| {
            v.values()[&Key::new(StructId::GAIN, MemberId::GAIN, OUTPUT_BASE + ch, 0)].clone()
        };
        assert_eq!(g(0), Value::Int(-100), "local only");
        assert_eq!(g(1), Value::Int(-200), "amp only");
        assert_eq!(g(2), Value::Int(-600), "both: amp wins");
        assert_eq!(m.conflicts, ["out3.gain"]);
        assert!(m.local_only);
        // No base: the amp's copy is the base, local wins everywhere.
        let m = merge3(&SBD44_D4, &learned(), None, &local.setup, &amp.setup);
        assert!(m.from_amp.is_empty() && m.local_only);
    }

    #[test]
    fn save_keeps_comments_and_drops_session_values() {
        let old = "# header\n[meta]\nname = \"A\" # trailing\nslot = 7\n\n# outputs\n[out1]\ngain = -3.0 # why\nalign_delay = 15.0\n";
        let new = "[meta]\nname = \"A\"\nslot = 7\n\n[out1]\ngain = -6.0\n\n[out2]\ngain = 1.0\n";
        let m = merge_toml(old, new).unwrap();
        assert!(m.contains("# header"), "{m}");
        assert!(m.contains("# trailing"), "{m}");
        assert!(m.contains("# outputs"), "{m}");
        assert!(m.contains("gain = -6.0 # why"), "{m}");
        assert!(!m.contains("align_delay"), "{m}");
        assert!(m.contains("[out2]"), "{m}");
        let m = merge_toml("[a]\nf = 149 # keep\n", "[a]\nf = 149.0\n").unwrap();
        assert_eq!(m, "[a]\nf = 149 # keep\n");
        let d = draft("[meta]\nmodel = \"1_10_51\"\n[out2]\nalign_delay = 15.0\ngain = 1.0\n");
        assert!(!d.to_toml().contains("align_delay ="), "{}", d.to_toml());
    }

    fn draft(text: &str) -> Draft {
        let s = Setup::from_toml(text).unwrap();
        Draft::new(None, s, &SBD44_D4, learned(), Some(51023))
    }

    /// A small file for the test model, named through its skin id.
    fn tilt() -> String {
        format!(
            "[meta]\nname = \"Tilt\"\nmodel = {:?}\n[out1]\ngain = -3.0\nlink = false\n",
            skin_id(&SBD44_D4)
        )
    }

    fn gain(ch: u8) -> Key {
        Key::new(StructId::GAIN, MemberId::GAIN, ch, 0)
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dspctl-preset-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn view_is_learned_defaults_overlaid_with_the_file() {
        let d = draft(&tilt());
        assert_eq!(d.values().get(&gain(OUTPUT_BASE)), Some(&Value::Int(-300)));
        assert_eq!(d.values().get(&gain(OUTPUT_BASE + 1)), Some(&Value::Int(0)));
        assert_eq!(d.values().get(&link_key(0)), Some(&Value::Int(1)));
        assert_eq!(d.values().get(&link_key(OUTPUT_BASE)), Some(&Value::Int(0)));
        assert!(!d.is_dirty());
        assert_eq!(d.title(), "Preset: Tilt", "never saved: the preset name");
    }

    #[test]
    fn changes_list_edits_since_the_last_save() {
        let mut d = draft(&tilt());
        assert!(d.changes(10).is_empty());
        d.edit(gain(OUTPUT_BASE), Value::Int(-600)).unwrap();
        assert_eq!(
            d.changes(10),
            vec!["out1.gain: -3.00 dB -> -6.00 dB".to_string()]
        );
        let dir = temp_dir("changes");
        d.save_to(&dir.join("tilt.toml")).unwrap();
        assert!(d.changes(10).is_empty(), "saving resets the base");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_then_toml_roundtrip_keeps_meta_and_listing() {
        let mut d = draft(&tilt());
        let changed = d.edit(gain(OUTPUT_BASE), Value::Int(-450)).unwrap();
        assert_eq!(
            changed,
            vec![(gain(OUTPUT_BASE), Value::Int(-450))],
            "out1+2 unlinked"
        );
        let peq = Key::new(StructId::PEQ, MemberId::GAIN, OUTPUT_BASE + 3, 0);
        d.edit(peq, Value::Int(-250)).unwrap();
        assert!(d.is_dirty());
        let dir = temp_dir("roundtrip");
        let p = dir.join("tilt.toml");
        d.save_to(&p).unwrap();
        assert!(!d.is_dirty());
        assert_eq!(d.title(), "Preset: tilt.toml");
        let back = Setup::from_toml(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(back.name.as_deref(), Some("Tilt"));
        assert_eq!(back.model, Some(skin_id(&SBD44_D4)));
        assert!(!back.partial);
        assert_eq!(back.values.get("out1.gain"), Some(&EngValue::Number(-4.5)));
        assert_eq!(back.values.get("out1.link"), Some(&EngValue::Bool(false)));
        // out4 is linked to out3 in the defaults: the edit went to both.
        assert_eq!(
            back.values.get("out4.peq.1.gain"),
            Some(&EngValue::Number(-2.5))
        );
        assert_eq!(
            back.values.get("out3.peq.1.gain"),
            Some(&EngValue::Number(-2.5))
        );
        // Only what the file listed or the user changed.
        assert_eq!(back.values.len(), 4, "{:?}", back.values.keys());
        let again = Draft::new(Some(p), back, &SBD44_D4, learned(), None);
        assert_eq!(again.values(), d.values());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn edits_are_clamped_like_the_unit() {
        let mut d = draft("[out1]\nlink = false\n");
        let lim = Key::new(StructId::LIMITER, MemberId::THRESHOLD, OUTPUT_BASE, 0);
        d.edit(lim, Value::Int(300)).unwrap();
        let c = d.edit(lim, Value::Int(2000)).unwrap();
        assert_eq!(c[0].1, Value::Int(1260), "output limiter cap +12.6 dB");
        assert_eq!(
            d.setup.values.get("out1.limiter.threshold"),
            Some(&EngValue::Number(12.6))
        );
        assert!(
            d.edit(
                Key::new(StructId::GLOBAL, MemberId::STARTUP_PRESET, 0, 0),
                Value::Int(3)
            )
            .is_err()
        );
        let name = Key::new(StructId::CHANNEL, MemberId::SHORT_NAME, 0, 0);
        let c = d
            .edit(name, Value::Str("Kick~Drum Left Long".into()))
            .unwrap();
        assert_eq!(c[0].1, Value::Str("KickDrum Left Lo".into()));
    }

    #[test]
    fn pull_replaces_the_file_with_the_unit() {
        let mut d = draft("[meta]\nname = \"Tilt\"\n[out1]\ngain = -3.0\n");
        let mut unit: HashMap<Key, Value> = d.values().clone();
        unit.insert(gain(OUTPUT_BASE), Value::Int(-1000));
        unit.insert(UNIT_NAME, Value::Str("Stage".into()));
        d.pull(&unit);
        assert!(d.is_dirty());
        assert_eq!(d.values().get(&gain(OUTPUT_BASE)), Some(&Value::Int(-1000)));
        assert_eq!(d.setup.name.as_deref(), Some("Tilt"));
        assert!(d.setup.values.keys().all(|p| !p.starts_with("unit.")));
        assert!(d.setup.values.len() > 800);
    }

    #[test]
    fn offline_open_refuses_without_learned_defaults() {
        let dir = temp_dir("nodefaults");
        let f = dir.join("p.toml");
        std::fs::write(&f, "[in1]\ngain = -6.0\n").unwrap();
        assert_eq!(Draft::open(&f, &dir).unwrap_err(), OpenError::NoModel);
        std::fs::write(
            &f,
            format!(
                "[meta]\nmodel = {:?}\n[in1]\ngain = -6.0\n",
                skin_id(&SBD44_D4)
            ),
        )
        .unwrap();
        let e = Draft::open(&f, &dir.join("defaults")).unwrap_err();
        assert!(matches!(e, OpenError::NoDefaults { .. }), "{e}");
        assert!(e.to_string().contains("never guesses defaults"));
        assert!(Draft::new_from_defaults(&SBD44_D4, &dir).is_err());
        // With a learned cache of the model it opens.
        let ddir = dir.join("defaults");
        std::fs::create_dir_all(&ddir).unwrap();
        std::fs::write(
            defaults::cache_file(&ddir, &SBD44_D4, 51023),
            learned().to_toml(&SBD44_D4),
        )
        .unwrap();
        let d = Draft::open(&f, &ddir).unwrap();
        assert_eq!(d.defaults_build, Some(51023));
        assert_eq!(d.values().get(&gain(0)), Some(&Value::Int(-600)));
        let n = Draft::new_from_defaults(&SBD44_D4, &ddir).unwrap();
        assert!(n.is_dirty() && n.setup.values.is_empty());
        // Unknown model.
        std::fs::write(&f, "[meta]\nmodel = \"9_9_9\"\n").unwrap();
        assert!(matches!(
            Draft::open(&f, &ddir),
            Err(OpenError::UnsupportedModel(_))
        ));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The offline path resolves the model through the registry and finds
    /// the defaults cache by that model's skin and build, for every model
    /// this build knows; no model is assumed.
    #[test]
    fn offline_open_goes_through_the_model_lookup() {
        let dir = temp_dir("lookup");
        for (i, m) in MODELS.iter().copied().enumerate() {
            let build = 1000 + i as i64;
            let mut learned = Setup::defaults(m);
            learned.values.retain(|p, _| !p.starts_with("unit."));
            std::fs::write(defaults::cache_file(&dir, m, build), learned.to_toml(m)).unwrap();
            let f = dir.join(format!("p{i}.toml"));
            std::fs::write(&f, format!("[meta]\nmodel = {:?}\n", skin_id(m))).unwrap();
            let d = Draft::open(&f, &dir).unwrap();
            assert!(std::ptr::eq(d.model, m), "{}", m.name);
            assert!(std::ptr::eq(
                model_of(&d.setup).unwrap(),
                model::by_skin_id(&skin_id(m)).unwrap()
            ));
            assert_eq!(d.defaults_build, Some(build));
            // Every channel of the model is in the view, by its iterators.
            for ch in m.channels() {
                for p in m.channel_params(ch) {
                    if d.path_of(&p.key)
                        .is_some_and(|path| learned.values.contains_key(path))
                    {
                        assert!(d.values().contains_key(&p.key), "{}", p.key);
                    }
                }
            }
            // Its skin matches its own units only.
            assert!(models_match(&d.setup, m, m.skin));
            let [a, b, c] = m.skin;
            assert!(!models_match(&d.setup, m, [a, b, c.wrapping_add(1)]));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn unit_of(d: &Draft) -> impl Fn(&Key) -> Option<Value> + '_ {
        |k| d.values().get(k).cloned()
    }

    #[test]
    fn check_lists_changes_links_first() {
        let unit_view = draft("");
        let file = draft("[out1]\nlink = false\ngain = -3.0\n[out2]\ngain = -6.0\n");
        let c = check(
            &file.setup,
            &SBD44_D4,
            SBD44_D4.skin,
            unit_of(&unit_view),
            Some(&learned()),
            false,
            Some(1),
        );
        assert!(c.can_send() && c.can_pull && !c.startup_last());
        let paths: Vec<&str> = c.changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["out1.link", "out1.gain", "out2.gain"]);
        assert!(c.diff_text(10).starts_with("out1.link: on -> off\n"));
    }

    #[test]
    fn check_refusals() {
        let unit_view = draft("");
        let unit = unit_of(&unit_view);
        // Model mismatch.
        let mut other = Setup::from_toml("[in1]\ngain = 0.0\n").unwrap();
        other.model = Some("9_9_9".into());
        let c = check(
            &other,
            &SBD44_D4,
            SBD44_D4.skin,
            &unit,
            Some(&learned()),
            false,
            None,
        );
        assert!(!c.can_send() && !c.can_pull);
        assert!(c.refusal.unwrap().contains("9_9_9"));
        // A unit reporting another skin.
        let ok = Setup::from_toml("[in1]\ngain = 0.0\n").unwrap();
        let [a, b, x] = SBD44_D4.skin;
        let c = check(
            &ok,
            &SBD44_D4,
            [a, b, x.wrapping_add(1)],
            &unit,
            Some(&learned()),
            false,
            None,
        );
        assert!(!c.can_send() && !c.can_pull);
        // Blocking issue (unknown parameter).
        let bad = Setup::from_toml("[out9]\ngain = 0.0\n").unwrap();
        let c = check(
            &bad,
            &SBD44_D4,
            SBD44_D4.skin,
            &unit,
            Some(&learned()),
            false,
            None,
        );
        assert!(c.refusal.unwrap().contains("out9.gain"));
        assert!(c.can_pull);
        // Read-only connection.
        let ok = Setup::from_toml("[in1]\ngain = -1.0\n").unwrap();
        let c = check(
            &ok,
            &SBD44_D4,
            SBD44_D4.skin,
            &unit,
            Some(&learned()),
            true,
            None,
        );
        assert!(c.refusal.unwrap().contains("read-only"));
        // Non-blocking issues are warnings; missing unit defaults are noted.
        let clamp = Setup::from_toml("[out1.limiter]\nthreshold = 20.0\n").unwrap();
        let c = check(
            &clamp,
            &SBD44_D4,
            SBD44_D4.skin,
            &unit,
            None,
            false,
            Some(252),
        );
        assert!(c.can_send());
        assert!(c.warnings.iter().any(|w| w.contains("out of range")));
        assert!(c.warnings.iter().any(|w| w.contains("not learned")));
        assert!(c.startup_last());
    }

    #[test]
    fn read_only_factory_slots_are_refused() {
        let vals = |ro: i64, level: u32| {
            move |k: &Key| {
                if *k == STARTUP_PRESET {
                    Some(Value::Int((ro << 8) | 1))
                } else if *k == dspctl_client::session::CURRENT_USER {
                    Some(Value::Int(i64::from(level)))
                } else {
                    None
                }
            }
        };
        assert!(slot_refusal(&SBD44_D4, vals(5, user::ADMIN), 3).is_some());
        assert!(slot_refusal(&SBD44_D4, vals(5, user::ADMIN), 6).is_none());
        assert!(slot_refusal(&SBD44_D4, vals(5, user::DEVELOPER), 3).is_none());
        assert!(slot_refusal(&SBD44_D4, vals(0, user::ADMIN), 0).is_some());
        assert!(slot_refusal(&SBD44_D4, vals(0, user::ADMIN), 101).is_some());
        assert_eq!(
            clean_name("  Party~ Night é long name!! "),
            "Party Night  lon"
        );
    }
}
