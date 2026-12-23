//! Human-editable setup files (TOML) in engineering units.
//!
//! A setup file lists parameter values by name, e.g.
//!
//! ```toml
//! [meta]
//! name = "DnB Garden"          # used as preset name when storing
//!
//! [in1]
//! gain = -6.0                  # dB
//! mute = false
//!
//! [out1.hpf]
//! freq = 35                    # Hz
//! type = "Linkwitz-Riley 24"
//! on = true
//!
//! [out1.peq.1]
//! type = "Bell"
//! freq = 127
//! q = 1.8
//! gain = -8.8
//! on = true
//!
//! [out1.limiter]
//! threshold = 9.5              # dB, output cap 12.6
//!
//! [out1.mixer]
//! in1 = 0.0                    # dB, -48 = off
//! ```
//!
//! A file describes the complete DSP setup: every channel parameter it does
//! not list is reset to the model default when it is applied, so a file
//! always produces the same sound whatever the unit had before. Unit-level
//! settings (`unit.*`: name, network, standby) and channel names are never
//! reset. `[meta] mode = "partial"` changes only the listed parameters.
//! `[meta] model = "1_10_51"` (skin id) refuses other models.
//!
//! Every parameter has a *path* (`out1.peq.1.freq`), see [`param_path`].

use std::collections::BTreeMap;

use crate::key::{Key, OUTPUT_BASE, StructId};
use crate::model::{Kind, Model, Param};
use crate::value::Value;

/// One parameter value as written in a setup file.
#[derive(Debug, Clone, PartialEq)]
pub enum EngValue {
    Number(f64),
    Bool(bool),
    Text(String),
}

impl std::fmt::Display for EngValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngValue::Number(n) => write!(f, "{n}"),
            EngValue::Bool(b) => write!(f, "{b}"),
            EngValue::Text(s) => write!(f, "{s:?}"),
        }
    }
}

/// A parsed setup: parameter path → value, in file order of paths.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Setup {
    pub name: Option<String>,
    pub values: BTreeMap<String, EngValue>,
    /// Only the listed parameters are changed (`[meta] mode = "partial"`).
    pub partial: bool,
    /// Skin id the file was made for (`[meta] model`), e.g. "1_10_51".
    pub model: Option<String>,
    /// Preset slot of the unit this file is bound to (`[meta] slot`).
    pub slot: Option<u8>,
    /// Named target curve (input EQ) this preset uses (`[meta] target`).
    /// The input PEQ values stay in the file too: the unit stores them.
    pub target: Option<String>,
}

/// Skin id of a model as written in setup files, e.g. "1_10_51".
pub fn skin_id(model: &Model) -> String {
    let [a, b, c] = model.skin;
    format!("{a}_{b}_{c}")
}

/// Channel-pair links go first: while a pair is linked the unit copies every
/// write to one channel onto its partner (an empty preset links In 1+2, In
/// 3+4, Out 1+2 and Out 3+4), so writing values before unlinking would
/// overwrite the partner. Stable: the rest keeps its order.
pub fn links_first(writes: &mut [Write]) {
    writes.sort_by_key(|w| !w.path.ends_with(".link"));
}

/// Parameters a complete setup resets when the file does not list them:
/// channel parameters except names. Unit settings stay as they are, and so
/// do the `comp.*` members: they share compressor block 0 with the limiter
/// and the unit derives them from the limiter (ratio 25.5, hold 0, release =
/// limiter release; measured 2026-12-21). A default there detunes the
/// limiter until the next preset recall.
fn resettable(path: &str, p: &Param) -> bool {
    !path.starts_with("unit.") && !path.contains(".comp.") && !matches!(p.def.kind, Kind::Text(_))
}

