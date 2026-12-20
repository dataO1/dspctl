//! Parameter addressing: every value on a unit is identified by
//! `(struct_id, member_id, channel, index)`.
//!
//! Channels: inputs are numbered from 0, outputs from [`OUTPUT_BASE`].
//! `index` selects e.g. the PEQ band or the mixer source.

use serde::{Deserialize, Serialize};

/// First output channel number on the wire.
pub const OUTPUT_BASE: u8 = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StructId(pub u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MemberId(pub u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Key {
    pub struct_id: StructId,
    pub member_id: MemberId,
    pub channel: u8,
    pub index: u8,
}

impl Key {
    pub const fn new(struct_id: StructId, member_id: MemberId, channel: u8, index: u8) -> Self {
        Self {
            struct_id,
            member_id,
            channel,
            index,
        }
    }

    pub fn is_output(&self) -> bool {
        self.channel >= OUTPUT_BASE
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}.{}[{}:{}]",
            self.struct_id.name(),
            self.member_id.name(),
            if self.is_output() {
                format!("out{}", self.channel - OUTPUT_BASE + 1)
            } else {
                format!("in{}", self.channel + 1)
            },
            self.index
        )
    }
}

macro_rules! ids {
    ($ty:ident { $($name:ident = $val:expr, $text:expr;)* }) => {
        impl $ty {
            $(pub const $name: $ty = $ty($val);)*
            pub fn name(self) -> String {
                match self.0 {
                    $($val => $text.to_string(),)*
                    other => other.to_string(),
                }
            }
            pub fn from_name(s: &str) -> Option<Self> {
                match s {
                    $($text => Some($ty($val)),)*
                    _ => s.parse().ok().map($ty),
                }
            }
        }
    };
}

ids!(StructId {
    GAIN = 0, "gain";
    MIXER = 1, "mixer";
    DELAY = 2, "delay";
    LPF = 3, "lpf";
    HPF = 4, "hpf";
    PEQ = 5, "peq";
    LIMITER = 6, "limiter";
    MUTE = 7, "mute";
    INVERT = 8, "invert";
    PRESET_GLOBAL = 9, "preset_global";
    LINK = 10, "link";
    COMMAND = 11, "command";
    COMPRESSOR = 12, "compressor";
    GLOBAL = 13, "global";
    CHANNEL = 14, "channel";
    FIR = 15, "fir";
    FIR_BLOCK = 16, "fir_block";
    PROTECT = 17, "protect";
    AVB_CONTROL = 18, "avb";
    UI_CONTROL = 32, "ui";
    ADC_READING = 254, "adc";
    INTERNAL = 255, "internal";
});

