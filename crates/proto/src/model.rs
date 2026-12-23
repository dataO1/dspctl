//! Device model: which keys exist on a unit, their ranges, units and defaults.
//!
//! ALLDSP units cannot describe their own parameter layout; the vendor client
//! ships it as data per skin id. This module is that data for the models
//! dspctl supports, written from `docs/device-model.md`.

use crate::key::{Format, Key, MemberId, OUTPUT_BASE, StructId, command, filter};
use serde::{Deserialize, Serialize};

/// Who may edit a parameter in the vendor UI. dspctl shows `Speaker` only in
/// installer mode because it holds the amp-protection settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Layer {
    /// Main panel: gain, mute, names, presets.
    User,
    /// Admin panels: input processing, mixer, dynamics.
    Admin,
    /// Developer "speaker" layer: output crossover/EQ/limiter/delay/polarity.
    Speaker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Unit {
    Db,
    Hz,
    Q,
    Ms,
    Cm,
    Ratio,
    Minutes,
    None,
}

impl Unit {
    pub fn suffix(self) -> &'static str {
        match self {
            Unit::Db => "dB",
            Unit::Hz => "Hz",
            Unit::Q => "",
            Unit::Ms => "ms",
            Unit::Cm => "cm",
            Unit::Ratio => ":1",
            Unit::Minutes => "min",
            Unit::None => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub enum Kind {
    /// Integer on the wire; engineering value = raw / scale.
    Number {
        min: i64,
        max: i64,
        scale: f64,
        unit: Unit,
        log: bool,
    },
    Bool,
    Enum(&'static [(i64, &'static str)]),
    Text(usize),
    /// Read-only value with no UI range (versions, flags, readings).
    ReadOnly,
    /// Write-only pulse (commands).
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ParamDef {
    /// Stable identifier, e.g. `peq.freq`.
    pub id: &'static str,
    pub label: &'static str,
    pub struct_id: StructId,
    pub member_id: MemberId,
    pub kind: Kind,
    pub layer: Layer,
    pub default: i64,
}

/// A parameter bound to a concrete channel/index.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Param {
    pub def: &'static ParamDef,
    pub key: Key,
}

/// Layer of a concrete key. Output processing that protects or voices the
/// speakers (crossover, PEQ, limiter, compressors, polarity, speaker delay)
/// is the speaker layer regardless of the definition's default, which
/// describes the input use (device-model 3.0/3.5).
pub fn layer_of(key: &Key, def: &ParamDef) -> Layer {
    if key.channel >= OUTPUT_BASE
        && matches!(
            key.struct_id,
            StructId::HPF
                | StructId::LPF
                | StructId::PEQ
                | StructId::LIMITER
                | StructId::COMPRESSOR
                | StructId::INVERT
                | StructId::DELAY
        )
    {
        return Layer::Speaker;
    }
    def.layer
}

impl Param {
    /// Effective layer of this parameter (see [`layer_of`]).
    pub fn layer(&self) -> Layer {
        layer_of(&self.key, self.def)
    }
}

impl ParamDef {
    pub fn format(&self) -> Format {
        self.member_id.format()
    }

    /// Clamp a raw value into the allowed range.
    pub fn clamp(&self, raw: i64) -> i64 {
        match self.kind {
            Kind::Number { min, max, .. } => raw.clamp(min, max),
            Kind::Bool => raw.clamp(0, 1),
            Kind::Enum(opts) => {
                if opts.iter().any(|(v, _)| *v == raw) {
                    raw
                } else {
                    self.default
                }
            }
            _ => raw,
        }
    }

    pub fn to_eng(&self, raw: i64) -> f64 {
        match self.kind {
            Kind::Number { scale, .. } => raw as f64 / scale,
            _ => raw as f64,
        }
    }

    pub fn to_raw(&self, eng: f64) -> i64 {
        match self.kind {
            Kind::Number { scale, .. } => self.clamp((eng * scale).round() as i64),
            _ => self.clamp(eng.round() as i64),
        }
    }

