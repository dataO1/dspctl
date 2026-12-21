//! Parameter helpers for the UI: id encoding, fader mapping, step sizes,
//! value entry parsing and display overrides on top of `ParamDef`.

use std::collections::HashMap;

use dspctl_proto::key::{Key, MemberId, StructId};
use dspctl_proto::model::{self, Kind, Model, ParamDef, Unit};

/// Speed of sound used for delay <-> distance conversion.
pub const SPEED_OF_SOUND: f64 = 343.0;

/// Encode a key as a positive i32 for the UI (struct ids are < 128).
pub fn encode(k: &Key) -> i32 {
    (i32::from(k.struct_id.0) << 24)
        | (i32::from(k.member_id.0) << 16)
        | (i32::from(k.channel) << 8)
        | i32::from(k.index)
}

pub fn decode(id: i32) -> Option<Key> {
    if id < 0 {
        return None;
    }
    let u = id as u32;
    Some(Key::new(
        StructId((u >> 24) as u8),
        MemberId((u >> 16) as u8),
        (u >> 8) as u8,
        u as u8,
    ))
}

/// Key -> descriptor lookup for one model (the model's own lookup scans).
pub struct Registry {
    pub model: &'static Model,
    defs: HashMap<Key, &'static ParamDef>,
}

impl Registry {
    pub fn new(model: &'static Model) -> Self {
        let mut defs: HashMap<Key, &'static ParamDef> = model
            .all_params()
            .into_iter()
            .map(|p| (p.key, p.def))
            .collect();
        for k in model.preset_name_keys() {
            defs.insert(k, &model::PRESET_NAME);
        }
        Self { model, defs }
    }

    pub fn def(&self, k: &Key) -> Option<&'static ParamDef> {
        self.defs.get(k).copied()
    }
}

/// Whether a fader over this parameter should be logarithmic.
pub fn is_log(def: &ParamDef) -> bool {
    match def.kind {
        Kind::Number {
            min,
            max,
            log,
            unit,
            ..
        } => log || unit == Unit::Q || (min > 0 && max / min.max(1) >= 100),
        _ => false,
    }
}

fn range(def: &ParamDef) -> Option<(i64, i64)> {
    match def.kind {
        Kind::Number { min, max, .. } => Some((min, max)),
        _ => None,
    }
}

pub fn frac_of(def: &ParamDef, raw: i64) -> f32 {
    let Some((min, max)) = range(def) else {
        return 0.0;
    };
    if max <= min {
        return 0.0;
    }
    let r = raw.clamp(min, max) as f64;
    let f = if is_log(def) {
        (r / min as f64).ln() / (max as f64 / min as f64).ln()
    } else {
        (r - min as f64) / (max - min) as f64
    };
    f.clamp(0.0, 1.0) as f32
}

/// Round a raw value to a sensible resolution for this parameter.
pub fn snap(def: &ParamDef, raw: f64) -> i64 {
    let Kind::Number {
        min,
        max,
        scale,
        unit,
        ..
    } = def.kind
    else {
        return raw.round() as i64;
    };
    let v = match unit {
        Unit::Hz => sig3(raw),
        Unit::Db if def.struct_id == StructId::MIXER => (raw / 50.0).round() * 50.0,
        Unit::Db if scale >= 100.0 => (raw / 10.0).round() * 10.0,
        Unit::Ms if scale >= 1000.0 => (raw / 10.0).round() * 10.0,
        Unit::Ms => sig3(raw),
        Unit::Minutes => (raw / 60000.0).round() * 60000.0,
        _ => raw.round(),
    };
    (v as i64).clamp(min, max)
}

fn sig3(v: f64) -> f64 {
    if v <= 0.0 {
        return v.round();
    }
    let mag = 10f64.powf(v.log10().floor() - 2.0).max(1.0);
    (v / mag).round() * mag
}

pub fn raw_of_frac(def: &ParamDef, frac: f64) -> i64 {
    let Some((min, max)) = range(def) else {
        return def.default;
    };
    let f = frac.clamp(0.0, 1.0);
    let raw = if is_log(def) {
        min as f64 * (max as f64 / min as f64).powf(f)
    } else {
        min as f64 + f * (max - min) as f64
    };
    if f >= 1.0 {
        return max;
    }
    if f <= 0.0 {
        return min;
    }
    snap(def, raw)
}

/// Like [`raw_of_frac`], but `fine` keeps the full wire resolution
/// (e.g. 0.01 dB instead of 0.1 dB).
pub fn raw_of_frac_res(def: &ParamDef, frac: f64, fine: bool) -> i64 {
    if !fine {
        return raw_of_frac(def, frac);
    }
    let Some((min, max)) = range(def) else {
        return def.default;
    };
    let f = frac.clamp(0.0, 1.0);
    let raw = if is_log(def) {
        min as f64 * (max as f64 / min as f64).powf(f)
    } else {
        min as f64 + f * (max - min) as f64
    };
    (raw.round() as i64).clamp(min, max)
}

