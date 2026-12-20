//! End-to-end tests against the simulator over real TCP sockets.

use std::time::Duration;

use dspctl_proto::frame::opcode;
use dspctl_proto::key::{command, user};
use dspctl_proto::{
    Announcement, Item, Key, MemberId as M, Reply, RequestBuilder, StructId as S, announce,
};
use dspctl_sim::{MeterFrame, SimConfig, SimHandle, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const T: Duration = Duration::from_secs(3);

fn k(s: u8, m: u8, c: u8, i: u8) -> Key {
    Key::new(S(s), M(m), c, i)
}

fn hex(s: &str) -> Vec<u8> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).unwrap())
        .collect()
}

async fn sim(cfg: SimConfig) -> (SimHandle, TcpStream) {
    let h = dspctl_sim::spawn(cfg).await.unwrap();
    let s = TcpStream::connect(h.local_addr()).await.unwrap();
    (h, s)
}

async fn read_reply_bytes(s: &mut TcpStream) -> Vec<u8> {
    let mut head = [0u8; 10];
    timeout(T, s.read_exact(&mut head))
        .await
        .expect("reply timeout")
        .unwrap();
    assert_eq!(&head[..3], b"DDW", "{head:02x?}");
    let len = Reply::frame_len(&head).unwrap();
    let mut f = head.to_vec();
    f.resize(len, 0);
    timeout(T, s.read_exact(&mut f[10..]))
        .await
        .expect("reply body timeout")
        .unwrap();
    f
}

async fn req(s: &mut TcpStream, items: Vec<Item>, id: u8) -> Reply {
    let mut b = RequestBuilder::new();
    for it in items {
        b.push(it);
    }
    s.write_all(&b.build(0, id)).await.unwrap();
    let r = Reply::decode(&read_reply_bytes(s).await).unwrap();
    assert_eq!(r.pc_id, id);
    r
}

fn rsps(r: &Reply) -> Vec<(Key, Vec<u8>)> {
    r.fragments
        .iter()
        .filter(|f| f.opcode == opcode::RSP)
        .map(|f| {
            let (k, v) = f.key_value().unwrap();
            (k, v.to_vec())
        })
        .collect()
}

fn rsp_of(r: &Reply, key: Key) -> Vec<u8> {
    rsps(r)
        .into_iter()
        .find(|(kk, _)| *kk == key)
        .map(|(_, v)| v)
        .unwrap_or_else(|| panic!("no RSP for {key} in {r:?}"))
}

fn ops(r: &Reply) -> Vec<u8> {
    r.fragments.iter().map(|f| f.opcode).collect()
}

fn get(key: Key) -> Item {
    Item::Get(key)
}

fn set(key: Key, v: impl Into<Vec<u8>>) -> Item {
    Item::Set(key, v.into())
}

fn s16(v: i16) -> Vec<u8> {
    v.to_be_bytes().to_vec()
}

fn name16(s: &str) -> Vec<u8> {
    let mut b = s.as_bytes().to_vec();
    b.resize(16, b' ');
    b
}

const METERS: [u8; 5] = [
    opcode::VU_DATA_IN,
    opcode::VU_DATA_OUT,
    opcode::GR_DATA_IN,
    opcode::GR_DATA_OUT,
    opcode::ADC,
];

#[tokio::test]
async fn probe_returns_announcement() {
    let (h, mut s) = sim(SimConfig::local()).await;
    s.write_all(&announce::discovery_probe()).await.unwrap();
    let mut a = [0u8; 42];
    timeout(T, s.read_exact(&mut a)).await.unwrap().unwrap();
    let ann = Announcement::parse(&a).unwrap();
    assert_eq!(ann.skin_id(), "1_10_51");
    assert_eq!(ann.mac, SimConfig::default().mac);
    assert_eq!(a.to_vec(), h.announcement());
    h.shutdown().await;
}

#[tokio::test]
async fn empty_poll_returns_meters_and_checksum() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let r = req(&mut s, vec![], 1).await;
    assert_eq!(ops(&r), METERS.to_vec());
    assert_eq!(r.fragments[0].data.len(), 4);
    let adc = &r.fragments[4].data;
    assert_eq!(adc[0], 24);
    assert!((35..=45).contains(&adc[1]), "temperature {}", adc[1]);
    // ADC index rotates like the capture.
    let r2 = req(&mut s, vec![], 2).await;
    assert_eq!(r2.fragments[4].data[0], 30);
    assert_eq!(h.requests_seen(), 2);
    h.shutdown().await;
}