    /// Human-readable value.
    pub fn display(&self, raw: i64) -> String {
        match self.kind {
            Kind::Number { scale, unit, .. } => {
                let v = raw as f64 / scale;
                let s = if scale >= 100.0 {
                    format!("{v:.2}")
                } else if scale >= 10.0 {
                    format!("{v:.1}")
                } else {
                    format!("{v:.0}")
                };
                let suffix = unit.suffix();
                if suffix.is_empty() {
                    s
                } else if unit == Unit::Ratio {
                    format!("{s}{suffix}")
                } else {
                    format!("{s} {suffix}")
                }
            }
            Kind::Bool => {
                if raw != 0 {
                    "on".into()
                } else {
                    "off".into()
                }
            }
            Kind::Enum(opts) => opts
                .iter()
                .find(|(v, _)| *v == raw)
                .map(|(_, n)| n.to_string())
                .unwrap_or_else(|| format!("#{raw}")),
            _ => raw.to_string(),
        }
    }
}

const fn num(min: i64, max: i64, scale: f64, unit: Unit) -> Kind {
    Kind::Number {
        min,
        max,
        scale,
        unit,
        log: false,
    }
}

const fn freq(min: i64, max: i64) -> Kind {
    Kind::Number {
        min,
        max,
        scale: 1.0,
        unit: Unit::Hz,
        log: true,
    }
}

pub const PEQ_TYPES: &[(i64, &str)] = &[
    (filter::BELL as i64, "Bell"),
    (filter::NOTCH as i64, "Notch"),
    (filter::ALLPASS as i64, "All-pass"),
    (filter::LOW_SHELF as i64, "Low shelf"),
    (filter::HIGH_SHELF as i64, "High shelf"),
    (filter::BAND_PASS as i64, "Band-pass"),
    (filter::HIGH_PASS as i64, "High-pass"),
    (filter::LOW_PASS as i64, "Low-pass"),
];

pub const XOVER_TYPES_INPUT: &[(i64, &str)] = &[
    (0x00, "Butterworth 6"),
    (0x10, "Bessel 6"),
    (0x01, "Butterworth 12"),
    (0x11, "Bessel 12"),
    (0x21, "Linkwitz-Riley 12"),
    (0x02, "Butterworth 18"),
    (0x12, "Bessel 18"),
    (0x03, "Butterworth 24"),
    (0x13, "Bessel 24"),
    (0x23, "Linkwitz-Riley 24"),
];

pub const XOVER_TYPES_OUTPUT: &[(i64, &str)] = &[
    (0x00, "Butterworth 6"),
    (0x10, "Bessel 6"),
    (0x01, "Butterworth 12"),
    (0x11, "Bessel 12"),
    (0x21, "Linkwitz-Riley 12"),
    (0x02, "Butterworth 18"),
    (0x12, "Bessel 18"),
    (0x03, "Butterworth 24"),
    (0x13, "Bessel 24"),
    (0x23, "Linkwitz-Riley 24"),
    (0x27, "Linkwitz-Riley 48"),
];

pub const BLC_TYPES: &[(i64, &str)] = &[
    (133, "Band"),
    (134, "High"),
    (136, "Low"),
    (255, "Full range"),
];

pub const INPUT_SOURCES: &[(i64, &str)] = &[
    (0x10, "Analog 1"),
    (0x11, "Analog 2"),
    (0x21, "Analog 1+2"),
    (0x12, "Analog 3"),
    (0x13, "Analog 4"),
    (0x23, "Analog 3+4"),
    (0x50, "Dante 1"),
    (0x51, "Dante 2"),
    (0x61, "Dante 1+2"),
    (0x52, "Dante 3"),
    (0x53, "Dante 4"),
    (0x63, "Dante 3+4"),
    (6, "White noise"),
    (7, "Pink noise"),
    (8, "Sine"),
];

macro_rules! def {
    ($id:expr, $label:expr, $s:ident, $m:ident, $kind:expr, $layer:ident, $default:expr) => {
        ParamDef {
            id: $id,
            label: $label,
            struct_id: StructId::$s,
            member_id: MemberId::$m,
            kind: $kind,
            layer: Layer::$layer,
            default: $default,
        }
    };
}

// ---- per-channel parameters -------------------------------------------------

