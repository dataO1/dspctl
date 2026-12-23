//! Target curves: named input EQs shared by presets.
//!
//! A target curve is the input PEQ, identical on every input. It lives in
//! `<preset folder>/curves/<name>.toml` as a partial setup file holding
//! `in1.peq.*`. A preset names its curve (`[meta] target`) and still carries
//! the bands on every input, because the unit only stores whole presets.
//! Saving a curve rewrites every preset that uses it.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use dspctl_proto::Key;
use dspctl_proto::key::OUTPUT_BASE;
use dspctl_proto::model::{self, Model};
use dspctl_proto::setup::{EngValue, Setup, skin_id};
use dspctl_proto::value::Value;

use crate::curves::{self, Band};
use crate::preset::Draft;

/// Input PEQ settings of one input, keyed `peq.<band>.<field>`.
pub type Bands = BTreeMap<String, EngValue>;

/// A curve to choose from: named (a file) or unnamed (found in a preset).
#[derive(Debug, Clone, PartialEq)]
pub struct Curve {
    /// File stem; `None`: an unnamed curve.
    pub name: Option<String>,
    /// Where an unnamed curve was found (preset name), for the list.
    pub source: String,
    pub path: Option<PathBuf>,
    pub bands: Bands,
}

impl Curve {
    pub fn label(&self) -> String {
        match &self.name {
            Some(n) => n.clone(),
            None => format!("Unnamed (from {})", self.source),
        }
    }
}

pub fn dir(preset_dir: &Path) -> PathBuf {
    preset_dir.join("curves")
}

/// The input PEQ of `input` (e.g. "in1") as curve bands.
pub fn bands_of(setup: &Setup, input: &str) -> Bands {
    let prefix = format!("{input}.peq.");
    setup
        .values
        .iter()
        .filter_map(|(p, v)| {
            p.strip_prefix(&prefix)
                .map(|r| (format!("peq.{r}"), v.clone()))
        })
        .collect()
}

/// Input names of a model ("in1".."inN").
fn inputs(model: &Model) -> Vec<String> {
    (1..=model.inputs).map(|i| format!("in{i}")).collect()
}

/// `setup` with `bands` on every input (other input PEQ values removed, so
/// unlisted bands reset to the defaults) and the curve name recorded.
pub fn apply(setup: &Setup, model: &Model, bands: &Bands, name: Option<&str>) -> Setup {
    let mut s = setup.clone();
    let ins = inputs(model);
    s.values
        .retain(|p, _| !ins.iter().any(|i| p.starts_with(&format!("{i}.peq."))));
    for i in &ins {
        for (k, v) in bands {
            s.values.insert(format!("{i}.{k}"), v.clone());
        }
    }
    s.target = name.map(str::to_string);
    s
}

/// The curve as a partial setup file (in1.peq.*).
fn to_setup(name: &str, model: &Model, bands: &Bands) -> Setup {
    Setup {
        name: Some(name.to_string()),
        values: bands
            .iter()
            .map(|(k, v)| (format!("in1.{k}"), v.clone()))
            .collect(),
        partial: true,
        model: Some(skin_id(model)),
        slot: None,
        target: None,
    }
}