/// Problem found while resolving a setup against a model.
#[derive(Debug, Clone, PartialEq)]
pub enum Issue {
    UnknownPath(String),
    WrongType {
        path: String,
        expected: String,
    },
    Clamped {
        path: String,
        requested: String,
        applied: String,
    },
    ReadOnly(String),
    /// The file names a different model (`[meta] model`).
    WrongModel {
        file: String,
        unit: String,
    },
    /// Value representable only to the wire resolution (e.g. Q in 0.1 steps).
    Rounded {
        path: String,
        requested: String,
        applied: String,
    },
    /// A dependent value was added or changed (e.g. shelf Q >= 3).
    Adjusted {
        path: String,
        note: String,
    },
}

impl std::fmt::Display for Issue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Issue::UnknownPath(p) => write!(f, "{p}: unknown parameter"),
            Issue::WrongType { path, expected } => write!(f, "{path}: expected {expected}"),
            Issue::Clamped {
                path,
                requested,
                applied,
            } => write!(
                f,
                "{path}: {requested} is out of range, would apply {applied}"
            ),
            Issue::ReadOnly(p) => write!(f, "{p}: read-only"),
            Issue::WrongModel { file, unit } => {
                write!(f, "file is for model {file}, this unit is {unit}")
            }
            Issue::Rounded {
                path,
                requested,
                applied,
            } => write!(
                f,
                "{path}: {requested} rounds to {applied} (wire resolution)"
            ),
            Issue::Adjusted { path, note } => write!(f, "{path}: {note}"),
        }
    }
}

/// A write resolved from a setup file.
#[derive(Debug, Clone, PartialEq)]
pub struct Write {
    pub path: String,
    pub param: Param,
    pub value: Value,
    /// Not in the file: reset to the model default (complete setups).
    pub default: bool,
}

fn channel_label(ch: u8) -> String {
    if ch >= OUTPUT_BASE {
        format!("out{}", ch - OUTPUT_BASE + 1)
    } else {
        format!("in{}", ch + 1)
    }
}

/// Path of a parameter in setup files, e.g. `out1.peq.3.freq`, `in2.gain`,
/// `out1.mixer.in4`, `unit.name`. `None` for parameters that are not part of
/// setups (read-only values, commands, preset selection).
pub fn param_path(p: &Param) -> Option<String> {
    if matches!(p.def.kind, Kind::ReadOnly | Kind::Command) {
        return None;
    }
    let id = p.def.id;
    if let Some(rest) = id.strip_prefix("unit.") {
        return match rest {
            "login" => None,
            r => Some(format!("unit.{r}")),
        };
    }
    if id.starts_with("preset.") {
        return None;
    }
    let ch = channel_label(p.key.channel);
    let (group, member) = id
        .split_once('.')
        .map(|(g, m)| (g, Some(m)))
        .unwrap_or((id, None));
    Some(match (group, member) {
        ("peq", Some(m)) => format!("{ch}.peq.{}.{m}", p.key.index + 1),
        ("blc", Some(m)) => {
            let band = if p.key.struct_id == StructId::PEQ {
                p.key.index - Model::BLC_PEQ_BASE + 1
            } else {
                p.key.index
            };
            format!("{ch}.blc.{band}.{m}")
        }
        ("mixer", None) => format!("{ch}.mixer.in{}", p.key.index + 1),
        (g, Some(m)) => format!("{ch}.{g}.{m}"),
        (g, None) => format!("{ch}.{g}"),
    })
}

/// All settable parameters of a model with their paths.
pub fn paths(model: &Model) -> Vec<(String, Param)> {
    let mut v: Vec<(String, Param)> = Vec::new();
    for p in model.global_params() {
        if let Some(path) = param_path(&p) {
            v.push((path, p));
        }
    }
    for ch in model.channels() {
        for p in model.channel_params(ch) {
            if let Some(path) = param_path(&p) {
                v.push((path, p));
            }
        }
    }
    v
}