ids!(MemberId {
    GAIN = 0, "gain";
    FREQ = 1, "freq";
    Q = 2, "q";
    TYPE = 3, "type";
    THRESHOLD = 4, "threshold";
    ATTACK = 5, "attack";
    RELEASE = 6, "release";
    HOLD = 7, "hold";
    DELAY = 8, "delay";
    STATUS = 9, "status";
    VU_IN = 10, "vu_in";
    VU_OUT = 11, "vu_out";
    GR_IN = 12, "gr_in";
    GR_OUT = 13, "gr_out";
    MUTE = 14, "mute";
    INVERT = 15, "invert";
    SHORT_NAME = 16, "short_name";
    LONG_NAME = 17, "long_name";
    PRESET_NUMBER = 18, "preset_number";
    PRESET_VERSION = 19, "preset_version";
    NUMBER_OF_GROUPS = 20, "groups";
    NUMBER_OF_WAYS = 21, "ways";
    GROUND_LIFT = 22, "ground_lift";
    LANGUAGE = 23, "language";
    ON = 24, "on";
    LINK = 25, "link";
    COMMAND = 26, "command";
    RATIO = 27, "ratio";
    SET_PASSWORD = 28, "set_password";
    CHECK_PASSWORD = 29, "check_password";
    ACCESS_RIGHTS = 30, "access_rights";
    USER_ACCESS_RIGHTS = 31, "user_access_rights";
    SW_VERSION = 33, "sw_version";
    STANDBY_DELAY = 34, "standby_delay";
    HARDWARE_STATUS_FLAGS = 35, "hw_status";
    CONFIGURATION = 36, "configuration";
    AMP_READINGS = 37, "amp_readings";
    CURRENT_USER = 38, "current_user";
    AMP_READINGS_2 = 39, "amp_readings_2";
    SUBNET_MASK = 40, "subnet_mask";
    STARTUP_PRESET = 43, "startup_preset";
    INPUT_SELECT = 44, "input_select";
    AES_FS = 45, "aes_fs";
    CONNECTOR_NAME = 46, "connector_name";
    RAW_VU_IN = 47, "raw_vu_in";
    MODEL_NUMBER = 48, "model_number";
    MODEL_FIRMWARE = 49, "model_firmware";
    MODEL_NAME = 50, "model_name";
    PIN = 51, "pin";
    CHECK_PIN = 52, "check_pin";
    BUILD_NUMBER = 53, "build_number";
    VOLTAGE_READING = 54, "voltage";
    CURRENT_READING = 55, "current";
    POWER_READING = 56, "power";
    IMPEDANCE_READING = 57, "impedance";
    LINK_TO_FIR = 58, "link_to_fir";
    ACTIVITY_LOG = 59, "activity_log";
    TEST_RESULT = 60, "test_result";
    KNEE = 61, "knee";
    THRESHOLD_LIMIT = 62, "threshold_limit";
    GAIN_ADJUSTMENT = 63, "gain_adjustment";
    UI_CONTROL = 64, "ui_control";
    PROTECT = 65, "protect";
    IP = 87, "ip";
    FIR = 128, "fir";
    RESERVED = 255, "reserved";
});

/// Binary layout of a member's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Format {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    /// Fixed-length, NUL-padded string.
    Str(usize),
}

impl Format {
    pub fn size(self) -> usize {
        match self {
            Format::I8 | Format::U8 => 1,
            Format::I16 | Format::U16 => 2,
            Format::I32 | Format::U32 => 4,
            Format::Str(n) => n,
        }
    }
}

impl MemberId {
    /// Value layout (big-endian). Members not listed default to i32.
    pub fn format(self) -> Format {
        use Format::*;
        match self.0 {
            10..=13 | 47 => I8,
            0 | 4..=7 | 27 | 61..=63 => I16,
            1 | 2 => U16,
            3 | 9 | 14 | 15 | 24 | 25 | 26 | 58 => U8,
            8 | 18 | 30 | 31 | 33..=40 | 43..=45 | 48 | 49 | 51..=53 | 87 => U32,
            16 | 46 | 50 => Str(16),
            17 => Str(64),
            28 | 29 | 64 => Str(8),
            128 => I32,
            _ => I32,
        }
    }

    /// Divisor from raw integer to engineering unit.
    pub fn scale(self) -> f64 {
        match self.0 {
            0 | 4 => 100.0, // dB (gain, threshold)
            2 | 27 => 10.0, // Q, ratio
            8 => 1000.0,    // delay: µs -> ms
            34 => 60000.0,  // standby delay: ms -> minutes
            45 => 100.0,    // AES fs
            _ => 1.0,
        }
    }
}

/// PEQ / crossover filter type codes (`MemberId::TYPE` in struct PEQ).
pub mod filter {
    pub const BELL: u8 = 128;
    pub const NOTCH: u8 = 129;
    pub const ALLPASS: u8 = 130;
    pub const LOW_SHELF: u8 = 131;
    pub const HIGH_SHELF: u8 = 132;
    pub const BAND_PASS: u8 = 133;
    pub const HIGH_PASS: u8 = 134;
    pub const LOW_PASS: u8 = 136;
}

