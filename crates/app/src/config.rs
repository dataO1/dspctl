//! App settings persisted between runs (JSON in the config directory).
//!
//! The ALLDSP protocol has no stored amplifier gain/sensitivity for this
//! model, so the amplifier's voltage gain and the speaker load per output are
//! entered by the user and kept here, per unit MAC address.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const DEFAULT_AMP_GAIN_DB: f64 = 41.0;
pub const DEFAULT_LOAD_OHMS: u32 = 8;
pub const LOADS: [u32; 3] = [4, 8, 16];
/// 0 dBu in volts RMS.
pub const DBU_REF_V: f64 = 0.7746;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnitConfig {
    pub amp_gain_db: f64,
    pub loads: Vec<u32>,
    /// Speaker alignment per output (raw, cm): where the speakers stand, so
    /// it is restored on connect and kept across preset changes.
    #[serde(default)]
    pub align: Option<Vec<i64>>,
}

impl Default for UnitConfig {
    fn default() -> Self {
        Self {
            amp_gain_db: DEFAULT_AMP_GAIN_DB,
            loads: vec![DEFAULT_LOAD_OHMS; 4],
            align: None,
        }
    }
}

impl UnitConfig {
    pub fn load_of(&self, out: usize) -> u32 {
        self.loads.get(out).copied().unwrap_or(DEFAULT_LOAD_OHMS)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppConfig {
    /// Keyed by MAC address; "default" when no unit is connected.
    #[serde(default)]
    pub units: BTreeMap<String, UnitConfig>,
    /// Last unit address connected to; prefilled and probed by Scan.
    #[serde(default)]
    pub last_address: Option<String>,
    /// Every address a unit was reachable at (connected or found by a scan),
    /// most recent first. Checked at startup and first by Scan.
    #[serde(default)]
    pub known_addresses: Vec<String>,
    /// Folder for preset files (setup TOML); `None`: [`default_preset_dir`].
    #[serde(default)]
    pub preset_dir: Option<PathBuf>,
}

/// Platform conventions for the per-user data directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    /// Linux and other XDG systems.
    Linux,
    MacOs,
    Windows,
    Android,
    Ios,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(target_os = "android") {
            Os::Android
        } else if cfg!(target_os = "ios") {
            Os::Ios
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Linux
        }
    }
}

/// Default preset folder for `os`, with environment lookup `env`.
/// `$DSPCTL_DATA_DIR/presets` wins everywhere (the app sets it to its
/// internal data path on Android, like the setup and config locations).
/// Otherwise: Linux `$XDG_DATA_HOME/dspctl/presets` or
/// `~/.local/share/dspctl/presets`; macOS and iOS (`$HOME` is the app
/// container there) `~/Library/Application Support/dspctl/presets`; Windows
/// `%APPDATA%\dspctl\presets`; Android without the variable `$HOME`.
pub fn preset_dir_for(os: Os, env: impl Fn(&str) -> Option<std::ffi::OsString>) -> PathBuf {
    if let Some(d) = env("DSPCTL_DATA_DIR") {
        return PathBuf::from(d).join("presets");
    }
    let home = || env("HOME").map(PathBuf::from);
    let base = match os {
        Os::Linux => env("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".local").join("share"))),
        Os::MacOs | Os::Ios => home().map(|h| h.join("Library").join("Application Support")),
        Os::Windows => env("APPDATA").map(PathBuf::from).or_else(|| {
            env("USERPROFILE").map(|p| PathBuf::from(p).join("AppData").join("Roaming"))
        }),
        Os::Android => home(),
    };
    base.unwrap_or_else(|| PathBuf::from("."))
        .join("dspctl")
        .join("presets")
}

/// Default preset folder of this platform.
pub fn default_preset_dir() -> PathBuf {
    preset_dir_for(Os::current(), |k| std::env::var_os(k))
}

/// Environment variable that fixes the preset folder (e.g. set by the Nix
/// module `programs.dspctl.presetDir`). Wins over the Settings value.
pub const PRESET_DIR_ENV: &str = "DSPCTL_PRESET_DIR";

/// Where the effective preset folder comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetDirSource {
    /// `DSPCTL_PRESET_DIR` (read-only in Settings).
    Env,
    Settings,
    Default,
}

/// Effective preset folder: `DSPCTL_PRESET_DIR` when set and non-empty
/// (a leading `~/` is expanded with `$HOME`), else the Settings value, else
/// the platform default.
pub fn preset_dir_with(
    os: Os,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
    settings: Option<&std::path::Path>,
) -> (PathBuf, PresetDirSource) {
    if let Some(v) = env(PRESET_DIR_ENV) {
        let t = v.to_string_lossy().trim().to_string();
        if !t.is_empty() {
            let p = match (t.strip_prefix("~/"), env("HOME")) {
                (Some(rest), Some(h)) => PathBuf::from(h).join(rest),
                _ => PathBuf::from(&t),
            };
            return (p, PresetDirSource::Env);
        }
    }
    match settings {
        Some(p) => (p.to_path_buf(), PresetDirSource::Settings),
        None => (preset_dir_for(os, env), PresetDirSource::Default),
    }
}