#[tokio::test]
async fn get_input_gain_returns_rsp_only() {
    let (h, mut s) = sim(SimConfig::local()).await;
    h.set_value(k(0, 0, 0, 0), Value::Int(-1100));
    let r = req(&mut s, vec![get(k(0, 0, 0, 0))], 1).await;
    assert_eq!(ops(&r), vec![opcode::RSP]);
    assert_eq!(rsp_of(&r, k(0, 0, 0, 0)), vec![0xfb, 0xb4]);
    h.shutdown().await;
}

fn doc_cfg() -> SimConfig {
    SimConfig {
        fixed_meters: Some(MeterFrame::DOC_EXAMPLE),
        ..SimConfig::local()
    }
}

/// protocol.md 8 E3: byte-exact with E3-style meters in GET replies.
#[tokio::test]
async fn e3_get_input_gain_byte_exact() {
    let (h, mut s) = sim(SimConfig {
        meters_in_get_replies: true,
        ..doc_cfg()
    })
    .await;
    h.set_value(k(0, 0, 0, 0), Value::Int(-1100));
    s.write_all(&hex("00 0b 44 4a ea 2a 62 d7 7b 2a 09 fd 00 ff 02 82"))
        .await
        .unwrap();
    let want = hex(
        "44 44 57 00 00 00 00 02 00 27 e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d \
         7b ea d3 b1 53 80 1b 58 17 56 f3 01 36 22 e9 d6 d6 de f8",
    );
    assert_eq!(read_reply_bytes(&mut s).await, want);
    h.shutdown().await;
}

/// protocol.md 8 E4, E5, E6a, E6b: byte-exact replies.
#[tokio::test]
async fn e4_to_e6_byte_exact() {
    let (h, mut s) = sim(doc_cfg()).await;
    let cases = [
        // E4 SET output 2 mute on
        (
            "00 0b 44 4a ed 2a 65 d9 fa 2a 62 fd 00 ff 03 67",
            "44 44 57 00 00 00 00 03 00 26 e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d \
             7b ea d3 b1 53 80 1b 58 17 56 fc 06 38 a3 e9 2c 6b 9d",
        ),
        // E5 SET out1 PEQ band 3 freq 1000
        (
            "00 0c 44 4a ed 25 67 d6 fb 28 60 ff fd 00 ff 04 9b",
            "44 44 57 00 00 00 00 04 00 27 e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d \
             7b ea d3 b1 53 80 1b 58 17 56 f3 04 37 a2 eb 2e 8a de da",
        ),
        // E6a select preset 2
        (
            "00 0e 44 4a ed 27 6b c5 7b 2a 63 17 b2 86 fd 00 ff 05 d8",
            "44 44 57 00 00 00 00 05 00 29 e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d \
             7b ea d3 b1 53 80 1b 58 17 56 f1 08 24 22 e9 2d 62 d7 79 23 b4",
        ),
        // E6b cmdLoadPreset, echo 1
        (
            "00 0b 44 4a ed 2a 69 cd 7b 2b 62 fd 00 ff 06 fa",
            "44 44 57 00 00 00 00 06 00 26 e8 2b c0 78 d5 85 61 11 26 10 6d 30 63 34 4d 2b 36 5a 17 2d \
             7b ea d3 b1 53 80 1b 58 17 56 fc 0a 2c 22 e8 2c 6b 05",
        ),
    ];
    for (i, (rq, rp)) in cases.into_iter().enumerate() {
        s.write_all(&hex(rq)).await.unwrap();
        assert_eq!(read_reply_bytes(&mut s).await, hex(rp), "request {rq}");
        if i == 1 {
            assert_eq!(h.value(k(7, 14, 129, 0)), Some(Value::Int(1)));
            assert_eq!(h.value(k(5, 1, 128, 2)), Some(Value::Int(1000)));
        }
    }
    // The recall restored preset 2's DSP state.
    assert_eq!(h.value(k(7, 14, 129, 0)), Some(Value::Int(0)));
    assert_eq!(h.value(k(9, 16, 0, 0)), Some(Value::Str("Preset 2".into())));
    // Preset 2 has 24 dB limiters everywhere (device-model.md 7.3).
    assert_eq!(h.value(k(6, 4, 128, 0)), Some(Value::Int(2400)));
    h.shutdown().await;
}