pub static GAIN: ParamDef = def!(
    "gain",
    "Gain",
    GAIN,
    GAIN,
    num(-4800, 1200, 100.0, Unit::Db),
    User,
    0
);
pub static MUTE: ParamDef = def!("mute", "Mute", MUTE, MUTE, Kind::Bool, User, 0);
pub static INVERT: ParamDef = def!(
    "invert",
    "Polarity invert",
    INVERT,
    INVERT,
    Kind::Bool,
    Speaker,
    0
);
pub static NAME: ParamDef = def!(
    "name",
    "Channel name",
    CHANNEL,
    SHORT_NAME,
    Kind::Text(16),
    User,
    0
);
pub static INPUT_SELECT: ParamDef = def!(
    "input_select",
    "Source",
    GLOBAL,
    INPUT_SELECT,
    Kind::Enum(INPUT_SOURCES),
    User,
    0x10
);
pub static DELAY_IN: ParamDef = def!(
    "delay",
    "Delay",
    DELAY,
    DELAY,
    num(0, 20_000, 1000.0, Unit::Ms),
    Admin,
    0
);
pub static DELAY_OUT: ParamDef = def!(
    "delay",
    "Speaker delay",
    DELAY,
    DELAY,
    num(0, 50_000, 1000.0, Unit::Ms),
    Speaker,
    0
);
pub static ALIGN_DELAY: ParamDef = def!(
    "align_delay",
    "Alignment delay",
    PRESET_GLOBAL,
    DELAY,
    num(0, 1000, 1.0, Unit::Cm),
    Admin,
    0
);

pub static HPF_FREQ: ParamDef = def!(
    "hpf.freq",
    "HPF frequency",
    HPF,
    FREQ,
    freq(19, 20000),
    Admin,
    19
);
pub static HPF_TYPE_IN: ParamDef = def!(
    "hpf.type",
    "HPF slope",
    HPF,
    TYPE,
    Kind::Enum(XOVER_TYPES_INPUT),
    Admin,
    0x01
);
pub static HPF_TYPE_OUT: ParamDef = def!(
    "hpf.type",
    "HPF slope",
    HPF,
    TYPE,
    Kind::Enum(XOVER_TYPES_OUTPUT),
    Speaker,
    0x23
);
pub static HPF_ON: ParamDef = def!("hpf.on", "HPF on", HPF, ON, Kind::Bool, Admin, 0);
pub static LPF_FREQ: ParamDef = def!(
    "lpf.freq",
    "LPF frequency",
    LPF,
    FREQ,
    // 20001 and up = off; the unit's empty preset uses 20002.
    freq(20, 20002),
    Admin,
    20002
);
pub static LPF_TYPE_IN: ParamDef = def!(
    "lpf.type",
    "LPF slope",
    LPF,
    TYPE,
    Kind::Enum(XOVER_TYPES_INPUT),
    Admin,
    0x01
);
pub static LPF_TYPE_OUT: ParamDef = def!(
    "lpf.type",
    "LPF slope",
    LPF,
    TYPE,
    Kind::Enum(XOVER_TYPES_OUTPUT),
    Speaker,
    0x23
);
pub static LPF_ON: ParamDef = def!("lpf.on", "LPF on", LPF, ON, Kind::Bool, Admin, 0);

pub static PEQ_TYPE: ParamDef = def!(
    "peq.type",
    "Type",
    PEQ,
    TYPE,
    Kind::Enum(PEQ_TYPES),
    Admin,
    filter::BELL as i64
);
pub static PEQ_FREQ: ParamDef = def!(
    "peq.freq",
    "Frequency",
    PEQ,
    FREQ,
    freq(20, 20000),
    Admin,
    1000
);
pub static PEQ_Q: ParamDef = def!("peq.q", "Q", PEQ, Q, num(2, 250, 10.0, Unit::Q), Admin, 10);
pub static PEQ_GAIN: ParamDef = def!(
    "peq.gain",
    "Gain",
    PEQ,
    GAIN,
    num(-1200, 1200, 100.0, Unit::Db),
    Admin,
    0
);
pub static PEQ_ON: ParamDef = def!("peq.on", "Band on", PEQ, ON, Kind::Bool, Admin, 0);