/// How many reachable addresses are remembered.
pub const KNOWN_ADDRESSES_MAX: usize = 16;

impl AppConfig {
    /// Remember a reachable address (most recent first). True if it changed.
    pub fn remember(&mut self, addr: &str) -> bool {
        if self.known_addresses.first().map(String::as_str) == Some(addr) {
            return false;
        }
        self.known_addresses.retain(|a| a != addr);
        self.known_addresses.insert(0, addr.to_string());
        self.known_addresses.truncate(KNOWN_ADDRESSES_MAX);
        true
    }

    /// Known addresses to probe: the remembered list, then the last address.
    pub fn known_hosts(&self) -> Vec<std::net::SocketAddr> {
        self.known_addresses
            .iter()
            .chain(self.last_address.iter())
            .filter_map(|a| a.parse().ok())
            .collect()
    }
}

#[cfg(test)]
mod known_tests {
    use super::*;

    #[test]
    fn remember_is_most_recent_first_and_bounded() {
        let mut c = AppConfig::default();
        assert!(c.remember("169.254.37.127:50675"));
        assert!(c.remember("192.168.0.100:50675"));
        assert!(!c.remember("192.168.0.100:50675"));
        assert!(c.remember("169.254.37.127:50675"));
        assert_eq!(
            c.known_addresses,
            ["169.254.37.127:50675", "192.168.0.100:50675"]
        );
        for i in 0..40 {
            c.remember(&format!("10.0.0.{i}:50675"));
        }
        assert_eq!(c.known_addresses.len(), KNOWN_ADDRESSES_MAX);
        assert_eq!(c.known_hosts().len(), KNOWN_ADDRESSES_MAX);
    }
}