/// `StructId::COMMAND` / `MemberId::COMMAND` command codes.
pub mod command {
    pub const NONE: u8 = 0;
    pub const LOAD_PRESET: u8 = 1;
    pub const SAVE_PRESET: u8 = 2;
    pub const RESET_COMMUNICATION: u8 = 3;
    pub const GOTO_STANDBY: u8 = 4;
    pub const EXIT_STANDBY: u8 = 5;
    pub const LOCATE: u8 = 6;
    pub const ACTIVATE_NEW_NETWORK_SETTINGS: u8 = 14;
    pub const MIRROR_FIR: u8 = 16;
    pub const CHANGE_UNIT_TYPE: u8 = 17;
    pub const WRITE_GLOBAL: u8 = 19;
    pub const LOGIN: u8 = 20;
    pub const PREPARE_FOR_FIRMWARE_UPDATE: u8 = 23;
    pub const SAVE_LAST_PRESET: u8 = 24;
    pub const LOAD_LAST_PRESET: u8 = 25;
    pub const LOAD_EMPTY_PRESET: u8 = 26;
    pub const CLEAR_USER_PRESETS: u8 = 27;
    pub const CLEAR_FACTORY_PRESETS: u8 = 28;
    pub const LOAD_SPEAKER_FROM_LIBRARY: u8 = 30;
    pub const RESET_LOG: u8 = 31;
    pub const START_TEST: u8 = 32;
    pub const STORE_FACTORY_DEFAULTS: u8 = 33;

    /// Commands dspctl refuses to send: they touch firmware, unit identity,
    /// factory data or run factory tests.
    pub const FORBIDDEN: &[u8] = &[
        PREPARE_FOR_FIRMWARE_UPDATE,
        CHANGE_UNIT_TYPE,
        CLEAR_FACTORY_PRESETS,
        STORE_FACTORY_DEFAULTS,
        START_TEST,
        MIRROR_FIR,
    ];
}

/// User levels (`MemberId::CURRENT_USER`).
pub mod user {
    pub const ALLDSP: u32 = 0;
    pub const FACTORY: u32 = 1;
    pub const DEVELOPER: u32 = 2;
    pub const ADMIN: u32 = 3;
    pub const USER: u32 = 4;
    pub const LOCKED: u32 = 5;

    pub fn name(u: u32) -> &'static str {
        match u {
            ALLDSP => "AllDSP",
            FACTORY => "Factory",
            DEVELOPER => "Developer",
            ADMIN => "Admin",
            USER => "User",
            LOCKED => "Locked",
            _ => "None",
        }
    }
}

/// Bits of `MemberId::ACCESS_RIGHTS`.
pub mod access {
    pub const IN_CHANNEL: u32 = 1;
    pub const OUT_CHANNEL: u32 = 2;
    pub const LOAD_PRESET: u32 = 4;
    pub const SAVE_PRESET: u32 = 8;
    pub const FRONT_PANEL_ENABLED: u32 = 16;
    pub const DISPLAY_LOCK: u32 = 16384;
    pub const LANGUAGE: u32 = 32768;
    pub const USER_ACCESS_RIGHTS: u32 = 65536;
    pub const LOCKED_ACCESS_RIGHTS: u32 = 131072;
    pub const UNIT_NAME: u32 = 262144;
    pub const AUTO_LOCK: u32 = 524288;
    pub const UNIT_CONFIGURATION: u32 = 1048576;
    pub const LOAD_EMPTY_PRESET: u32 = 2097152;
    pub const ADMIN_ACCESS_RIGHTS: u32 = 4194304;
    pub const DEVELOPER_ACCESS_RIGHTS: u32 = 8388608;
    pub const UPGRADE_FIRMWARE: u32 = 16777216;
    pub const SHOW_FULL_SKIN: u32 = 33554432;
    pub const MASTER_VOLUME_CONTROL: u32 = 67108864;
    pub const TONE_CONTROL: u32 = 134217728;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_roundtrip() {
        assert_eq!(StructId::from_name("peq"), Some(StructId::PEQ));
        assert_eq!(MemberId::from_name("threshold"), Some(MemberId::THRESHOLD));
        assert_eq!(MemberId::from_name("200"), Some(MemberId(200)));
    }

    #[test]
    fn display() {
        let k = Key::new(StructId::PEQ, MemberId::FREQ, 129, 2);
        assert_eq!(k.to_string(), "peq.freq[out2:2]");
    }
}