pub static LIM_THRESHOLD_IN: ParamDef = def!(
    "limiter.threshold",
    "Limiter threshold",
    LIMITER,
    THRESHOLD,
    num(-4800, 2400, 100.0, Unit::Db),
    Admin,
    2400
);
/// Output limiter: the developer skin caps it at +12.6 dB, the factory
/// amp-protection setting. dspctl never exceeds it.
pub static LIM_THRESHOLD_OUT: ParamDef = def!(
    "limiter.threshold",
    "Limiter threshold",
    LIMITER,
    THRESHOLD,
    num(-4800, 1260, 100.0, Unit::Db),
    Speaker,
    1260
);
pub static LIM_RELEASE: ParamDef = def!(
    "limiter.release",
    "Limiter release",
    LIMITER,
    RELEASE,
    num(10, 10000, 1.0, Unit::Ms),
    Admin,
    50
);
pub static LIM_ATTACK: ParamDef = def!(
    "limiter.attack",
    "Limiter attack",
    COMPRESSOR,
    ATTACK,
    num(4, 10000, 1.0, Unit::Ms),
    Admin,
    10
);

pub static COMP_GAIN: ParamDef = def!(
    "comp.gain",
    "Make-up gain",
    COMPRESSOR,
    GAIN,
    num(-1200, 1200, 100.0, Unit::Db),
    Admin,
    0
);
pub static COMP_RELEASE: ParamDef = def!(
    "comp.release",
    "Release",
    COMPRESSOR,
    RELEASE,
    num(1, 10000, 1.0, Unit::Ms),
    Admin,
    100
);
pub static COMP_HOLD: ParamDef = def!(
    "comp.hold",
    "Hold",
    COMPRESSOR,
    HOLD,
    // The unit holds 0 here (block 0 mirrors the limiter).
    num(0, 10000, 1.0, Unit::Ms),
    Admin,
    100
);
pub static COMP_RATIO: ParamDef = def!(
    "comp.ratio",
    "Ratio",
    COMPRESSOR,
    RATIO,
    // 25.5 is the unit's limiter ratio for block 0.
    num(12, 255, 10.0, Unit::Ratio),
    Admin,
    100
);

pub static BLC_TYPE: ParamDef = def!(
    "blc.type",
    "Band filter",
    PEQ,
    TYPE,
    Kind::Enum(BLC_TYPES),
    Admin,
    133
);
pub static BLC_FREQ: ParamDef = def!(
    "blc.freq",
    "Band frequency",
    PEQ,
    FREQ,
    freq(20, 20000),
    Admin,
    1000
);
pub static BLC_Q: ParamDef = def!(
    "blc.q",
    "Band Q",
    PEQ,
    Q,
    num(5, 250, 10.0, Unit::Q),
    Admin,
    10
);
pub static BLC_ON: ParamDef = def!("blc.on", "Band enable", PEQ, ON, Kind::Bool, Speaker, 1);
pub static BLC_THRESHOLD: ParamDef = def!(
    "blc.threshold",
    "Threshold",
    COMPRESSOR,
    THRESHOLD,
    num(-4800, 2400, 100.0, Unit::Db),
    Admin,
    2400
);
pub static BLC_RATIO: ParamDef = def!(
    "blc.ratio",
    "Ratio",
    COMPRESSOR,
    RATIO,
    num(12, 250, 10.0, Unit::Ratio),
    Admin,
    100
);
pub static BLC_ATTACK: ParamDef = def!(
    "blc.attack",
    "Attack",
    COMPRESSOR,
    ATTACK,
    num(10, 10000, 1.0, Unit::Ms),
    Admin,
    100
);
pub static BLC_RELEASE: ParamDef = def!(
    "blc.release",
    "Release",
    COMPRESSOR,
    RELEASE,
    num(10, 10000, 1.0, Unit::Ms),
    Admin,
    100
);

pub static MIXER: ParamDef = def!(
    "mixer",
    "Mix",
    MIXER,
    GAIN,
    num(-4800, 0, 100.0, Unit::Db),
    Admin,
    -4800
);
pub static LINK: ParamDef = def!("link", "Link pair", LINK, LINK, Kind::Bool, Admin, 0);