/// Safe file stem for a curve name.
pub fn stem(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn save(
    preset_dir: &Path,
    model: &Model,
    name: &str,
    bands: &Bands,
) -> std::io::Result<PathBuf> {
    let d = dir(preset_dir);
    std::fs::create_dir_all(&d)?;
    let p = d.join(format!("{}.toml", stem(name)));
    let mut text = format!(
        "# Target curve \"{name}\": the input EQ of every preset that names it\n\
         # ([meta] target). Saving it in dspctl rewrites those presets.\n"
    );
    text.push_str(&to_setup(name, model, bands).to_toml(model));
    std::fs::write(&p, text)?;
    Ok(p)
}

/// Named curves in the folder (for `model`), by name.
pub fn named(preset_dir: &Path, model: &Model) -> Vec<Curve> {
    let mut v: Vec<Curve> = std::fs::read_dir(dir(preset_dir))
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .filter_map(|p| {
            let s = Setup::from_toml(&std::fs::read_to_string(&p).ok()?).ok()?;
            if s.model.as_deref().is_some_and(|m| m != skin_id(model)) {
                return None;
            }
            let name = s
                .name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .or_else(|| p.file_stem().map(|f| f.to_string_lossy().to_string()))?;
            Some(Curve {
                name: Some(name),
                source: String::new(),
                path: Some(p),
                bands: bands_of(&s, "in1"),
            })
        })
        .collect();
    v.sort_by_key(Curve::label);
    v
}

/// All curves to choose from: the named ones, then every distinct input EQ
/// of a preset that matches none of them (unnamed). `presets`: (preset
/// name, setup). Curves are compared on their resolved values.
pub fn all(
    preset_dir: &Path,
    model: &'static Model,
    defaults: &Setup,
    presets: &[(String, Setup)],
) -> Vec<Curve> {
    let mut out = named(preset_dir, model);
    let mut seen: Vec<HashMap<Key, Value>> = out
        .iter()
        .map(|c| resolved(model, defaults, &c.bands))
        .collect();
    for (pname, s) in presets {
        let b = bands_of(s, "in1");
        let r = resolved(model, defaults, &b);
        if seen.contains(&r) {
            continue;
        }
        seen.push(r);
        out.push(Curve {
            name: None,
            source: pname.clone(),
            path: None,
            bands: b,
        });
    }
    out
}

/// In 1's PEQ raw values for `bands` over the unit defaults.
pub fn resolved(model: &'static Model, defaults: &Setup, bands: &Bands) -> HashMap<Key, Value> {
    let empty = Setup {
        name: None,
        values: BTreeMap::new(),
        partial: false,
        model: Some(skin_id(model)),
        slot: None,
        target: None,
    };
    let s = apply(&empty, model, bands, None);
    let d = Draft::new(None, s, model, defaults.clone(), None);
    d.values()
        .iter()
        .filter(|(k, _)| k.struct_id == model::PEQ_GAIN.struct_id && k.channel == 0)
        .map(|(k, v)| (*k, v.clone()))
        .collect()
}

/// Whether `setup`'s input EQ (In 1) equals `bands` (resolved).
pub fn matches(model: &'static Model, defaults: &Setup, setup: &Setup, bands: &Bands) -> bool {
    resolved(model, defaults, &bands_of(setup, "in1")) == resolved(model, defaults, bands)
}

/// Response of the curve (dB) at log-spaced points 20 Hz..20 kHz.
pub fn response(
    model: &'static Model,
    defaults: &Setup,
    bands: &Bands,
    points: usize,
) -> Vec<(f64, f64)> {
    let r = resolved(model, defaults, bands);
    let get = |d: &model::ParamDef, b: u8| -> i64 {
        r.get(&Key::new(d.struct_id, d.member_id, 0, b))
            .and_then(Value::as_int)
            .unwrap_or(d.default)
    };
    let list: Vec<Band> = (0..model.peq_bands(0))
        .map(|b| Band {
            kind: get(&model::PEQ_TYPE, b) as u8,
            freq: get(&model::PEQ_FREQ, b) as f64,
            q: get(&model::PEQ_Q, b) as f64 / 10.0,
            gain_db: get(&model::PEQ_GAIN, b) as f64 / 100.0,
            on: get(&model::PEQ_ON, b) != 0,
        })
        .collect();
    curves::log_grid(points)
        .into_iter()
        .map(|f| (f, list.iter().map(|b| b.mag_db(f)).sum()))
        .collect()
}

/// A small preview: SVG path in a `w` x `h` box plus the y of 0 dB, the
/// highest and the lowest point and their values.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Preview {
    pub path: String,
    pub zero_y: f32,
    pub max_y: f32,
    pub min_y: f32,
    pub max_db: f32,
    pub min_db: f32,
}

pub fn preview(resp: &[(f64, f64)], w: f64, h: f64) -> Preview {
    let max = resp.iter().map(|p| p.1).fold(0.0_f64, f64::max);
    let min = resp.iter().map(|p| p.1).fold(0.0_f64, f64::min);
    let (top, bot) = (max + 1.0, min - 1.0);
    let y = |db: f64| (top - db) / (top - bot).max(0.1) * h;
    let n = resp.len().max(2) - 1;
    let mut path = String::new();
    for (i, (_, db)) in resp.iter().enumerate() {
        let x = i as f64 / n as f64 * w;
        path.push_str(&format!(
            "{}{x:.1} {:.1} ",
            if i == 0 { "M " } else { "L " },
            y(*db)
        ));
    }
    Preview {
        path: path.trim().to_string(),
        zero_y: y(0.0) as f32,
        max_y: y(max) as f32,
        min_y: y(min) as f32,
        max_db: max as f32,
        min_db: min as f32,
    }
}

/// Input PEQ keys of every input (for live writes and the input link).
pub fn is_input_peq(k: &Key) -> bool {
    k.channel < OUTPUT_BASE && k.struct_id == model::PEQ_GAIN.struct_id
}
