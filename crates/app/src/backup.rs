//! Setup files (U13 backup/restore). The format is the shared TOML setup of
//! `dspctl_proto::setup` (engineering units), so files move freely between
//! the GUI, the CLI and agents. This module adds file naming, listing and
//! the storage location.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use dspctl_proto::Key;
use dspctl_proto::model::Model;
use dspctl_proto::setup::{Issue, Setup};
use dspctl_proto::value::Value;

pub const EXT: &str = "toml";

/// Export the cached values of a unit as TOML.
pub fn export(model: &Model, values: &HashMap<Key, Value>, name: &str) -> (String, usize) {
    let values: BTreeMap<Key, Value> = values.iter().map(|(k, v)| (*k, v.clone())).collect();
    let setup = Setup::from_values(model, &values, Some(name.to_string()));
    (setup.to_toml(model), setup.values.len())
}

/// Issues that must stop a restore (the file does not fit this model).
pub fn is_blocking(i: &Issue) -> bool {
    matches!(
        i,
        Issue::UnknownPath(_) | Issue::WrongType { .. } | Issue::WrongModel { .. }
    )
}

pub fn file_name(unit_name: &str) -> String {
    let clean: String = unit_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let clean = clean.trim_matches('_');
    let stamp = utc_now()
        .replace([':', '-'], "")
        .replace('T', "-")
        .trim_end_matches('Z')
        .to_string();
    format!(
        "{}-{stamp}.{EXT}",
        if clean.is_empty() { "unit" } else { clean }
    )
}

/// Setup files in `dir`, newest name first.
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == EXT))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v.reverse();
    v
}

/// Setup directory: $DSPCTL_DATA_DIR/setups (set to the app-data path on
/// Android), else ~/dspctl-setups.
pub fn default_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("DSPCTL_DATA_DIR") {
        return PathBuf::from(d).join("setups");
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    home.map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("dspctl-setups")
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    utc(secs as i64)
}

fn utc(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        sod / 3600,
        sod % 3600 / 60,
        sod % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use dspctl_proto::key::{MemberId, StructId};
    use dspctl_proto::model::SBD44_D4;

    #[test]
    fn utc_format() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(1_798_761_600), "2027-01-01T00:00:00Z");
    }

    #[test]
    fn toml_roundtrip() {
        let mut vals = HashMap::new();
        vals.insert(
            Key::new(StructId::GAIN, MemberId::GAIN, 0, 0),
            Value::Int(-600),
        );
        vals.insert(
            Key::new(StructId::CHANNEL, MemberId::SHORT_NAME, 0, 0),
            Value::Str("Kick".into()),
        );
        let (text, n) = export(&SBD44_D4, &vals, "Stage L");
        assert_eq!(n, 2);
        let back = Setup::from_toml(&text).unwrap();
        let (writes, issues) = back.resolve(&SBD44_D4);
        assert!(issues.iter().all(|i| !is_blocking(i)), "{issues:?}");
        assert!(writes.iter().any(|w| w.value == Value::Int(-600)));
        assert!(writes.iter().any(|w| w.value == Value::Str("Kick".into())));
        assert!(file_name("Stage L/1").starts_with("Stage_L_1-"));
        assert!(file_name("x").ends_with(".toml"));
    }
}
