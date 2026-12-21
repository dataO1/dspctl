//! Session tests against the in-test fake unit (no hardware).

mod fake_unit;

use std::time::Duration;

use dspctl_client::proto::Item;
use dspctl_client::proto::key::command;
use dspctl_client::proto::value::Value;
use dspctl_client::session::{PRESET_NUMBER, command_key};
use dspctl_client::{ConnectOptions, ConnectionState, Error, Event, UnitHandle};
use fake_unit::{Fake, HW_PACKET_ID, MAC, announcement, k};
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout};

const GAIN_IN1: (u8, u8, u8, u8) = (0, 0, 0, 0);

fn opts() -> ConnectOptions {
    ConnectOptions {
        meter_interval: Duration::from_millis(20),
        idle_interval: Duration::from_millis(40),
        resend_after: Duration::from_millis(60),
        max_resends: 3,
        read_only: false,
    }
}

async fn start() -> (Fake, UnitHandle) {
    start_with(opts()).await
}

async fn start_with(o: ConnectOptions) -> (Fake, UnitHandle) {
    let fake = Fake::start().await;
    let h = dspctl_client::connect(fake.addr, Some(announcement()), o)
        .await
        .expect("connect");
    (fake, h)
}

fn gain_in1() -> dspctl_client::proto::Key {
    k(GAIN_IN1.0, GAIN_IN1.1, GAIN_IN1.2, GAIN_IN1.3)
}

async fn wait_for(
    rx: &mut broadcast::Receiver<Event>,
    ms: u64,
    mut f: impl FnMut(&Event) -> bool,
) -> Event {
    timeout(Duration::from_millis(ms), async {
        loop {
            match rx.recv().await {
                Ok(e) if f(&e) => return e,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(e) => panic!("event channel: {e}"),
            }
        }
    })
    .await
    .expect("event not seen in time")
}

#[tokio::test]
async fn probe_sends_only_the_probe() {
    let fake = Fake::start().await;
    let a = dspctl_client::probe(fake.addr, Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(a.mac, MAC);
    assert_eq!(a.skin_id(), "1_10_51");
    sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.with(|s| (s.probes, s.received.len())), (1, 0));
    fake.assert_clean();
}