/// One step up (`dir > 0`) or down.
pub fn nudge(def: &ParamDef, raw: i64, dir: i32) -> i64 {
    let Kind::Number {
        min,
        max,
        scale,
        unit,
        ..
    } = def.kind
    else {
        return raw;
    };
    let up = dir > 0;
    let lin = |step: i64| if up { raw + step } else { raw - step };
    let mul = |f: f64| {
        let n = if up {
            (raw as f64 * f).round() as i64
        } else {
            (raw as f64 / f).round() as i64
        };
        if n == raw { lin(1) } else { n }
    };
    let n = match unit {
        // Channel and mixer gain 0.5 dB, EQ gain and thresholds 0.1 dB.
        Unit::Db if matches!(def.struct_id, StructId::GAIN | StructId::MIXER) => {
            lin((50.0 * scale / 100.0).max(1.0) as i64)
        }
        Unit::Db => lin((10.0 * scale / 100.0).max(1.0) as i64),
        Unit::Hz => mul(2f64.powf(1.0 / 12.0)),
        Unit::Q => lin(1),
        Unit::Ms if scale >= 1000.0 => lin(10),
        Unit::Ms => mul(1.2),
        Unit::Minutes => lin(60000),
        Unit::Ratio => {
            if raw < 50 || (!up && raw <= 50) {
                lin(1)
            } else {
                lin(5)
            }
        }
        _ => lin(1),
    };
    n.clamp(min, max)
}

/// Parse a typed value ("1k", "2.5 kHz", "-3 dB", "off", "120cm") into raw.
pub fn parse_entry(def: &ParamDef, s: &str) -> Result<i64, String> {
    let Kind::Number {
        min,
        max,
        scale,
        unit,
        ..
    } = def.kind
    else {
        return Err("not a number field".into());
    };
    let t = s.trim().to_ascii_lowercase().replace(',', ".");
    if t == "off" || t == "mute" {
        // End stop that means "off" for this parameter.
        return Ok(match (def.struct_id, unit) {
            (StructId::HPF, _) => min,
            (StructId::LPF, _) => max,
            (StructId::LIMITER, _) => max,
            _ => min,
        });
    }
    // "1k2" = 1.2k
    let t = match t.split_once('k') {
        Some((a, b))
            if !a.is_empty()
                && !b.is_empty()
                && b.chars().all(|c| c.is_ascii_digit())
                && a.chars().all(|c| c.is_ascii_digit()) =>
        {
            format!("{a}.{b}k")
        }
        _ => t,
    };
    let num_end = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(t.len());
    let (num, rest) = t.split_at(num_end);
    let rest = rest.trim();
    let mut v: f64 = num
        .parse()
        .map_err(|_| format!("cannot read \"{s}\" as a number"))?;
    if unit == Unit::Ms && scale >= 1000.0 {
        // Distance entry for delays.
        let m = match rest {
            "cm" => Some(v / 100.0),
            "mm" => Some(v / 1000.0),
            "m" => Some(v),
            "ft" | "'" => Some(v * 0.3048),
            "in" | "\"" => Some(v * 0.0254),
            _ => None,
        };
        if let Some(m) = m {
            v = m / SPEED_OF_SOUND * 1000.0;
        }
    }
    if rest.starts_with('k') {
        v *= 1000.0;
    }
    let raw = (v * scale).round();
    if !raw.is_finite() {
        return Err("invalid number".into());
    }
    Ok((raw as i64).clamp(min, max))
}

fn fmt_hz(hz: f64) -> String {
    if hz >= 10_000.0 {
        format!("{:.1} kHz", hz / 1000.0)
    } else if hz >= 1000.0 {
        format!("{:.2} kHz", hz / 1000.0)
    } else {
        format!("{hz:.0} Hz")
    }
}