/// protocol.md 8 G3: the periodic refresh gets five RSPs and no meters,
/// matching the captured reply's fragments.
#[tokio::test]
async fn g3_refresh_reply_matches_capture() {
    let (h, mut s) = sim(SimConfig::local()).await;
    s.write_all(&hex(
        "00 27 44 4a ea 2a 6f f4 7b 2a 09 14 b5 83 c6 96 64 58 4e 2c 31 54 1e 2b \
         11 e9 d4 b6 4f 87 03 2a 14 54 fc 0f ea 2d 08 fd 00 ff 1b e2",
    ))
    .await
    .unwrap();
    let r = Reply::decode(&read_reply_bytes(&mut s).await).unwrap();
    let mut want = vec![vec![0x0d, 0x23, 0, 0, 0, 0, 0x70, 0x01]];
    for ch in 0..4 {
        want.push(vec![7, 14, ch, 0, 0]);
    }
    let got: Vec<Vec<u8>> = r.fragments.iter().map(|f| f.data.clone()).collect();
    assert_eq!(ops(&r), vec![opcode::RSP; 5]);
    assert_eq!(got, want);
    h.shutdown().await;
}

#[tokio::test]
async fn set_output_mute_echo() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let r = req(&mut s, vec![set(k(7, 14, 129, 0), [1])], 1).await;
    assert_eq!(&ops(&r)[..5], &METERS);
    assert_eq!(rsp_of(&r, k(7, 14, 129, 0)), vec![1]);
    assert_eq!(h.value(k(7, 14, 129, 0)), Some(Value::Int(1)));
    // Output meter of a muted channel is at the floor.
    let r = req(&mut s, vec![], 2).await;
    assert_eq!(r.fragments[1].data[1] as i8, -128);
    h.shutdown().await;
}

#[tokio::test]
async fn output_limiter_is_clamped() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let r = req(&mut s, vec![set(k(6, 4, 128, 0), s16(2400))], 1).await;
    assert_eq!(rsp_of(&r, k(6, 4, 128, 0)), s16(1260));
    assert_eq!(h.value(k(6, 4, 128, 0)), Some(Value::Int(1260)));
    h.shutdown().await;
}

#[tokio::test]
async fn peq_freq_set_get() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let key = k(5, 1, 128, 2);
    assert_eq!(
        rsp_of(&req(&mut s, vec![get(key)], 1).await, key),
        80u16.to_be_bytes()
    );
    let r = req(&mut s, vec![set(key, 1234u16.to_be_bytes())], 2).await;
    assert_eq!(rsp_of(&r, key), 1234u16.to_be_bytes());
    assert_eq!(
        rsp_of(&req(&mut s, vec![get(key)], 3).await, key),
        1234u16.to_be_bytes()
    );
    // Out-of-range frequency is clamped to 20..20000.
    let r = req(&mut s, vec![set(key, 30000u16.to_be_bytes())], 4).await;
    assert_eq!(rsp_of(&r, key), 20000u16.to_be_bytes());
    h.shutdown().await;
}

#[tokio::test]
async fn preset_store_and_recall() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let gain = k(0, 0, 1, 0);
    let slot7 = k(9, 16, 7, 0);
    assert_eq!(
        rsp_of(&req(&mut s, vec![get(slot7)], 1).await, slot7),
        name16("Empty")
    );
    req(&mut s, vec![set(gain, s16(-600))], 2).await;
    assert_eq!(
        h.value(k(13, 35, 0, 0)).unwrap().as_int().unwrap() & 0x200,
        0x200
    );
    req(
        &mut s,
        vec![
            set(k(9, 18, 0, 0), 7u32.to_be_bytes()),
            set(k(9, 16, 0, 0), name16("Club Night")),
        ],
        3,
    )
    .await;
    let r = req(
        &mut s,
        vec![set(k(11, 26, 0, command::SAVE_PRESET), [1])],
        4,
    )
    .await;
    assert_eq!(rsp_of(&r, k(11, 26, 0, 2)), vec![1]);
    assert_eq!(
        rsp_of(&req(&mut s, vec![get(slot7)], 5).await, slot7),
        name16("Club Night")
    );
    // Change state, then recall slot 7.
    req(
        &mut s,
        vec![set(gain, s16(300)), set(k(9, 16, 0, 0), name16("scratch"))],
        6,
    )
    .await;
    req(&mut s, vec![set(k(9, 18, 0, 0), 7u32.to_be_bytes())], 7).await;
    let r = req(
        &mut s,
        vec![set(k(11, 26, 0, command::LOAD_PRESET), [1])],
        8,
    )
    .await;
    assert_eq!(rsp_of(&r, k(11, 26, 0, 1)), vec![1]);
    assert_eq!(h.value(gain), Some(Value::Int(-600)));
    assert_eq!(
        h.value(k(9, 16, 0, 0)),
        Some(Value::Str("Club Night".into()))
    );
    assert_eq!(
        h.value(k(13, 35, 0, 0)).unwrap().as_int().unwrap() & 0x200,
        0
    );
    h.shutdown().await;
}

