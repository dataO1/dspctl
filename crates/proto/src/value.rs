//! Typed values and their wire encoding (big-endian, per [`Format`]).

use crate::Error;
use crate::key::{Format, MemberId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Int(i64),
    Str(String),
}

impl Value {
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(v) => Some(*v),
            Value::Str(_) => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s),
            Value::Int(_) => None,
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Int(v) => write!(f, "{v}"),
            Value::Str(s) => write!(f, "{s:?}"),
        }
    }
}

pub fn encode(format: Format, v: &Value) -> Vec<u8> {
    match (format, v) {
        (Format::Str(n), Value::Str(s)) => encode_text(s, n),
        (Format::Str(n), Value::Int(i)) => encode_text(&i.to_string(), n),
        (f, Value::Int(i)) => encode_int(f, *i),
        (f, Value::Str(s)) => encode_int(f, s.trim().parse().unwrap_or(0)),
    }
}

/// Characters the unit accepts in names and passwords (protocol.md 5.1).
pub fn is_allowed_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || " #$%&*\"+!?/-_.,^@<>=;:{}[]|()".contains(c)
}

/// Text fields: keep allowed ASCII, pad with spaces, truncate. No NUL.
pub fn encode_text(s: &str, n: usize) -> Vec<u8> {
    let mut b: Vec<u8> = s
        .chars()
        .filter(|c| is_allowed_char(*c))
        .map(|c| c as u8)
        .take(n)
        .collect();
    b.resize(n, b' ');
    b
}

fn encode_int(format: Format, i: i64) -> Vec<u8> {
    match format {
        Format::I8 => (i as i8).to_be_bytes().to_vec(),
        Format::U8 => (i as u8).to_be_bytes().to_vec(),
        Format::I16 => (i as i16).to_be_bytes().to_vec(),
        Format::U16 => (i as u16).to_be_bytes().to_vec(),
        Format::I32 => (i as i32).to_be_bytes().to_vec(),
        Format::U32 => (i as u32).to_be_bytes().to_vec(),
        Format::Str(_) => unreachable!(),
    }
}

pub fn decode(format: Format, b: &[u8]) -> Result<Value, Error> {
    let need = format.size();
    if b.len() < need {
        return Err(Error::ValueSize(b.len()));
    }
    let b = &b[..need];
    Ok(match format {
        Format::I8 => Value::Int(i64::from(b[0] as i8)),
        Format::U8 => Value::Int(i64::from(b[0])),
        Format::I16 => Value::Int(i64::from(i16::from_be_bytes([b[0], b[1]]))),
        Format::U16 => Value::Int(i64::from(u16::from_be_bytes([b[0], b[1]]))),
        Format::I32 => Value::Int(i64::from(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))),
        Format::U32 => Value::Int(i64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))),
        Format::Str(_) => {
            let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
            Value::Str(String::from_utf8_lossy(&b[..end]).trim_end().to_string())
        }
    })
}

/// Engineering value (dB, ms, Q, ...) -> raw integer, using the member scale.
pub fn to_raw(member: MemberId, eng: f64) -> i64 {
    (eng * member.scale()).round() as i64
}

/// Raw integer -> engineering value.
pub fn from_raw(member: MemberId, raw: i64) -> f64 {
    raw as f64 / member.scale()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_codec() {
        let raw = to_raw(MemberId::GAIN, -11.0);
        assert_eq!(raw, -1100);
        let b = encode(MemberId::GAIN.format(), &Value::Int(raw));
        assert_eq!(b, vec![0xfb, 0xb4]);
        assert_eq!(
            decode(MemberId::GAIN.format(), &b).unwrap(),
            Value::Int(-1100)
        );
    }

    #[test]
    fn delay_is_u32_microseconds() {
        let b = encode(
            MemberId::DELAY.format(),
            &Value::Int(to_raw(MemberId::DELAY, 100.0)),
        );
        assert_eq!(b, 100_000u32.to_be_bytes().to_vec());
    }

    #[test]
    fn names_are_nul_padded() {
        let b = encode(MemberId::SHORT_NAME.format(), &Value::Str("Sub".into()));
        assert_eq!(b.len(), 16);
        assert_eq!(&b[3..], &[b' '; 13]);
        assert_eq!(
            decode(MemberId::SHORT_NAME.format(), &b).unwrap(),
            Value::Str("Sub".into())
        );
    }
}