// ---- global parameters ------------------------------------------------------

pub static UNIT_NAME: ParamDef = def!(
    "unit.name",
    "Unit name",
    GLOBAL,
    SHORT_NAME,
    Kind::Text(16),
    User,
    0
);
pub static SW_VERSION: ParamDef = def!(
    "unit.sw_version",
    "Firmware version",
    GLOBAL,
    SW_VERSION,
    Kind::ReadOnly,
    User,
    0
);
pub static BUILD_NUMBER: ParamDef = def!(
    "unit.build",
    "Build number",
    GLOBAL,
    BUILD_NUMBER,
    Kind::ReadOnly,
    User,
    0
);
pub static MODEL_FIRMWARE: ParamDef = def!(
    "unit.model_firmware",
    "Model firmware",
    GLOBAL,
    MODEL_FIRMWARE,
    Kind::ReadOnly,
    User,
    0
);
pub static MODEL_NAME: ParamDef = def!(
    "unit.model_name",
    "Model",
    GLOBAL,
    MODEL_NAME,
    Kind::ReadOnly,
    User,
    0
);
pub static CURRENT_USER: ParamDef = def!(
    "unit.user",
    "Current user",
    GLOBAL,
    CURRENT_USER,
    Kind::ReadOnly,
    User,
    5
);
pub static ACCESS_RIGHTS: ParamDef = def!(
    "unit.access",
    "Access rights",
    GLOBAL,
    ACCESS_RIGHTS,
    Kind::ReadOnly,
    User,
    0
);
pub static HW_STATUS: ParamDef = def!(
    "unit.status",
    "Status flags",
    GLOBAL,
    HARDWARE_STATUS_FLAGS,
    Kind::ReadOnly,
    User,
    0
);
pub static STANDBY_DELAY: ParamDef = def!(
    "unit.standby_delay",
    "Auto standby",
    GLOBAL,
    STANDBY_DELAY,
    num(0, 1_800_000, 60000.0, Unit::Minutes),
    Admin,
    900_000
);
pub static STARTUP_PRESET: ParamDef = def!(
    "unit.startup_preset",
    "Startup preset",
    GLOBAL,
    STARTUP_PRESET,
    Kind::ReadOnly,
    Admin,
    1
);
pub static IP: ParamDef = def!(
    "unit.ip",
    "IP address",
    GLOBAL,
    IP,
    Kind::ReadOnly,
    Admin,
    0
);
pub static SUBNET: ParamDef = def!(
    "unit.subnet",
    "Subnet mask",
    GLOBAL,
    SUBNET_MASK,
    Kind::ReadOnly,
    Admin,
    0
);
pub static CHECK_PASSWORD: ParamDef = def!(
    "unit.login",
    "Password",
    GLOBAL,
    CHECK_PASSWORD,
    Kind::Text(8),
    User,
    0
);
pub static PRESET_NUMBER: ParamDef = def!(
    "preset.number",
    "Preset number",
    PRESET_GLOBAL,
    PRESET_NUMBER,
    num(1, 100, 1.0, Unit::None),
    User,
    1
);
pub static PRESET_NAME: ParamDef = def!(
    "preset.name",
    "Preset name",
    PRESET_GLOBAL,
    SHORT_NAME,
    Kind::Text(16),
    User,
    0
);
pub static COMMAND: ParamDef = def!(
    "command",
    "Command",
    COMMAND,
    COMMAND,
    Kind::Command,
    User,
    0
);

/// Static description of a supported model.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Model {
    pub name: &'static str,
    /// Skin id from the announcement, e.g. `[1, 10, 51]`.
    pub skin: [u8; 3],
    /// Accepted MODEL_FIRMWARE values (skin suffix).
    pub model_firmware: &'static [i64],
    pub inputs: u8,
    pub outputs: u8,
    pub input_peq_bands: u8,
    pub output_peq_bands: u8,
    pub blc_bands: u8,
    pub presets: u8,
}

pub static SBD44_D4: Model = Model {
    name: "ALLDSP SBD44 + D4 (Sinbosen D4-3500)",
    skin: [1, 10, 51],
    model_firmware: &[0],
    inputs: 4,
    outputs: 4,
    input_peq_bands: 15,
    output_peq_bands: 10,
    blc_bands: 4,
    presets: 100,
};

