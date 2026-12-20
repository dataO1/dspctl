//! Every request frame captured from the real vendor client must decode with
//! our decoder and re-encode to identical bytes; labeled frames must map to
//! the expected keys and values.

use dspctl_proto::frame::{Item, Request, RequestBuilder};
use dspctl_proto::key::{Key, MemberId, OUTPUT_BASE, StructId};

fn frames() -> Vec<(String, Vec<u8>)> {
    let text = include_str!("../testdata/zerodsp_requests.txt");
    let mut label = String::new();
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(l) = line.strip_prefix("# ") {
            label = l.to_string();
        } else if !line.trim().is_empty() {
            let bytes = line
                .split_whitespace()
                .map(|b| u8::from_str_radix(b, 16).unwrap())
                .collect();
            out.push((label.clone(), bytes));
        }
    }
    out
}

#[test]
fn all_captured_requests_roundtrip() {
    let frames = frames();
    assert!(frames.len() >= 100);
    for (label, wire) in &frames {
        let req = Request::decode(wire).unwrap_or_else(|e| panic!("{label}: {e}: {wire:02x?}"));
        let mut b = RequestBuilder::new();
        for it in &req.items {
            b.push(it.clone());
        }
        assert_eq!(&b.build(req.hw_id, req.pc_id), wire, "{label}");
        for it in &req.items {
            let k = match it {
                Item::Get(k) | Item::Set(k, _) => k,
            };
            // Every key the vendor touched is a real channel of a 4x4 unit.
            assert!(
                k.channel < 4
                    || (OUTPUT_BASE..OUTPUT_BASE + 4).contains(&k.channel)
                    || k.channel == 0,
                "{label}: {k}"
            );
        }
    }
}

fn set_items(wire: &[u8]) -> Vec<(Key, Vec<u8>)> {
    Request::decode(wire)
        .unwrap()
        .items
        .into_iter()
        .filter_map(|i| match i {
            Item::Set(k, v) => Some((k, v)),
            Item::Get(_) => None,
        })
        .collect()
}

#[test]
fn labeled_gain_frames() {
    // Labels like "[OK] IN1   -11 dB readback=-11 ..." or "Input 2 gain=-12 dB".
    let mut checked = 0;
    for (label, wire) in frames() {
        let l = label.split(": ").nth(1).unwrap_or("");
        let Some(rest) = l.strip_prefix("[OK] IN") else {
            continue;
        };
        let mut it = rest.split_whitespace();
        let ch: u8 = it.next().unwrap().parse().unwrap();
        let db: f64 = it.next().unwrap().parse().unwrap();
        let sets = set_items(&wire);
        assert_eq!(sets.len(), 1, "{label}");
        let (k, v) = &sets[0];
        assert_eq!(
            *k,
            Key::new(StructId::GAIN, MemberId::GAIN, ch - 1, 0),
            "{label}"
        );
        assert_eq!(
            i16::from_be_bytes([v[0], v[1]]),
            (db * 100.0).round() as i16,
            "{label}"
        );
        checked += 1;
    }
    assert!(checked > 5, "only {checked} labeled gain frames");
}

#[test]
fn labeled_peq_frequency_frames() {
    let mut checked = 0;
    for (label, wire) in frames() {
        // "outputs.1.peq.10.frequency -> 1200; status=performed; ..."
        let l = label.split(": ").nth(1).unwrap_or("");
        let Some((path, rest)) = l.split_once(" -> ") else {
            continue;
        };
        let parts: Vec<&str> = path.split('.').collect();
        if parts.len() != 5 || parts[0] != "outputs" || parts[2] != "peq" || parts[4] != "frequency"
        {
            continue;
        }
        let out: u8 = parts[1].parse().unwrap();
        let band: u8 = parts[3].parse().unwrap();
        let hz: u16 = rest.split(';').next().unwrap().trim().parse().unwrap();
        let sets = set_items(&wire);
        let Some((k, v)) = sets.iter().find(|(k, _)| k.member_id == MemberId::FREQ) else {
            continue;
        };
        assert_eq!(
            *k,
            Key::new(
                StructId::PEQ,
                MemberId::FREQ,
                OUTPUT_BASE + out - 1,
                band - 1
            ),
            "{label}"
        );
        assert_eq!(u16::from_be_bytes([v[0], v[1]]), hz, "{label}");
        checked += 1;
    }
    assert!(checked >= 2, "only {checked} labeled PEQ frames");
}