#[tokio::test]
async fn standby_sets_status_bit_and_floors_meters() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let r = req(
        &mut s,
        vec![set(k(11, 26, 0, command::GOTO_STANDBY), [1])],
        1,
    )
    .await;
    assert_eq!(rsp_of(&r, k(11, 26, 0, 4)), vec![1]);
    let st = rsp_of(
        &req(&mut s, vec![get(k(13, 35, 0, 0))], 2).await,
        k(13, 35, 0, 0),
    );
    assert_eq!(u32::from_be_bytes(st.try_into().unwrap()) & 0x4, 0x4);
    let r = req(&mut s, vec![], 3).await;
    assert!(
        r.fragments[0]
            .data
            .iter()
            .chain(&r.fragments[1].data)
            .all(|&b| b as i8 == -128)
    );
    req(
        &mut s,
        vec![set(k(11, 26, 0, command::EXIT_STANDBY), [1])],
        4,
    )
    .await;
    assert_eq!(h.value(k(13, 35, 0, 0)).unwrap().as_int().unwrap() & 0x4, 0);
    h.shutdown().await;
}

#[tokio::test]
async fn forbidden_command_is_violation_without_effect() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let r = req(
        &mut s,
        vec![set(k(11, 26, 0, command::CLEAR_USER_PRESETS), [1])],
        1,
    )
    .await;
    assert_eq!(rsp_of(&r, k(11, 26, 0, 27)), vec![0]);
    assert_eq!(h.violations().len(), 1);
    assert_eq!(h.value(k(9, 16, 2, 0)), Some(Value::Str("Preset 2".into())));
    // MODEL_NUMBER write, FACTORY item and firmware-update flag: all refused.
    let before = h.value(k(13, 48, 0, 0));
    req(&mut s, vec![set(k(13, 48, 0, 0), 7u32.to_be_bytes())], 2).await;
    assert_eq!(h.value(k(13, 48, 0, 0)), before);
    // Hand-build a FACTORY (opcode 10) item: same layout as SET.
    let mut b = RequestBuilder::new();
    b.push(set(k(0, 0, 0, 0), s16(500)));
    let mut fac = b.build(0, 3);
    fac[4] ^= opcode::SET ^ opcode::FACTORY;
    let n = fac.len();
    fac[n - 1] ^= opcode::SET ^ opcode::FACTORY;
    s.write_all(&fac).await.unwrap();
    Reply::decode(&read_reply_bytes(&mut s).await).unwrap();
    assert_eq!(h.value(k(0, 0, 0, 0)), Some(Value::Int(0)));
    req(
        &mut s,
        vec![set(k(13, 35, 0, 0), 0x7801u32.to_be_bytes())],
        4,
    )
    .await;
    assert_eq!(h.value(k(13, 35, 0, 0)), Some(Value::Int(0x7001)));
    assert_eq!(h.violations().len(), 4, "{:?}", h.violations());
    h.shutdown().await;
}

#[tokio::test]
async fn byte_split_request_is_reassembled() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let mut b = RequestBuilder::new();
    b.push(set(k(0, 0, 130, 0), s16(-300)));
    b.push(get(k(14, 16, 130, 0)));
    for byte in b.build(0, 9) {
        s.write_all(&[byte]).await.unwrap();
        s.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let r = Reply::decode(&read_reply_bytes(&mut s).await).unwrap();
    assert_eq!(r.pc_id, 9);
    assert_eq!(rsp_of(&r, k(0, 0, 130, 0)), s16(-300));
    assert_eq!(rsp_of(&r, k(14, 16, 130, 0)), name16("Out 3"));
    h.shutdown().await;
}