/// Raw wire value → engineering value for a parameter.
pub fn to_eng(p: &Param, v: &Value) -> Option<EngValue> {
    Some(match (p.def.kind, v) {
        (Kind::Text(_), Value::Str(s)) => EngValue::Text(s.trim_end().to_string()),
        (Kind::Bool, Value::Int(i)) => EngValue::Bool(*i != 0),
        (Kind::Enum(opts), Value::Int(i)) => EngValue::Text(
            opts.iter()
                .find(|(c, _)| c == i)
                .map(|(_, n)| n.to_string())
                .unwrap_or_else(|| i.to_string()),
        ),
        (Kind::Number { scale, .. }, Value::Int(i)) => EngValue::Number(*i as f64 / scale),
        _ => return None,
    })
}

/// Engineering value → raw wire value (clamped). Errors describe the
/// expected type.
pub fn to_raw(p: &Param, v: &EngValue) -> Result<Value, String> {
    match (p.def.kind, v) {
        (Kind::Text(n), EngValue::Text(s)) => Ok(Value::Str(s.chars().take(n).collect())),
        (Kind::Bool, EngValue::Bool(b)) => Ok(Value::Int(i64::from(*b))),
        (Kind::Bool, EngValue::Number(n)) if *n == 0.0 || *n == 1.0 => Ok(Value::Int(*n as i64)),
        (Kind::Enum(opts), EngValue::Text(s)) => opts
            .iter()
            .find(|(_, name)| name.eq_ignore_ascii_case(s.trim()))
            .map(|(c, _)| Value::Int(*c))
            .ok_or_else(|| {
                format!(
                    "one of {}",
                    opts.iter()
                        .map(|(_, n)| format!("{n:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }),
        (Kind::Number { .. }, EngValue::Number(n)) => Ok(Value::Int(p.def.to_raw(*n))),
        (Kind::Number { unit, .. }, _) => Err(format!("a number ({})", unit.suffix())),
        (Kind::Bool, _) => Err("true or false".into()),
        (Kind::Text(n), _) => Err(format!("text (max {n} characters)")),
        (Kind::Enum(opts), _) => Err(format!(
            "one of {}",
            opts.iter()
                .map(|(_, n)| format!("{n:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        _ => Err("not settable".into()),
    }
}

fn flatten(
    prefix: &str,
    t: &toml::Table,
    out: &mut BTreeMap<String, EngValue>,
    errors: &mut Vec<String>,
) {
    for (k, v) in t {
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            toml::Value::Table(t) => flatten(&path, t, out, errors),
            toml::Value::Float(f) => {
                out.insert(path, EngValue::Number(*f));
            }
            toml::Value::Integer(i) => {
                out.insert(path, EngValue::Number(*i as f64));
            }
            toml::Value::Boolean(b) => {
                out.insert(path, EngValue::Bool(*b));
            }
            toml::Value::String(s) => {
                out.insert(path, EngValue::Text(s.clone()));
            }
            other => errors.push(format!("{path}: unsupported value {other}")),
        }
    }
}

impl Setup {
    /// Parse a setup file. Dotted keys and nested tables are equivalent.
    pub fn from_toml(text: &str) -> Result<Self, String> {
        let table: toml::Table = text.parse().map_err(|e: toml::de::Error| e.to_string())?;
        let mut name = None;
        let mut values = BTreeMap::new();
        let mut errors = Vec::new();
        let mut partial = false;
        let mut model = None;
        let mut slot = None;
        let mut target = None;
        for (k, v) in &table {
            if k == "meta" {
                if let Some(n) = v.get("name").and_then(|n| n.as_str()) {
                    name = Some(n.to_string());
                }
                match v.get("mode").map(|m| m.as_str()) {
                    None | Some(Some("complete")) => {}
                    Some(Some("partial")) => partial = true,
                    Some(other) => errors.push(format!(
                        "meta.mode: {}: expected \"complete\" or \"partial\"",
                        other.unwrap_or("not a string")
                    )),
                }
                if let Some(m) = v.get("model").and_then(|m| m.as_str()) {
                    model = Some(m.to_string());
                }
                if let Some(t) = v.get("target").and_then(|t| t.as_str())
                    && !t.trim().is_empty()
                {
                    target = Some(t.to_string());
                }
                match v.get("slot").map(|s| s.as_integer()) {
                    None => {}
                    Some(Some(n)) if (1..=255).contains(&n) => slot = Some(n as u8),
                    Some(_) => {
                        errors.push("meta.slot: expected a preset slot number (1-255)".into())
                    }
                }
                continue;
            }
            match v {
                toml::Value::Table(t) => flatten(k, t, &mut values, &mut errors),
                _ => errors.push(format!(
                    "{k}: top-level keys must be sections like [in1], [out2.peq.1], [unit]"
                )),
            }
        }
        if errors.is_empty() {
            Ok(Setup {
                name,
                values,
                partial,
                model,
                slot,
                target,
            })
        } else {
            Err(errors.join("\n"))
        }
    }

    /// Render as TOML, grouped into sections.
    pub fn to_toml(&self, model: &Model) -> String {
        let mut out = String::new();
        out.push_str(&format!("# dspctl setup for {}\n", model.name));
        out.push_str("# Units: gain/threshold dB, freq Hz, delay ms, align_delay cm, times ms, q and ratio plain.\n");
        out.push_str(
            "# Complete: applying resets every channel parameter not listed here to its\n",
        );
        out.push_str(
            "# default (unit settings and channel names excepted). For a file that only\n",
        );
        out.push_str("# changes what it lists, set mode = \"partial\".\n\n");
        out.push_str("[meta]\n");
        out.push_str(&format!(
            "name = {:?}\n",
            self.name.clone().unwrap_or_default()
        ));
        out.push_str(&format!(
            "model = {:?}\n",
            self.model.clone().unwrap_or_else(|| skin_id(model))
        ));
        if let Some(n) = self.slot {
            out.push_str(&format!("slot = {n}\n"));
        }
        if let Some(t) = &self.target {
            out.push_str(&format!("target = {t:?}\n"));
        }
        if self.partial {
            out.push_str("mode = \"partial\"\n");
        }
        // Group by section = path without its last component.
        let mut sections: Vec<(String, Vec<(String, &EngValue)>)> = Vec::new();
        let order: Vec<String> = paths(model).into_iter().map(|(p, _)| p).collect();
        let mut ordered: Vec<&String> = self.values.keys().collect();
        ordered.sort_by_key(|p| order.iter().position(|o| o == *p).unwrap_or(usize::MAX));
        for path in ordered {
            let v = &self.values[path];
            let (section, key) = path.rsplit_once('.').unwrap_or(("", path));
            match sections.iter_mut().find(|(s, _)| s == section) {
                Some((_, items)) => items.push((key.to_string(), v)),
                None => sections.push((section.to_string(), vec![(key.to_string(), v)])),
            }
        }
        for (section, items) in sections {
            out.push_str(&format!("\n[{section}]\n"));
            for (k, v) in items {
                let text = match v {
                    EngValue::Number(n) if n.fract() == 0.0 => format!("{n:.1}"),
                    EngValue::Number(n) => format!("{}", (n * 1000.0).round() / 1000.0),
                    EngValue::Bool(b) => b.to_string(),
                    EngValue::Text(s) => format!("{s:?}"),
                };
                out.push_str(&format!("{k} = {text}\n"));
            }
        }
        out
    }

    /// Build a setup from raw values (e.g. a unit's state).
    pub fn from_values(model: &Model, values: &BTreeMap<Key, Value>, name: Option<String>) -> Self {
        let mut out = BTreeMap::new();
        for (path, p) in paths(model) {
            if let Some(v) = values.get(&p.key).and_then(|v| to_eng(&p, v)) {
                out.insert(path, v);
            }
        }
        Setup {
            name,
            values: out,
            partial: false,
            model: Some(skin_id(model)),
            slot: None,
            target: None,
        }
    }

    /// Generic model defaults as a setup (an offline template). A unit's own
    /// defaults differ per model and channel; complete setups are applied
    /// against those (see [`Setup::fill_defaults`]).
    pub fn defaults(model: &Model) -> Self {
        let mut out = BTreeMap::new();
        for (path, p) in paths(model) {
            let raw = match p.def.kind {
                Kind::Text(_) => Value::Str(String::new()),
                _ => Value::Int(p.def.default),
            };
            if let Some(v) = to_eng(&p, &raw) {
                out.insert(path, v);
            }
        }
        Setup {
            name: Some("template".into()),
            values: out,
            partial: false,
            model: Some(skin_id(model)),
            slot: None,
            target: None,
        }
    }

    /// Resolve against a model: writes to perform plus issues found.
    /// Unknown paths and type errors are issues and produce no write;
    /// out-of-range numbers are clamped and reported. Only the listed
    /// parameters; a complete setup adds its resets with
    /// [`Setup::fill_defaults`].
    pub fn resolve(&self, model: &Model) -> (Vec<Write>, Vec<Issue>) {
        let all = paths(model);
        let index: BTreeMap<String, Param> = all.iter().cloned().collect();
        let mut writes = Vec::new();
        let mut issues = Vec::new();
        if let Some(m) = &self.model
            && *m != skin_id(model)
        {
            issues.push(Issue::WrongModel {
                file: m.clone(),
                unit: skin_id(model),
            });
            return (writes, issues);
        }
        for (path, v) in &self.values {
            let Some(p) = index.get(path) else {
                issues.push(Issue::UnknownPath(path.clone()));
                continue;
            };
            match to_raw(p, v) {
                Ok(value) => {
                    if let (EngValue::Number(req), Value::Int(raw)) = (v, &value) {
                        let applied = p.def.to_eng(*raw);
                        if (applied - req).abs() > 1e-9 && matches!(p.def.kind, Kind::Number { .. })
                        {
                            let (min, max) = match p.def.kind {
                                Kind::Number { min, max, .. } => {
                                    (p.def.to_eng(min), p.def.to_eng(max))
                                }
                                _ => (applied, applied),
                            };
                            let (requested, applied) = (req.to_string(), p.def.display(*raw));
                            if *req < min || *req > max {
                                issues.push(Issue::Clamped {
                                    path: path.clone(),
                                    requested,
                                    applied,
                                });
                            } else {
                                issues.push(Issue::Rounded {
                                    path: path.clone(),
                                    requested,
                                    applied,
                                });
                            }
                        }
                    }
                    writes.push(Write {
                        path: path.clone(),
                        param: *p,
                        value,
                        default: false,
                    });
                }
                Err(expected) => issues.push(Issue::WrongType {
                    path: path.clone(),
                    expected,
                }),
            }
        }
        shelf_q(&index, &mut writes, &mut issues);
        links_first(&mut writes);
        (writes, issues)
    }

    /// For a complete setup, add a write for every resettable parameter the
    /// file does not list, with the value from `unit_defaults`: the unit's
    /// own empty preset, learned from the unit (see dspctl_client::defaults).
    /// Parameters the defaults do not cover are left alone. No-op for
    /// partial setups.
    pub fn fill_defaults(&self, model: &Model, unit_defaults: &Setup, writes: &mut Vec<Write>) {
        if self.partial {
            return;
        }
        for (path, p) in paths(model) {
            if self.values.contains_key(&path)
                || writes.iter().any(|w| w.path == path)
                || !resettable(&path, &p)
            {
                continue;
            }
            if let Some(value) = unit_defaults
                .values
                .get(&path)
                .and_then(|v| to_raw(&p, v).ok())
            {
                writes.push(Write {
                    path,
                    param: p,
                    value,
                    default: true,
                });
            }
        }
        links_first(writes);
    }
}

/// Shelving filters define Q as a slope; the unit accepts 3..25 and the
/// vendor UI writes Q = 3.0 whenever a shelf is selected with a lower Q.
fn shelf_q(index: &BTreeMap<String, Param>, writes: &mut Vec<Write>, issues: &mut Vec<Issue>) {
    use crate::key::filter;
    let shelves: Vec<String> = writes
        .iter()
        .filter(|w| w.path.ends_with(".type") && w.path.contains(".peq."))
        .filter(|w| matches!(w.value, Value::Int(v) if v == i64::from(filter::LOW_SHELF) || v == i64::from(filter::HIGH_SHELF)))
        .map(|w| w.path.trim_end_matches(".type").to_string())
        .collect();
    for band in shelves {
        let qpath = format!("{band}.q");
        match writes.iter_mut().find(|w| w.path == qpath) {
            Some(w) => {
                if let Value::Int(q) = w.value
                    && q < 30
                {
                    w.value = Value::Int(30);
                    issues.push(Issue::Adjusted {
                        path: qpath,
                        note: "shelf Q raised to 3.0 (unit minimum for shelves)".into(),
                    });
                }
            }
            None => {
                if let Some(p) = index.get(&qpath) {
                    writes.push(Write {
                        path: qpath.clone(),
                        param: *p,
                        value: Value::Int(30),
                        default: false,
                    });
                    issues.push(Issue::Adjusted {
                        path: qpath,
                        note:
                            "shelf without q: writing 3.0 (set it explicitly to choose the slope)"
                                .into(),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::{MemberId, StructId};
    use crate::model::SBD44_D4;

    #[test]
    fn paths_are_unique_and_readable() {
        let all = paths(&SBD44_D4);
        let mut names: Vec<&String> = all.iter().map(|(p, _)| p).collect();
        let n = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), n);
        for want in [
            "in1.gain",
            "out1.peq.10.freq",
            "in1.peq.15.q",
            "out2.mixer.in4",
            "out1.hpf.type",
            "in3.blc.4.threshold",
            "out1.limiter.threshold",
            "unit.name",
            "out4.align_delay",
        ] {
            assert!(names.iter().any(|p| *p == want), "missing {want}");
        }
    }

    #[test]
    fn parse_resolve_example() {
        let text = r#"
            [meta]
            name = "DnB Garden"
            [in1]
            gain = -6
            mute = false
            [out1.hpf]
            freq = 35
            type = "linkwitz-riley 24"
            on = true
            [out1.peq.1]
            type = "Bell"
            freq = 127.7
            q = 1.8
            gain = -8.8
            [out1.limiter]
            threshold = 20
            [out1.mixer]
            in1 = 0
            [out9]
            gain = 0
        "#;
        let s = Setup::from_toml(text).unwrap();
        assert_eq!(s.name.as_deref(), Some("DnB Garden"));
        let (writes, issues) = s.resolve(&SBD44_D4);
        let get = |path: &str| {
            writes
                .iter()
                .find(|w| w.path == path)
                .map(|w| (w.param.key, w.value.clone()))
        };
        assert_eq!(
            get("in1.gain"),
            Some((
                Key::new(StructId::GAIN, MemberId::GAIN, 0, 0),
                Value::Int(-600)
            ))
        );
        assert_eq!(get("out1.hpf.type").unwrap().1, Value::Int(0x23));
        assert_eq!(
            get("out1.peq.1.freq"),
            Some((
                Key::new(StructId::PEQ, MemberId::FREQ, 128, 0),
                Value::Int(128)
            ))
        );
        assert_eq!(get("out1.peq.1.q").unwrap().1, Value::Int(18));
        assert_eq!(get("out1.peq.1.gain").unwrap().1, Value::Int(-880));
        assert_eq!(get("out1.limiter.threshold").unwrap().1, Value::Int(1260));
        assert_eq!(
            get("out1.mixer.in1"),
            Some((
                Key::new(StructId::MIXER, MemberId::GAIN, 128, 0),
                Value::Int(0)
            ))
        );
        assert!(issues.contains(&Issue::UnknownPath("out9.gain".into())));
        assert!(
            issues.iter().any(
                |i| matches!(i, Issue::Clamped { path, .. } if path == "out1.limiter.threshold")
            )
        );
    }

    #[test]
    fn complete_setup_resets_unlisted_from_unit_defaults() {
        let m = &SBD44_D4;
        // Stand-in for a learned empty preset: per-channel values that differ
        // from the generic model defaults.
        let mut unit = Setup::defaults(m);
        unit.values.insert(
            "in1.input_select".into(),
            EngValue::Text("Analog 1+2".into()),
        );
        unit.values.insert(
            "out1.blc.1.type".into(),
            EngValue::Text("Full range".into()),
        );
        let s = Setup::from_toml("[out4.peq.1]\ngain = -9.0\n").unwrap();
        assert!(!s.partial);
        let (mut writes, issues) = s.resolve(m);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(writes.len(), 1);
        s.fill_defaults(m, &unit, &mut writes);
        let get = |p: &str| writes.iter().find(|w| w.path == p);
        assert!(!get("out4.peq.1.gain").unwrap().default);
        let sel = get("in1.input_select").unwrap();
        assert!(sel.default);
        assert_eq!(sel.value, Value::Int(0x21 /* Analog 1+2 */));
        assert!(get("out4.peq.4.on").unwrap().default);
        // Never reset: unit settings, channel names, limiter-derived comp.
        assert!(writes.iter().all(|w| !w.path.starts_with("unit.")));
        assert!(get("out4.name").is_none());
        assert!(get("out1.comp.ratio").is_none());
        let n = paths(m)
            .iter()
            .filter(|(p, prm)| resettable(p, prm))
            .count();
        assert_eq!(writes.len(), n);
        // Partial: nothing added.
        let p = Setup::from_toml("[meta]\nmode = \"partial\"\n").unwrap();
        let mut w = Vec::new();
        p.fill_defaults(m, &unit, &mut w);
        assert!(w.is_empty());
    }

    #[test]
    fn partial_setup_writes_only_listed() {
        let s =
            Setup::from_toml("[meta]\nmode = \"partial\"\n[out4.peq.1]\ngain = -9.0\n").unwrap();
        assert!(s.partial);
        let (writes, _) = s.resolve(&SBD44_D4);
        assert_eq!(writes.len(), 1);
        assert!(Setup::from_toml("[meta]\nmode = \"absolute\"\n").is_err());
    }

    #[test]
    fn wrong_model_is_refused() {
        let s = Setup::from_toml("[meta]\nmodel = \"1_2_3\"\n[in1]\ngain = 0\n").unwrap();
        let (writes, issues) = s.resolve(&SBD44_D4);
        assert!(writes.is_empty());
        assert!(matches!(issues[0], Issue::WrongModel { .. }));
        let ok = Setup::from_toml(&format!("[meta]\nmodel = {:?}\n", skin_id(&SBD44_D4))).unwrap();
        assert!(ok.resolve(&SBD44_D4).1.is_empty());
    }

    #[test]
    fn wrong_types_are_reported() {
        let s =
            Setup::from_toml("[in1]\ngain = \"loud\"\nmute = 3\n[out1.peq.1]\ntype = \"Wobble\"\n")
                .unwrap();
        let (writes, issues) = s.resolve(&SBD44_D4);
        assert!(writes.is_empty());
        assert_eq!(issues.len(), 3);
    }

    #[test]
    fn slot_roundtrips_and_is_validated() {
        let s = Setup::from_toml("[meta]\nname = \"A\"\nslot = 7\n").unwrap();
        assert_eq!(s.slot, Some(7));
        let back = Setup::from_toml(&s.to_toml(&SBD44_D4)).unwrap();
        assert_eq!(back.slot, Some(7));
        assert_eq!(Setup::from_toml("[meta]\n").unwrap().slot, None);
        for bad in ["0", "256", "\"7\"", "1.5"] {
            assert!(
                Setup::from_toml(&format!("[meta]\nslot = {bad}\n")).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn template_roundtrips() {
        let t = Setup::defaults(&SBD44_D4);
        let text = t.to_toml(&SBD44_D4);
        let back = Setup::from_toml(&text).unwrap();
        assert_eq!(back.values.len(), t.values.len());
        let (writes, issues) = back.resolve(&SBD44_D4);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(writes.len(), t.values.len());
    }
}