pub static MODELS: &[&Model] = &[&SBD44_D4];

/// Supported model for a skin id as written in setup files (`"1_10_51"`).
pub fn by_skin_id(id: &str) -> Option<&'static Model> {
    let mut parts = id.trim().split('_').map(|p| p.parse::<u8>().ok());
    let skin = [parts.next()??, parts.next()??, parts.next()??];
    if parts.next().is_some() {
        return None;
    }
    MODELS.iter().copied().find(|m| m.matches(skin))
}

/// Commands dspctl offers. Everything in [`command::FORBIDDEN`] is refused.
pub const COMMANDS: &[(u8, &str)] = &[
    (command::LOAD_PRESET, "Load preset"),
    (command::SAVE_PRESET, "Store preset"),
    (command::GOTO_STANDBY, "Standby"),
    (command::EXIT_STANDBY, "Wake up"),
    (command::LOCATE, "Locate"),
    // Live state only (like a recall): resets the DSP to the unit's own
    // empty preset. Stored presets are untouched.
    (command::LOAD_EMPTY_PRESET, "Load empty preset"),
    (
        command::ACTIVATE_NEW_NETWORK_SETTINGS,
        "Apply network settings",
    ),
];

/// HW status flag bits (13,35).
pub mod status {
    pub const INIT_RUNNING: u32 = 0x1;
    pub const MEMORY_TEST_FAILED: u32 = 0x2;
    pub const STANDBY: u32 = 0x4;
    pub const CODEC_FAILED: u32 = 0x8;
    pub const DSP_NOT_SYNCED: u32 = 0x10;
    pub const PROTECT: u32 = 0x20;
    pub const DIM_DISPLAY: u32 = 0x40;
    pub const DISABLE_DISPLAY: u32 = 0x80;
    pub const USER_CONFIG: u32 = 0x100;
    pub const PRESET_CHANGED: u32 = 0x200;
    pub const AES_BACKUP: u32 = 0x400;
    pub const PREPARE_FOR_FIRMWARE_UPDATE: u32 = 0x800;
    pub const TELNET_ENABLED: u32 = 0x8000;
    pub const LOCK_FRONT_PANEL_KEYS: u32 = 0x80000;
    /// Bits the client must never change.
    pub const READ_ONLY_MASK: u32 = 0xFF00_003F;
}

impl Model {
    pub fn input_channels(&self) -> impl Iterator<Item = u8> {
        0..self.inputs
    }

    pub fn output_channels(&self) -> impl Iterator<Item = u8> {
        OUTPUT_BASE..OUTPUT_BASE + self.outputs
    }

    pub fn channels(&self) -> impl Iterator<Item = u8> {
        self.input_channels().chain(self.output_channels())
    }

    pub fn peq_bands(&self, ch: u8) -> u8 {
        if ch >= OUTPUT_BASE {
            self.output_peq_bands
        } else {
            self.input_peq_bands
        }
    }

    /// Index of the first BLC band filter in struct PEQ.
    pub const BLC_PEQ_BASE: u8 = 15;

    pub fn matches(&self, skin: [u8; 3]) -> bool {
        self.skin == skin
    }