#[tokio::test]
async fn never_send_ascii_is_violation() {
    let (h, mut s) = sim(SimConfig::local()).await;
    s.write_all(b"DDUPLOADFIRMWARE").await.unwrap();
    let mut reset = vec![0u8, 7, 0, 0];
    reset.extend([b'0'; 512]);
    s.write_all(&reset).await.unwrap();
    // The connection still serves requests and nothing was answered.
    let r = req(&mut s, vec![], 1).await;
    assert_eq!(ops(&r), METERS.to_vec());
    let v = h.violations();
    assert_eq!(v.len(), 2, "{v:?}");
    assert!(v[0].contains("DDUPLOADFIRMWARE"));
    h.shutdown().await;
}

#[tokio::test]
async fn bad_checksum_gets_ddn() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let mut f = RequestBuilder::new().build(0, 1);
    let n = f.len();
    f[n - 1] ^= 0x55;
    s.write_all(&f).await.unwrap();
    let mut d = [0u8; 10];
    timeout(T, s.read_exact(&mut d)).await.unwrap().unwrap();
    assert_eq!(&d[..3], b"DDN");
    assert_eq!(d[5], 4);
    // Length field pointing past the trailer: code 2.
    let mut f = RequestBuilder::new().build(0, 2);
    f[1] = 5;
    f.push(0);
    s.write_all(&f).await.unwrap();
    timeout(T, s.read_exact(&mut d)).await.unwrap().unwrap();
    assert_eq!((&d[..3], d[5]), (&b"DDN"[..], 2));
    assert_eq!(h.requests_seen(), 0);
    let r = req(&mut s, vec![], 3).await;
    assert_eq!(r.pc_id, 3);
    h.shutdown().await;
}

#[tokio::test]
async fn login_changes_current_user() {
    let (h, mut s) = sim(SimConfig {
        start_locked: true,
        ..SimConfig::local()
    })
    .await;
    let cu = k(13, 38, 0, 0);
    let pw = |p: &str| {
        let mut b = p.as_bytes().to_vec();
        b.resize(8, b' ');
        set(k(13, 29, 0, 0), b)
    };
    assert_eq!(h.value(cu), Some(Value::Int(user::LOCKED.into())));
    let r = req(&mut s, vec![pw("wrong")], 1).await;
    assert_eq!(rsp_of(&r, k(13, 29, 0, 0)), b"wrong   ".to_vec());
    assert_eq!(h.value(cu), Some(Value::Int(user::LOCKED.into())));
    req(&mut s, vec![pw("admin")], 2).await;
    assert_eq!(h.value(cu), Some(Value::Int(user::ADMIN.into())));
    let r = req(&mut s, vec![get(cu), get(k(13, 30, 0, 0))], 3).await;
    assert_eq!(rsp_of(&r, cu), 3u32.to_be_bytes());
    let rights = u32::from_be_bytes(rsp_of(&r, k(13, 30, 0, 0)).try_into().unwrap());
    assert_eq!(rights & 0xF, 0xF);
    h.shutdown().await;
}

#[tokio::test]
async fn get_substitution_extras() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let r = req(
        &mut s,
        vec![
            get(k(13, 30, 0, 0)),
            get(k(13, 33, 0, 0)),
            get(k(13, 38, 0, 0)),
        ],
        1,
    )
    .await;
    let keys: Vec<Key> = rsps(&r).into_iter().map(|(k, _)| k).collect();
    for want in [(13, 51), (13, 48), (13, 49), (13, 53), (13, 50), (13, 37)] {
        assert!(keys.contains(&k(want.0, want.1, 0, 0)), "missing {want:?}");
    }
    assert_eq!(rsp_of(&r, k(13, 33, 0, 0)), 0x0004_0000u32.to_be_bytes());
    assert_eq!(rsp_of(&r, k(13, 50, 0, 0)), name16("SBD44 D4"));
    // Unknown key: no RSP.
    let r = req(&mut s, vec![get(k(99, 1, 0, 0))], 2).await;
    assert!(r.fragments.is_empty());
    h.shutdown().await;
}

#[tokio::test]
async fn legacy_framed_request_is_answered() {
    let (h, mut s) = sim(SimConfig::local()).await;
    let mut b = RequestBuilder::new();
    b.push(get(k(13, 33, 0, 0)));
    let mut f = b.build(0x30, 1);
    f[..4].copy_from_slice(&[0x05, b'D', b'D', b'J']);
    let n = f.len();
    f[n - 1] = dspctl_proto::cipher::frame_checksum(&f[..n - 1]);
    s.write_all(&f).await.unwrap();
    let r = Reply::decode(&read_reply_bytes(&mut s).await).unwrap();
    assert_eq!(r.pc_id, 1);
    assert_eq!(rsp_of(&r, k(13, 33, 0, 0)), 0x0004_0000u32.to_be_bytes());
    h.shutdown().await;
}