/// Display text with the vendor's "off" end stops and friendlier units.
pub fn display(def: &ParamDef, key: &Key, raw: i64) -> String {
    let p = |d: &ParamDef| std::ptr::eq(def, d);
    if let Kind::Number { scale, unit, .. } = def.kind {
        if p(&model::GAIN) && raw <= -4800 {
            return "Off".into();
        }
        if p(&model::MIXER) && raw <= -4800 {
            return "off".into();
        }
        if p(&model::HPF_FREQ) && raw <= 19 {
            return "off (19 Hz)".into();
        }
        if p(&model::LPF_FREQ) && raw >= 20001 {
            return "off (20 kHz)".into();
        }
        if p(&model::LIM_THRESHOLD_IN) && raw >= 2400 {
            return "off (+24 dB)".into();
        }
        // The unit's fastest limiter attack is stored as 4; ALLControl shows
        // anything below 5 as "0" (child_unit.py). 5 is a real 5 ms attack.
        if p(&model::LIM_ATTACK) && raw < 5 {
            return "0 ms".into();
        }
        if p(&model::STANDBY_DELAY) && raw == 0 {
            return "never".into();
        }
        if unit == Unit::Hz {
            return fmt_hz(raw as f64 / scale);
        }
        if unit == Unit::Ms && scale < 1000.0 {
            let ms = raw as f64 / scale;
            return if ms >= 1000.0 {
                format!("{:.1} s", ms / 1000.0)
            } else {
                format!("{ms:.0} ms")
            };
        }
        if unit == Unit::Ms && scale >= 1000.0 {
            return format!("{:.2} ms", raw as f64 / scale);
        }
        if unit == Unit::Minutes {
            return format!("{:.0} min", raw as f64 / scale);
        }
        if unit == Unit::Db {
            return format!("{:+.1} dB", raw as f64 / scale);
        }
    }
    let _ = key;
    def.display(raw)
}

/// Option labels of an enum parameter.
pub fn options(def: &ParamDef) -> &'static [(i64, &'static str)] {
    match def.kind {
        Kind::Enum(o) => o,
        _ => &[],
    }
}

pub fn ms_to_distance_hint(ms: f64) -> String {
    let m = ms / 1000.0 * SPEED_OF_SOUND;
    format!("{:.1} cm / {:.2} ft", m * 100.0, m / 0.3048)
}

/// SW version (13,33): major.minor.patch in bytes 2, 1, 0.
pub fn sw_version(v: i64) -> String {
    let v = v as u32;
    format!("{}.{}.{}", (v >> 16) & 0xff, (v >> 8) & 0xff, v & 0xff)
}

pub fn ipv4(v: i64) -> std::net::Ipv4Addr {
    std::net::Ipv4Addr::from(v as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_proto::model::{GAIN, HPF_FREQ, LIM_ATTACK, PEQ_FREQ, PEQ_Q};

    #[test]
    fn id_roundtrip() {
        let k = Key::new(StructId::PEQ, MemberId::FREQ, 131, 14);
        assert_eq!(decode(encode(&k)), Some(k));
        assert!(encode(&k) > 0);
        assert_eq!(decode(-5), None);
    }

    #[test]
    fn fader_mapping() {
        assert_eq!(raw_of_frac(&GAIN, 0.0), -4800);
        assert_eq!(raw_of_frac(&GAIN, 1.0), 1200);
        assert!((frac_of(&GAIN, 0) - 0.8).abs() < 1e-6);
        let f = frac_of(&PEQ_FREQ, 632);
        assert!((f - 0.5).abs() < 0.01);
        assert!(is_log(&LIM_ATTACK));
        assert_eq!(raw_of_frac(&PEQ_FREQ, 0.5), 632);
    }

    #[test]
    fn steps() {
        assert_eq!(nudge(&GAIN, 0, 1), 50);
        assert_eq!(nudge(&GAIN, 1200, 1), 1200);
        assert_eq!(nudge(&PEQ_Q, 10, 1), 11);
        assert!(nudge(&PEQ_FREQ, 1000, 1) > 1000);
    }

    #[test]
    fn entry() {
        assert_eq!(parse_entry(&PEQ_FREQ, "2.5k"), Ok(2500));
        assert_eq!(parse_entry(&PEQ_FREQ, "1k2"), Ok(1200));
        assert_eq!(parse_entry(&PEQ_FREQ, "1200"), Ok(1200));
        assert_eq!(parse_entry(&PEQ_FREQ, "1.2k"), Ok(1200));
        assert_eq!(parse_entry(&PEQ_FREQ, "100 Hz"), Ok(100));
        assert_eq!(parse_entry(&GAIN, "-3,5 dB"), Ok(-350));
        assert_eq!(parse_entry(&GAIN, "99"), Ok(1200));
        assert_eq!(parse_entry(&HPF_FREQ, "off"), Ok(19));
        assert_eq!(parse_entry(&model::DELAY_IN, "343cm"), Ok(10_000));
        assert!(parse_entry(&GAIN, "abc").is_err());
    }

    #[test]
    fn displays() {
        let k = Key::new(StructId::GAIN, MemberId::GAIN, 0, 0);
        assert_eq!(display(&GAIN, &k, -4800), "Off");
        assert_eq!(display(&GAIN, &k, -350), "-3.5 dB");
        assert_eq!(display(&PEQ_FREQ, &k, 2500), "2.50 kHz");
        assert_eq!(sw_version(0x040000), "4.0.0");
    }
}