    /// Every per-channel parameter of `ch`, in signal-flow order.
    pub fn channel_params(&self, ch: u8) -> Vec<Param> {
        let out = ch >= OUTPUT_BASE;
        let k = |s: StructId, m: MemberId, i: u8| Key::new(s, m, ch, i);
        let mut v = Vec::new();
        let mut p = |def: &'static ParamDef, idx: u8| {
            v.push(Param {
                def,
                key: k(def.struct_id, def.member_id, idx),
            })
        };
        if !out {
            p(&INPUT_SELECT, 0);
        }
        p(&NAME, 0);
        p(&GAIN, 0);
        p(&MUTE, 0);
        p(&INVERT, 0);
        if out {
            p(&DELAY_OUT, 0);
            p(&ALIGN_DELAY, 0);
        } else {
            p(&DELAY_IN, 0);
        }
        p(&HPF_FREQ, 0);
        p(if out { &HPF_TYPE_OUT } else { &HPF_TYPE_IN }, 0);
        p(&HPF_ON, 0);
        p(&LPF_FREQ, 0);
        p(if out { &LPF_TYPE_OUT } else { &LPF_TYPE_IN }, 0);
        p(&LPF_ON, 0);
        for b in 0..self.peq_bands(ch) {
            for d in [&PEQ_TYPE, &PEQ_FREQ, &PEQ_Q, &PEQ_GAIN, &PEQ_ON] {
                p(d, b);
            }
        }
        p(&COMP_GAIN, 0);
        p(&COMP_RELEASE, 0);
        p(&COMP_HOLD, 0);
        p(&COMP_RATIO, 0);
        for n in 0..self.blc_bands {
            for d in [&BLC_TYPE, &BLC_FREQ, &BLC_Q, &BLC_ON] {
                p(d, Self::BLC_PEQ_BASE + n);
            }
            for d in [&BLC_THRESHOLD, &BLC_RATIO, &BLC_ATTACK, &BLC_RELEASE] {
                p(d, 1 + n);
            }
        }
        p(
            if out {
                &LIM_THRESHOLD_OUT
            } else {
                &LIM_THRESHOLD_IN
            },
            0,
        );
        p(&LIM_RELEASE, 0);
        p(&LIM_ATTACK, 0);
        if out {
            for i in self.input_channels() {
                p(&MIXER, i);
            }
        }
        if ch.is_multiple_of(2) {
            p(&LINK, 2);
        }
        v
    }

    pub fn global_params(&self) -> Vec<Param> {
        let g = |def: &'static ParamDef| Param {
            def,
            key: Key::new(def.struct_id, def.member_id, 0, 0),
        };
        vec![
            g(&UNIT_NAME),
            g(&SW_VERSION),
            g(&BUILD_NUMBER),
            g(&MODEL_FIRMWARE),
            g(&MODEL_NAME),
            g(&CURRENT_USER),
            g(&ACCESS_RIGHTS),
            g(&HW_STATUS),
            g(&STANDBY_DELAY),
            g(&STARTUP_PRESET),
            g(&IP),
            g(&SUBNET),
            g(&PRESET_NUMBER),
            g(&PRESET_NAME),
        ]
    }

    /// Preset slot names (9,16,n,0), n = 1..=presets.
    pub fn preset_name_keys(&self) -> Vec<Key> {
        (1..=self.presets)
            .map(|n| Key::new(StructId::PRESET_GLOBAL, MemberId::SHORT_NAME, n, 0))
            .collect()
    }

    /// All parameters dspctl knows for this model.
    pub fn all_params(&self) -> Vec<Param> {
        let mut v = self.global_params();
        for ch in self.channels() {
            v.extend(self.channel_params(ch));
        }
        v
    }

    /// Look up the descriptor of a key.
    pub fn param(&self, key: &Key) -> Option<Param> {
        if key.struct_id == StructId::PRESET_GLOBAL
            && key.member_id == MemberId::SHORT_NAME
            && key.channel > 0
        {
            return Some(Param {
                def: &PRESET_NAME,
                key: *key,
            });
        }
        if key.struct_id == StructId::COMMAND {
            return Some(Param {
                def: &COMMAND,
                key: *key,
            });
        }
        self.all_params().into_iter().find(|p| p.key == *key)
    }
}

