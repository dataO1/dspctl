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
}

impl Default for UnitConfig {
    fn default() -> Self {
        Self {
            amp_gain_db: DEFAULT_AMP_GAIN_DB,
            loads: vec![DEFAULT_LOAD_OHMS; 4],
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
            },
        );
        let t = serde_json::to_string(&c).unwrap();
        let back: AppConfig = serde_json::from_str(&t).unwrap();
        assert_eq!(back.unit("aa").load_of(3), 16);
        assert_eq!(back.unit("zz"), UnitConfig::default());
    }
}