#[tokio::test]
async fn split_replies_fault() {
    let cfg = SimConfig {
        faults: dspctl_sim::Faults {
            split_replies: true,
            ..Default::default()
        },
        ..SimConfig::local()
    };
    let (h, mut s) = sim(cfg).await;
    for id in 1..4 {
        let r = req(&mut s, vec![get(k(14, 16, 0, 0))], id).await;
        assert_eq!(rsp_of(&r, k(14, 16, 0, 0)), name16("In 1"));
    }
    h.shutdown().await;
}

#[tokio::test]
async fn enforce_rights_rejects_writes() {
    let cfg = SimConfig {
        start_locked: true,
        enforce_rights: true,
        ..SimConfig::local()
    };
    let (h, mut s) = sim(cfg).await;
    let r = req(&mut s, vec![set(k(0, 0, 0, 0), s16(-500))], 1).await;
    assert_eq!(rsp_of(&r, k(0, 0, 0, 0)), s16(0));
    // Locked may still load presets.
    let r = req(&mut s, vec![set(k(11, 26, 0, 1), [1])], 2).await;
    assert_eq!(rsp_of(&r, k(11, 26, 0, 1)), vec![1]);
    let r = req(&mut s, vec![set(k(11, 26, 0, 2), [1])], 3).await;
    assert_eq!(rsp_of(&r, k(11, 26, 0, 2)), vec![0]);
    h.shutdown().await;
}

#[tokio::test]
async fn state_file_persists() {
    let dir = std::env::temp_dir().join(format!("dspctl-sim-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let _ = std::fs::remove_file(&path);
    let cfg = SimConfig {
        state_file: Some(path.clone()),
        ..SimConfig::local()
    };
    let (h, mut s) = sim(cfg.clone()).await;
    req(&mut s, vec![set(k(14, 16, 0, 0), name16("Kick"))], 1).await;
    req(
        &mut s,
        vec![
            set(k(9, 18, 0, 0), 9u32.to_be_bytes()),
            set(k(11, 26, 0, 2), [1]),
        ],
        2,
    )
    .await;
    drop(s);
    h.shutdown().await;
    let (h, _s) = sim(cfg).await;
    assert_eq!(h.value(k(14, 16, 0, 0)), Some(Value::Str("Kick".into())));
    assert_eq!(
        h.value(k(9, 16, 9, 0)),
        Some(Value::Str("Factory Default".into()))
    );
    h.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ddresetconnectio_closes() {
    let (h, mut s) = sim(SimConfig::local()).await;
    s.write_all(b"DDRESETCONNECTIO").await.unwrap();
    let mut b = [0u8; 1];
    let n = timeout(T, s.read(&mut b)).await.unwrap().unwrap();
    assert_eq!(n, 0);
    assert!(h.violations().is_empty());
    h.shutdown().await;
}

#[tokio::test]
async fn replies_fit_the_vendor_receive_buffer() {
    use dspctl_proto::frame::{Item, RequestBuilder};
    use dspctl_proto::key::{Key, MemberId, StructId};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let sim = dspctl_sim::spawn(dspctl_sim::SimConfig::local())
        .await
        .unwrap();
    let mut s = tokio::net::TcpStream::connect(sim.local_addr())
        .await
        .unwrap();
    // 100 GETs of 16-byte names: far more than 1280 bytes of answers.
    let mut b = RequestBuilder::new();
    for n in 1..=100u8 {
        b.push(Item::Get(Key::new(
            StructId::PRESET_GLOBAL,
            MemberId::SHORT_NAME,
            n,
            0,
        )));
    }
    s.write_all(&b.build(0, 1)).await.unwrap();
    let mut hdr = [0u8; 10];
    s.read_exact(&mut hdr).await.unwrap();
    let len = dspctl_proto::Reply::frame_len(&hdr).unwrap();
    assert!(len <= 1280, "reply of {len} bytes");
    let mut rest = vec![0u8; len - 10];
    s.read_exact(&mut rest).await.unwrap();
    let mut frame = hdr.to_vec();
    frame.extend(rest);
    let r = dspctl_proto::Reply::decode(&frame).unwrap();
    assert!(r.fragments.len() > 30);
}
