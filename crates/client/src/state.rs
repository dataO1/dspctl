//! Cached view of a unit.

use std::collections::BTreeMap;

use dspctl_proto::Key;
use dspctl_proto::value::Value;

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
    /// Output voltage (V RMS) per output, if the unit reports amplifier
    /// readings (fragment 12). Empty when it does not.
    pub out_voltage: Vec<f32>,
    /// Output current (A RMS) per output, same source; 0 below 0.3 A.
    pub out_current: Vec<f32>,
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

/// Decode an amplifier-readings fragment (opcode 12): one `(v, i)` byte pair
/// per output from channel 128 (protocol.md 4.3).
/// `V = 10^((v/4 - 3.75)/20)`, `I = 10^((i/4 - 13.75)/20)`, `I < 0.3 -> 0`.
pub fn amp_readings(data: &[u8]) -> (Vec<f32>, Vec<f32>) {
    let mut volts = Vec::new();
    let mut amps = Vec::new();
    for pair in data.as_chunks::<2>().0 {
        let v = 10f32.powf((f32::from(pair[0]) / 4.0 - 3.75) / 20.0);
        let mut i = 10f32.powf((f32::from(pair[1]) / 4.0 - 13.75) / 20.0);
        if i < 0.3 {
            i = 0.0;
        }
        volts.push(v);
        amps.push(i);
    }
    (volts, amps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amp_reading_scale() {
        // v byte 15 -> 10^0 = 1 V; i byte 55 -> 10^0 = 1 A.
        let (v, i) = amp_readings(&[15, 55, 0, 0]);
        assert!((v[0] - 1.0).abs() < 1e-6);
        assert!((i[0] - 1.0).abs() < 1e-6);
        assert_eq!(i[1], 0.0);
    }
}