/// Validate a write before it goes on the wire. Returns the raw value to send
/// (clamped) or an error for writes dspctl refuses.
pub fn check_write(model: &Model, key: &Key, raw: i64) -> Result<i64, String> {
    if key.struct_id == StructId::COMMAND {
        if command::FORBIDDEN.contains(&key.index) || !COMMANDS.iter().any(|(c, _)| *c == key.index)
        {
            return Err(format!("command {} is not allowed", key.index));
        }
        return Ok(1);
    }
    if key.struct_id == StructId::GLOBAL {
        match key.member_id {
            MemberId::MODEL_NUMBER | MemberId::CURRENT_USER => return Err("read-only key".into()),
            MemberId::HARDWARE_STATUS_FLAGS => {
                if raw as u32 & status::PREPARE_FOR_FIRMWARE_UPDATE != 0 {
                    return Err("firmware-update flag".into());
                }
                return Ok(raw);
            }
            _ => {}
        }
    }
    match model.param(key) {
        Some(p) => match p.def.kind {
            Kind::ReadOnly => match key.member_id {
                // Writable through dedicated flows.
                MemberId::IP | MemberId::SUBNET_MASK | MemberId::STARTUP_PRESET => Ok(raw),
                _ => Err(format!("{} is read-only", p.def.id)),
            },
            _ => Ok(p.def.clamp(raw)),
        },
        None => Err(format!("unknown key {key}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skin_id_lookup() {
        for m in MODELS {
            let [a, b, c] = m.skin;
            assert!(std::ptr::eq(
                by_skin_id(&format!("{a}_{b}_{c}")).unwrap(),
                *m
            ));
        }
        assert!(by_skin_id("9_9_9").is_none());
        assert!(by_skin_id("1_10").is_none());
        assert!(by_skin_id("1_10_51_2").is_none());
        assert!(by_skin_id("x").is_none());
    }

    #[test]
    fn sbd44_layout() {
        let m = &SBD44_D4;
        assert_eq!(m.channels().count(), 8);
        let in1 = m.channel_params(0);
        assert!(
            in1.iter()
                .any(|p| p.key == Key::new(StructId::PEQ, MemberId::FREQ, 0, 14))
        );
        let out1 = m.channel_params(128);
        assert!(
            !out1
                .iter()
                .any(|p| p.key == Key::new(StructId::PEQ, MemberId::FREQ, 128, 14))
        );
        assert!(
            out1.iter()
                .any(|p| p.key == Key::new(StructId::MIXER, MemberId::GAIN, 128, 3))
        );
        // Keys are unique.
        let all = m.all_params();
        let mut keys: Vec<_> = all.iter().map(|p| p.key).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), all.len());
    }

    #[test]
    fn output_limiter_is_capped() {
        let k = Key::new(StructId::LIMITER, MemberId::THRESHOLD, 128, 0);
        assert_eq!(check_write(&SBD44_D4, &k, 2400), Ok(1260));
        let k = Key::new(StructId::LIMITER, MemberId::THRESHOLD, 0, 0);
        assert_eq!(check_write(&SBD44_D4, &k, 2400), Ok(2400));
    }

    #[test]
    fn output_processing_is_speaker_layer() {
        let m = &SBD44_D4;
        for p in m.channel_params(128) {
            let speaker = matches!(
                p.def.id.split('.').next(),
                Some("hpf" | "lpf" | "peq" | "limiter" | "comp" | "blc" | "invert" | "delay")
            );
            assert_eq!(p.layer() == Layer::Speaker, speaker, "{}", p.def.id);
        }
        // Input processing stays editable without installer mode
        // (BLC enable and polarity are developer-only in the vendor skin).
        for p in m.channel_params(0) {
            if !matches!(p.def.id, "invert" | "blc.on") {
                assert_ne!(p.layer(), Layer::Speaker, "{}", p.def.id);
            }
        }
    }

    #[test]
    fn forbidden_commands() {
        let k = Key::new(
            StructId::COMMAND,
            MemberId::COMMAND,
            0,
            command::STORE_FACTORY_DEFAULTS,
        );
        assert!(check_write(&SBD44_D4, &k, 1).is_err());
        let k = Key::new(
            StructId::COMMAND,
            MemberId::COMMAND,
            0,
            command::LOAD_PRESET,
        );
        assert_eq!(check_write(&SBD44_D4, &k, 1), Ok(1));
        let k = Key::new(StructId::GLOBAL, MemberId::MODEL_NUMBER, 0, 0);
        assert!(check_write(&SBD44_D4, &k, 1).is_err());
    }

    #[test]
    fn display_values() {
        assert_eq!(GAIN.display(-1100), "-11.00 dB");
        assert_eq!(PEQ_Q.display(14), "1.4");
        assert_eq!(PEQ_TYPE.display(131), "Low shelf");
        assert_eq!(COMP_RATIO.display(40), "4.0:1");
    }
}