pub fn path() -> PathBuf {
    if let Some(d) = std::env::var_os("DSPCTL_DATA_DIR") {
        return PathBuf::from(d).join("config.json");
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("dspctl").join("config.json")
}

impl AppConfig {
    pub fn load() -> Self {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let p = path();
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(p, text)
    }

    /// The preset folder: the configured one, else the platform default.
    pub fn preset_dir(&self) -> PathBuf {
        self.preset_dir_source().0
    }

    /// The effective preset folder and where it comes from.
    pub fn preset_dir_source(&self) -> (PathBuf, PresetDirSource) {
        preset_dir_with(
            Os::current(),
            |k| std::env::var_os(k),
            self.preset_dir.as_deref(),
        )
    }

    pub fn unit(&self, mac: &str) -> UnitConfig {
        self.units
            .get(mac)
            .or_else(|| self.units.get("default"))
            .cloned()
            .unwrap_or_default()
    }
}

/// Speaker-side equivalent of a threshold in dBu for an amplifier with
/// `gain_db` voltage gain into `ohms`. Returns (V rms, W).
pub fn speaker_rms(threshold_dbu: f64, gain_db: f64, ohms: u32) -> (f64, f64) {
    let v = DBU_REF_V * 10f64.powf(threshold_dbu / 20.0) * 10f64.powf(gain_db / 20.0);
    (v, v * v / f64::from(ohms.max(1)))
}

fn fmt_w(w: f64) -> String {
    if w >= 1000.0 {
        format!("{:.2} kW", w / 1000.0)
    } else {
        format!("{w:.0} W")
    }
}

/// "≈ 174 V pk · 1.89 kW @ 8 Ω" for a peak limiter threshold (sine: P = (Vpk/√2)²/Z).
pub fn limiter_text(threshold_dbu: f64, gain_db: f64, ohms: u32) -> String {
    let (vrms, w) = speaker_rms(threshold_dbu, gain_db, ohms);
    format!(
        "≈ {:.0} V pk · {} @ {ohms} Ω",
        vrms * std::f64::consts::SQRT_2,
        fmt_w(w)
    )
}

/// "≈ 97 V rms · 1.19 kW @ 8 Ω" for an RMS compressor threshold.
pub fn rms_text(threshold_dbu: f64, gain_db: f64, ohms: u32) -> String {
    let (vrms, w) = speaker_rms(threshold_dbu, gain_db, ohms);
    format!("≈ {vrms:.0} V rms · {} @ {ohms} Ω", fmt_w(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_equivalents() {
        // 0 dBu with 0 dB gain is 0.7746 V rms.
        let (v, w) = speaker_rms(0.0, 0.0, 8);
        assert!((v - 0.7746).abs() < 1e-9);
        assert!((w - 0.7746 * 0.7746 / 8.0).abs() < 1e-9);
        // +6 dB doubles the voltage, quadruples the power.
        let (v2, w2) = speaker_rms(6.0206, 0.0, 8);
        assert!((v2 / v - 2.0).abs() < 1e-3 && (w2 / w - 4.0).abs() < 1e-2);
        assert!(limiter_text(0.0, 41.0, 8).contains("V pk"));
        assert!(rms_text(0.0, 41.0, 4).ends_with("@ 4 Ω"));
    }

    #[test]
    fn config_roundtrip() {
        let mut c = AppConfig::default();
        c.units.insert(
            "aa".into(),
            UnitConfig {
                amp_gain_db: 38.5,
                loads: vec![4, 8, 8, 16],
                align: Some(vec![0, 15, 40, 40]),
            },
        );
        let t = serde_json::to_string(&c).unwrap();
        let back: AppConfig = serde_json::from_str(&t).unwrap();
        assert_eq!(back.unit("aa").load_of(3), 16);
        assert_eq!(back.unit("zz"), UnitConfig::default());
        assert_eq!(back.preset_dir, None);
        c.preset_dir = Some(PathBuf::from("/srv/presets"));
        let back: AppConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.preset_dir, Some(PathBuf::from("/srv/presets")));
        // Files written before the setting existed still load.
        let old: AppConfig = serde_json::from_str(r#"{"units":{},"last_address":null}"#).unwrap();
        assert_eq!(old.preset_dir, None);
    }

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> + 'a {
        move |k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| std::ffi::OsString::from(v))
        }
    }

    #[test]
    fn preset_dir_per_os() {
        let p = |s: &str| PathBuf::from(s);
        let home = [("HOME", "/home/u")];
        assert_eq!(
            preset_dir_for(Os::Linux, env(&home)),
            p("/home/u/.local/share/dspctl/presets")
        );
        assert_eq!(
            preset_dir_for(
                Os::Linux,
                env(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "/x")])
            ),
            p("/x/dspctl/presets")
        );
        let mac = p("/home/u")
            .join("Library")
            .join("Application Support")
            .join("dspctl")
            .join("presets");
        assert_eq!(preset_dir_for(Os::MacOs, env(&home)), mac);
        assert_eq!(preset_dir_for(Os::Ios, env(&home)), mac);
        assert_eq!(
            preset_dir_for(
                Os::Windows,
                env(&[("APPDATA", "C:/Users/u/AppData/Roaming")])
            ),
            p("C:/Users/u/AppData/Roaming")
                .join("dspctl")
                .join("presets")
        );
        assert_eq!(
            preset_dir_for(Os::Windows, env(&[("USERPROFILE", "C:/Users/u")])),
            p("C:/Users/u")
                .join("AppData")
                .join("Roaming")
                .join("dspctl")
                .join("presets")
        );
        // The app data dir (set on Android) wins on every platform.
        for os in [Os::Linux, Os::MacOs, Os::Windows, Os::Android, Os::Ios] {
            assert_eq!(
                preset_dir_for(os, env(&[("DSPCTL_DATA_DIR", "/data/app"), ("HOME", "/h")])),
                p("/data/app/presets")
            );
        }
        assert_eq!(preset_dir_for(Os::Android, env(&[])), p("./dspctl/presets"));
    }

    #[test]
    fn preset_dir_precedence_env_settings_default() {
        let p = |s: &str| PathBuf::from(s);
        let settings = p("/srv/presets");
        // Env wins over Settings and the default.
        assert_eq!(
            preset_dir_with(
                Os::Linux,
                env(&[(PRESET_DIR_ENV, "/env/p"), ("HOME", "/h")]),
                Some(&settings)
            ),
            (p("/env/p"), PresetDirSource::Env)
        );
        // `~/` is expanded.
        assert_eq!(
            preset_dir_with(
                Os::Linux,
                env(&[(PRESET_DIR_ENV, "~/sets"), ("HOME", "/h")]),
                None
            ),
            (p("/h/sets"), PresetDirSource::Env)
        );
        // Empty or blank env: ignored.
        assert_eq!(
            preset_dir_with(
                Os::Linux,
                env(&[(PRESET_DIR_ENV, "  "), ("HOME", "/h")]),
                Some(&settings)
            ),
            (settings.clone(), PresetDirSource::Settings)
        );
        // No env, no Settings: the platform default.
        assert_eq!(
            preset_dir_with(Os::Linux, env(&[("HOME", "/h")]), None),
            (
                p("/h/.local/share/dspctl/presets"),
                PresetDirSource::Default
            )
        );
    }

    #[cfg(all(
        unix,
        not(any(target_os = "macos", target_os = "ios", target_os = "android"))
    ))]
    #[test]
    fn current_os_is_linux_here() {
        assert_eq!(Os::current(), Os::Linux);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn current_os_is_macos_here() {
        assert_eq!(Os::current(), Os::MacOs);
    }

    #[cfg(windows)]
    #[test]
    fn current_os_is_windows_here() {
        assert_eq!(Os::current(), Os::Windows);
    }
}
