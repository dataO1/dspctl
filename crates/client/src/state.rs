//! Cached view of a unit.

use std::collections::BTreeMap;

use dspctl_proto::value::Value;
use dspctl_proto::Key;

/// Meter snapshot. Values are signed dB as sent by the unit.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct Meters {
    pub vu_in: Vec<i8>,
    pub vu_out: Vec<i8>,
    /// Gain reduction in dB (positive = reduction).
    pub gr_in: Vec<i8>,
    pub gr_out: Vec<i8>,
    /// Latest temperature reading in °C, if any.
    pub temperature: Option<i32>,
}

/// Everything known about a unit.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct State {
    #[serde(serialize_with = "ser_values")]
    pub values: BTreeMap<Key, Value>,
    pub meters: Meters,
}

fn ser_values<S: serde::Serializer>(v: &BTreeMap<Key, Value>, s: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut m = s.serialize_map(Some(v.len()))?;
    for (k, val) in v {
        m.serialize_entry(&k.to_string(), val)?;
    }
    m.end()
}

impl State {
    pub fn get(&self, key: &Key) -> Option<&Value> {
        self.values.get(key)
    }

    pub fn int(&self, key: &Key) -> Option<i64> {
        self.values.get(key).and_then(Value::as_int)
    }

    pub fn text(&self, key: &Key) -> Option<&str> {
        self.values.get(key).and_then(Value::as_str)
    }
}