#[tokio::test]
async fn probe_failure_is_an_error() {
    // Port with nothing listening: error, nothing else happens.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    assert!(
        dspctl_client::probe(addr, Duration::from_millis(300))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn connect_and_bootstrap() {
    let (fake, h) = start().await;
    assert_eq!(h.connection_state(), ConnectionState::Connected);
    let st = h.state();
    assert_eq!(st.int(&k(13, 33, 0, 0)), Some(0x0003_0817));
    assert_eq!(st.int(&k(13, 49, 0, 0)), Some(0));
    assert_eq!(st.int(&k(13, 53, 0, 0)), Some(45000));
    assert_eq!(st.text(&k(13, 16, 0, 0)), Some("D4-3500"));
    assert_eq!(st.text(&k(9, 16, 0, 0)), Some("Factory Default"));
    let first = &fake.received()[0];
    assert_eq!((first.req.pc_id, first.req.hw_id), (1, HW_PACKET_ID));
    // MODEL_FIRMWARE travels as GET ACCESS_RIGHTS, BUILD_NUMBER as SW_VERSION (3.3).
    assert!(!first.req.items.contains(&Item::Get(k(13, 49, 0, 0))));
    assert!(first.req.items.contains(&Item::Get(k(13, 30, 0, 0))));
    assert!(!h.is_read_only());
    fake.assert_clean();
}

#[tokio::test]
async fn unsupported_model_firmware_is_refused() {
    let fake = Fake::start().await;
    fake.with(|s| {
        s.values
            .insert(k(13, 49, 0, 0), 7u32.to_be_bytes().to_vec())
    });
    let r = dspctl_client::connect(fake.addr, Some(announcement()), opts()).await;
    assert!(matches!(r, Err(Error::Unsupported(_))), "{r:?}");
    fake.assert_clean();
}

#[tokio::test]
async fn set_is_confirmed_by_echo() {
    let (fake, h) = start().await;
    let mut rx = h.subscribe();
    let v = h
        .set_confirmed(gain_in1(), Value::Int(-1100))
        .await
        .unwrap();
    assert_eq!(v, Value::Int(-1100));
    assert_eq!(h.state().int(&gain_in1()), Some(-1100));
    wait_for(&mut rx, 500, |e| {
        *e == Event::Value(gain_in1(), Value::Int(-1100))
    })
    .await;
    let sets = fake.sets();
    assert_eq!(sets.len(), 1);
    assert_eq!(sets[0].3, (-1100i16).to_be_bytes().to_vec());
    fake.assert_clean();
}

#[tokio::test]
async fn clamped_echo_is_a_mismatch() {
    let (fake, h) = start().await;
    fake.with(|s| s.clamp.insert(gain_in1(), 0i16.to_be_bytes().to_vec()));
    let mut rx = h.subscribe();
    let v = h
        .set_confirmed(gain_in1(), Value::Int(-1100))
        .await
        .unwrap();
    assert_eq!(v, Value::Int(0));
    let e = wait_for(&mut rx, 500, |e| matches!(e, Event::WriteMismatch { .. })).await;
    assert_eq!(
        e,
        Event::WriteMismatch {
            key: gain_in1(),
            sent: Value::Int(-1100),
            echoed: Value::Int(0)
        }
    );
    assert_eq!(h.state().int(&gain_in1()), Some(0));
    fake.assert_clean();
}

#[tokio::test]
async fn model_range_is_clamped_before_sending() {
    let (fake, h) = start().await;
    // Input gain max is +12 dB.
    let v = h.set_confirmed(gain_in1(), Value::Int(5000)).await.unwrap();
    assert_eq!(v, Value::Int(1200));
    assert_eq!(fake.sets()[0].3, 1200i16.to_be_bytes().to_vec());
    fake.assert_clean();
}

#[tokio::test]
async fn missing_echo_is_verified_by_read_back() {
    // The unit applies the write but never echoes it: a read-back confirms
    // it, nothing is reported.
    let (fake, h) = start().await;
    fake.with(|s| s.no_echo.insert(gain_in1()));
    let mut rx = h.subscribe();
    assert!(matches!(
        h.set_confirmed(gain_in1(), Value::Int(-100)).await,
        Err(Error::Timeout)
    ));
    assert_eq!(
        fake.sets().len(),
        dspctl_client::session::WRITE_RETRIES as usize
    );
    wait_for(&mut rx, 1000, |e| {
        *e == Event::Value(gain_in1(), Value::Int(-100))
    })
    .await;
    sleep(Duration::from_millis(300)).await;
    while let Ok(e) = rx.try_recv() {
        assert_ne!(e, Event::WriteFailed(gain_in1()));
    }
    fake.assert_clean();
}

#[tokio::test]
async fn missing_echo_with_other_value_fails() {
    // No echo, and the unit holds another value: reported as failed.
    let (fake, h) = start().await;
    fake.with(|s| {
        s.no_echo.insert(gain_in1());
        s.clamp.insert(gain_in1(), 0i16.to_be_bytes().to_vec());
    });
    let mut rx = h.subscribe();
    let _ = h.set_confirmed(gain_in1(), Value::Int(-100)).await;
    wait_for(&mut rx, 1000, |e| *e == Event::WriteFailed(gain_in1())).await;
    fake.assert_clean();
}

#[tokio::test]
async fn resend_after_dropped_reply_is_identical() {
    let (fake, h) = start().await;
    fake.with(|s| s.drop_if_set = Some((gain_in1(), 1)));
    h.set_confirmed(gain_in1(), Value::Int(-300)).await.unwrap();
    let rec = fake.received();
    let i = rec
        .iter()
        .position(|r| r.req.items.iter().any(|it| matches!(it, Item::Set(..))))
        .unwrap();
    assert_eq!(
        rec[i].raw,
        rec[i + 1].raw,
        "resend must reuse my_id and bytes"
    );
    assert_eq!(rec[i].conn, rec[i + 1].conn);
    fake.assert_clean();
}

#[tokio::test]
async fn reconnect_after_repeated_drops_restarts_ids() {
    let (fake, h) = start().await;
    let mut rx = h.subscribe();
    sleep(Duration::from_millis(100)).await; // a few polls, so my_id > 1
    fake.with(|s| s.drop_replies = 4); // 1 send + 3 resends
    wait_for(&mut rx, 2000, |e| {
        *e == Event::Connection(ConnectionState::Reconnecting)
    })
    .await;
    wait_for(&mut rx, 3000, |e| {
        *e == Event::Connection(ConnectionState::Connected)
    })
    .await;
    let rec = fake.received();
    let first2 = rec.iter().find(|r| r.conn > 1).unwrap(); // conn 2 was the identity probe
    assert_eq!((first2.req.pc_id, first2.req.hw_id), (1, HW_PACKET_ID));
    let last1 = rec.iter().rfind(|r| r.conn == 1).unwrap();
    assert!(last1.req.pc_id > 1);
    // Reconnect probes identity first.
    assert_eq!(fake.with(|s| s.probes), 1);
    fake.assert_clean();
}

#[tokio::test]
async fn split_replies_are_reassembled() {
    let (fake, h) = start().await;
    fake.with(|s| s.chunk = Some(3));
    assert_eq!(
        h.set_confirmed(gain_in1(), Value::Int(-200)).await.unwrap(),
        Value::Int(-200)
    );
    h.read_wait(&[k(13, 16, 0, 0)]).await.unwrap();
    // No reconnect happened.
    assert!(fake.received().iter().all(|r| r.conn == 1));
    fake.assert_clean();
}

#[tokio::test]
async fn stale_reply_is_ignored() {
    let (fake, h) = start().await;
    fake.with(|s| s.stale_next = 1);
    h.set_confirmed(gain_in1(), Value::Int(-500)).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    // The stale reply claimed gain(in2) = 777.
    assert_ne!(h.state().int(&k(0, 0, 1, 0)), Some(777));
    assert!(fake.received().iter().all(|r| r.conn == 1));
    fake.assert_clean();
}

#[tokio::test]
async fn forbidden_command_refused_locally() {
    let (fake, h) = start().await;
    for c in [
        command::STORE_FACTORY_DEFAULTS,
        command::PREPARE_FOR_FIRMWARE_UPDATE,
        command::CHANGE_UNIT_TYPE,
        27,
        31,
        99,
    ] {
        assert!(
            matches!(h.command(c).await, Err(Error::Refused(_))),
            "command {c}"
        );
        assert!(h.set(command_key(c), Value::Int(1)).is_err());
    }
    assert!(
        h.set(k(13, 48, 0, 0), Value::Int(1)).is_err(),
        "MODEL_NUMBER"
    );
    assert!(h.set_status_bits(0x800, 0).await.is_err());
    assert!(
        h.set(k(13, 35, 0, 0), Value::Int(0)).is_err(),
        "raw status write"
    );
    sleep(Duration::from_millis(100)).await;
    assert!(fake.sets().is_empty());
    fake.assert_clean();
}

#[tokio::test]
async fn output_limiter_is_capped() {
    let out_limiter = k(6, 4, 128, 0);
    let (fake, h) = start().await;
    // Output processing is writable, but the limiter never exceeds +12.6 dB.
    assert_eq!(
        h.set_confirmed(out_limiter, Value::Int(2400))
            .await
            .unwrap(),
        Value::Int(1260)
    );
    fake.assert_clean();
}

#[tokio::test]
async fn read_only_refuses_writes() {
    let (fake, h) = start_with(ConnectOptions {
        read_only: true,
        ..opts()
    })
    .await;
    assert!(h.set(gain_in1(), Value::Int(0)).is_err());
    assert!(h.command(command::LOCATE).await.is_err());
    assert!(h.login("Admin").await.is_err());
    assert!(h.recall_preset(2).await.is_err());
    sleep(Duration::from_millis(80)).await;
    assert!(fake.sets().is_empty());
    fake.assert_clean();
}

#[tokio::test]
async fn recall_preset_sequence() {
    let (fake, h) = start().await;
    let mut rx = h.subscribe();
    assert!(h.recall_preset(0).await.is_err());
    assert!(h.recall_preset(101).await.is_err());
    h.recall_preset(2).await.unwrap();
    let sets: Vec<_> = fake.sets().into_iter().map(|s| (s.2, s.3)).collect();
    assert_eq!(
        sets,
        vec![
            (PRESET_NUMBER, 2u32.to_be_bytes().to_vec()),
            (command_key(command::LOAD_PRESET), vec![1])
        ]
    );
    // Separate frames, command after the preset number's echo.
    let pcs: Vec<_> = fake.sets().into_iter().map(|s| s.1).collect();
    assert_ne!(pcs[0], pcs[1]);
    wait_for(&mut rx, 5000, |e| *e == Event::SyncComplete).await;
    fake.assert_clean();
}

#[tokio::test]
async fn store_preset_sends_command_once_even_if_reply_dropped() {
    let (fake, h) = start().await;
    let mut rx = h.subscribe();
    let save = command_key(command::SAVE_PRESET);
    fake.with(|s| s.drop_if_set = Some((save, 1)));
    let r = h.store_preset(5, Some("Show")).await;
    assert!(r.is_err(), "unconfirmed store must report an error");
    wait_for(&mut rx, 3000, |e| {
        *e == Event::Connection(ConnectionState::Connected)
    })
    .await;
    sleep(Duration::from_millis(200)).await;
    let sets = fake.sets();
    assert_eq!(sets.iter().filter(|s| s.2 == save).count(), 1, "{sets:?}");
    let name: Vec<_> = sets.iter().filter(|s| s.2 == k(9, 16, 0, 0)).collect();
    assert_eq!(name.len(), 1);
    assert_eq!(name[0].3, b"Show            ".to_vec());
    // Order: name, preset number, command.
    let keys: Vec<_> = sets.iter().map(|s| s.2).collect();
    assert_eq!(keys, vec![k(9, 16, 0, 0), PRESET_NUMBER, save]);
    fake.assert_clean();
}

#[tokio::test]
async fn store_preset_happy_path_rereads_name() {
    let (fake, h) = start().await;
    h.store_preset(3, None).await.unwrap();
    sleep(Duration::from_millis(150)).await;
    assert!(
        fake.received()
            .iter()
            .any(|r| r.req.items.contains(&Item::Get(k(9, 16, 3, 0))))
    );
    let save = command_key(command::SAVE_PRESET);
    assert_eq!(fake.sets().iter().filter(|s| s.2 == save).count(), 1);
    fake.assert_clean();
}

#[tokio::test]
async fn rapid_writes_coalesce() {
    let (fake, h) = start().await;
    fake.with(|s| s.delay = Some(Duration::from_millis(40)));
    sleep(Duration::from_millis(50)).await;
    for i in 1..=20 {
        h.set(gain_in1(), Value::Int(-100 * i)).unwrap();
    }
    let mut rx = h.subscribe();
    wait_for(&mut rx, 2000, |e| {
        *e == Event::Value(gain_in1(), Value::Int(-2000))
    })
    .await;
    let sets: Vec<_> = fake
        .sets()
        .into_iter()
        .filter(|s| s.2 == gain_in1())
        .collect();
    assert!(sets.len() <= 2, "{} SETs", sets.len());
    assert_eq!(sets.last().unwrap().3, (-2000i16).to_be_bytes().to_vec());
    fake.assert_clean();
}

#[tokio::test]
async fn meters_events() {
    let (fake, h) = start().await;
    fake.with(|s| s.meters = true);
    let mut rx = h.subscribe();
    h.want_meters(true);
    let Event::Meters(m) = wait_for(&mut rx, 1000, |e| matches!(e, Event::Meters(_))).await else {
        unreachable!()
    };
    assert_eq!(m.vu_in, vec![-90, -91, -81, -82]);
    assert_eq!(m.gr_out, vec![0, 3, 0, 0]);
    assert_eq!(m.temperature, Some(30));
    // Throttled to <= 20 Hz.
    let mut n = 0;
    let _ = timeout(Duration::from_millis(500), async {
        loop {
            if let Ok(Event::Meters(_)) = rx.recv().await {
                n += 1;
            }
        }
    })
    .await;
    assert!(n <= 11, "{n} meter events in 500 ms");
    assert!(n >= 3);
    fake.assert_clean();
}

#[tokio::test]
async fn linked_pair_mirrors_writes() {
    let (fake, h) = start().await;
    // Link outputs 1/2.
    fake.with(|s| s.values.insert(k(10, 25, 128, 2), vec![1]));
    h.read_wait(&[k(10, 25, 128, 2)]).await.unwrap();
    h.set_linked(k(0, 0, 128, 0), Value::Int(-600)).unwrap();
    h.set_linked(k(7, 14, 128, 0), Value::Int(1)).unwrap(); // mute is not mirrored
    sleep(Duration::from_millis(200)).await;
    let keys: Vec<_> = fake.sets().into_iter().map(|s| s.2).collect();
    assert!(keys.contains(&k(0, 0, 129, 0)));
    assert!(!keys.contains(&k(7, 14, 129, 0)));
    fake.assert_clean();
}

#[tokio::test]
async fn login_rereads_user() {
    let (fake, h) = start().await;
    fake.with(|s| {
        s.values
            .insert(k(13, 38, 0, 0), 2u32.to_be_bytes().to_vec())
    });
    h.login("Develope").await.unwrap();
    assert_eq!(h.state().int(&k(13, 38, 0, 0)), Some(2));
    let pw: Vec<_> = fake
        .sets()
        .into_iter()
        .filter(|s| s.2 == k(13, 29, 0, 0))
        .collect();
    assert_eq!(pw.len(), 1);
    assert_eq!(pw[0].3, b"Develope".to_vec());
    // The password is not cached.
    assert!(h.state().get(&k(13, 29, 0, 0)).is_none());
    fake.assert_clean();
}

#[tokio::test]
async fn network_and_status_flows() {
    let (fake, h) = start().await;
    use std::net::Ipv4Addr;
    assert!(
        h.set_network(
            Ipv4Addr::new(192, 168, 1, 250),
            Ipv4Addr::new(255, 255, 255, 0)
        )
        .await
        .is_err()
    );
    assert!(h.set(k(13, 87, 0, 0), Value::Int(1)).is_err());
    h.set_network(
        Ipv4Addr::new(192, 168, 1, 50),
        Ipv4Addr::new(255, 255, 255, 0),
    )
    .await
    .unwrap();
    // Status: set DimDisplay, keep read-only bits as read (0x7001 has InitRunning).
    h.set_status_bits(0x40, 0).await.unwrap();
    let st: Vec<_> = fake
        .sets()
        .into_iter()
        .filter(|s| s.2 == k(13, 35, 0, 0))
        .collect();
    assert_eq!(st[0].3, 0x7041u32.to_be_bytes().to_vec());
    let keys: Vec<_> = fake.sets().into_iter().map(|s| s.2).collect();
    assert_eq!(
        &keys[..3],
        &[k(13, 87, 0, 0), k(13, 40, 0, 0), command_key(14)]
    );
    fake.assert_clean();
}

#[tokio::test]
async fn dropping_handles_closes_session() {
    let (fake, h) = start().await;
    let h2 = h.clone();
    drop(h);
    sleep(Duration::from_millis(80)).await;
    assert_eq!(fake.with(|s| s.resets), 0);
    drop(h2);
    sleep(Duration::from_millis(200)).await;
    assert_eq!(fake.with(|s| s.resets), 1);
    fake.assert_clean();
}

#[tokio::test]
async fn read_all_completes() {
    let (fake, h) = start().await;
    let mut rx = h.subscribe();
    h.read_all(true);
    wait_for(&mut rx, 5000, |e| *e == Event::SyncComplete).await;
    let st = h.state();
    assert!(st.values.len() > 500, "{}", st.values.len());
    assert!(st.get(&k(9, 16, 100, 0)).is_some());
    // Every frame respects the MK2 length limit.
    assert!(fake.received().iter().all(|r| r.raw.len() <= 768 + 5));
    fake.assert_clean();
}

#[tokio::test]
async fn discover_probes_hosts_and_dedupes() {
    let fake = Fake::start().await;
    let found = dspctl_client::discover(&[fake.addr, fake.addr], Duration::from_millis(400))
        .await
        .unwrap();
    let ours: Vec<_> = found.iter().filter(|d| d.announcement.mac == MAC).collect();
    assert_eq!(ours.len(), 1);
    assert!(ours[0].model.is_some());
    assert_eq!(fake.with(|s| s.probes), 1);
    fake.assert_clean();
}
