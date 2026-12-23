//! Offline preset editing and safe sync, end to end against the simulator:
//! open a file without a unit, edit, connect, diff, Send (temporary), power
//! cycle, Save to slot, recall, verify. The same `dspctl_app::preset`
//! functions the GUI calls.

use std::path::{Path, PathBuf};
use std::time::Duration;

use dspctl_app::preset::{self, Draft};
use dspctl_client::proto::key::{MemberId, OUTPUT_BASE, StructId};
use dspctl_client::proto::setup::Setup;
use dspctl_client::proto::{Announcement, Key};
use dspctl_client::sync;
use dspctl_client::{ConnectOptions, UnitHandle, defaults};
use dspctl_sim::{SimConfig, SimHandle, Value};

fn k(s: u8, m: u8, c: u8, i: u8) -> Key {
    Key::new(StructId(s), MemberId(m), c, i)
}

fn gain(ch: u8) -> Key {
    Key::new(StructId::GAIN, MemberId::GAIN, ch, 0)
}

fn peq_gain(ch: u8, band: u8) -> Key {
    Key::new(StructId::PEQ, MemberId::GAIN, ch, band)
}

const STARTUP: Key = Key::new(StructId::GLOBAL, MemberId::STARTUP_PRESET, 0, 0);
const OUT1: u8 = OUTPUT_BASE;

struct Env {
    dir: PathBuf,
    defaults: PathBuf,
    backups: PathBuf,
    presets: PathBuf,
}

impl Env {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dspctl-sync-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Env {
            defaults: dir.join("defaults"),
            backups: dir.join("backups"),
            presets: dir.join("presets"),
            dir,
        }
    }

    fn write_preset(&self, name: &str, text: &str) -> PathBuf {
        std::fs::create_dir_all(&self.presets).unwrap();
        let p = self.presets.join(name);
        std::fs::write(&p, text).unwrap();
        p
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn connect(sim: &SimHandle) -> UnitHandle {
    let ann = Announcement::parse(&sim.announcement()).unwrap();
    // The simulator, like the unit, needs a moment between controllers.
    tokio::time::sleep(Duration::from_millis(100)).await;
    dspctl_client::connect(sim.local_addr(), Some(ann), ConnectOptions::default())
        .await
        .unwrap()
}

/// A previous contact with the unit learned its defaults; then the unit was
/// power cycled (it powers up with preset 1).
async fn sim_with_learned_defaults(env: &Env) -> SimHandle {
    let sim = dspctl_sim::spawn(SimConfig::local()).await.unwrap();
    let h = connect(&sim).await;
    defaults::learn(&h, &env.defaults).await.unwrap();
    h.close().await;
    sim.power_cycle();
    sim
}

const TILT_BODY: &str = r#"
[out1]
link = false
gain = -3.0

[out1.peq.1]
type = "Bell"
freq = 57
q = 4.2
gain = -2.0
on = true
"#;

/// The TiltTop preset for the simulated unit's model (resolved from its
/// announcement, not a constant).
fn tilt(sim: &SimHandle) -> String {
    let ann = Announcement::parse(&sim.announcement()).unwrap();
    let m = dspctl_client::model_for(&ann).unwrap();
    format!(
        "[meta]\nname = \"TiltTop\"\nmodel = {:?}\n{TILT_BODY}",
        dspctl_client::proto::setup::skin_id(m)
    )
}

async fn reopen(path: &Path, env: &Env) -> Draft {
    Draft::open(path, &env.defaults).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_edit_send_power_cycle_store_recall() {
    let env = Env::new("main");
    let sim = sim_with_learned_defaults(&env).await;

    // Offline: open the file, edit, save. No unit involved.
    let file = env.write_preset("test-tilttop.toml", &tilt(&sim));
    let mut d = Draft::open(&file, &env.defaults).unwrap();
    assert_eq!(d.title(), "Preset: test-tilttop.toml");
    d.edit(gain(OUT1 + 1), Value::Int(-600)).unwrap();
    d.edit(peq_gain(OUT1, 0), Value::Int(-250)).unwrap();
    assert_eq!(d.title(), "Preset: test-tilttop.toml (unsaved)");
    d.save_to(&file).unwrap();
    let d = reopen(&file, &env).await;
    assert_eq!(d.values().get(&peq_gain(OUT1, 0)), Some(&Value::Int(-250)));
    assert_eq!(d.values().get(&gain(OUT1 + 1)), Some(&Value::Int(-600)));

    // Connect: read, back up, diff. Nothing is written.
    let slot1 = sim.preset_value(1, gain(OUT1)).unwrap();
    assert_eq!(sim.value(gain(OUT1)), Some(slot1.clone()));
    let h = connect(&sim).await;
    let prep = preset::prepare(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        env.backups.clone(),
        false,
    )
    .await
    .unwrap();
    assert!(prep.backup.exists(), "automatic backup written");
    let backup = Setup::from_toml(&std::fs::read_to_string(&prep.backup).unwrap()).unwrap();
    assert!(backup.values.len() > 800);
    assert_eq!(
        sim.value(gain(OUT1)),
        Some(slot1.clone()),
        "connect wrote nothing"
    );
    let c = &prep.check;
    assert!(c.can_send(), "{:?}", c.refusal);
    assert!(!c.startup_last());
    assert!(c.changes.iter().any(|x| x.path == "out1.gain"));
    assert!(c.changes.iter().any(|x| x.path == "out1.link"));
    assert_eq!(c.changes[0].path, "out1.link", "links first");

    // Send (temporary): live state only, verified.
    let (applied, verify) = preset::send(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        false,
    )
    .await
    .unwrap();
    assert!(verify.ok(), "{}: {:?}", verify.summary(), verify.differ);
    assert!(
        applied.changed > 0 && applied.problems.is_empty(),
        "{applied:?}"
    );
    assert_eq!(sim.value(gain(OUT1)), Some(Value::Int(-300)));
    assert_eq!(sim.value(gain(OUT1 + 1)), Some(Value::Int(-600)));
    assert_eq!(sim.value(peq_gain(OUT1, 0)), Some(Value::Int(-250)));
    assert_eq!(
        sim.preset_value(1, gain(OUT1)),
        Some(slot1.clone()),
        "slot unchanged"
    );
    h.close().await;

    // Power cycle with startup = preset 1: the temporary change is gone.
    sim.power_cycle();
    assert_eq!(sim.value(gain(OUT1)), Some(slot1.clone()));

    // Save to slot 7: apply, store, recall, verify.
    let h = connect(&sim).await;
    let r = preset::save_to_slot(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        false,
        7,
        d.preset_name(),
    )
    .await
    .unwrap();
    assert!(r.ok(), "{}: {:?}", r.verify.summary(), r.verify.differ);
    assert_eq!(r.slot, 7);
    assert_eq!(
        sim.value(sync::slot_name_key(7)),
        Some(Value::Str("TiltTop".into()))
    );
    assert_eq!(sim.preset_value(7, gain(OUT1)), Some(Value::Int(-300)));
    assert_eq!(
        sim.preset_value(7, peq_gain(OUT1, 0)),
        Some(Value::Int(-250))
    );
    h.close().await;

    // Persistence: a power cycle (startup 1) loads slot 1; recalling 7
    // brings the file back with 0 differences.
    sim.power_cycle();
    assert_eq!(sim.value(gain(OUT1)), Some(slot1));
    let h = connect(&sim).await;
    h.recall_preset(7).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let unit_defaults = defaults::cached(&h, &env.defaults).await.unwrap().unwrap();
    let plan = sync::plan(&d.setup, d.model, Some(&unit_defaults));
    let v = sync::verify(&h, &plan.writes, true).await.unwrap();
    assert!(v.ok(), "{}: {:?}", v.summary(), v.differ);
    assert!(v.total > 800);
    h.close().await;
    assert!(sim.violations().is_empty(), "{:?}", sim.violations());
    sim.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn linked_pairs() {
    let env = Env::new("linked");
    let sim = sim_with_learned_defaults(&env).await;
    // The unit powers up with Out 1+2 linked.
    assert_eq!(sim.value(k(10, 25, OUT1, 2)), Some(Value::Int(1)));

    // A file that unlinks Out 1+2 and gives them different gains: the link
    // must go first, or the unit copies Out 2's gain onto Out 1.
    let file = env.write_preset(
        "split.toml",
        &tilt(&sim).replace("TiltTop", "Split").replace(
            TILT_BODY,
            "\n[out1]\nlink = false\ngain = -3.0\n[out2]\ngain = -9.0\n",
        ),
    );
    let d = Draft::open(&file, &env.defaults).unwrap();
    let h = connect(&sim).await;
    let (_, v) = preset::send(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        false,
    )
    .await
    .unwrap();
    assert!(v.ok(), "{}: {:?}", v.summary(), v.differ);
    assert_eq!(sim.value(k(10, 25, OUT1, 2)), Some(Value::Int(0)));
    assert_eq!(sim.value(gain(OUT1)), Some(Value::Int(-300)));
    assert_eq!(sim.value(gain(OUT1 + 1)), Some(Value::Int(-900)));

    // Offline edit on a linked pair (Out 3+4 stay linked): the draft copies
    // it onto the partner like the unit does, and the send verifies clean.
    let mut d = Draft::open(&file, &env.defaults).unwrap();
    let changed = d.edit(peq_gain(OUT1 + 2, 1), Value::Int(-400)).unwrap();
    assert_eq!(changed.len(), 2, "{changed:?}");
    let (_, v) = preset::send(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        false,
    )
    .await
    .unwrap();
    assert!(v.ok(), "{}: {:?}", v.summary(), v.differ);
    assert_eq!(sim.value(peq_gain(OUT1 + 3, 1)), Some(Value::Int(-400)));
    h.close().await;
    sim.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_last_setting_survives_power_cycle_and_is_warned() {
    let env = Env::new("startup");
    let sim = sim_with_learned_defaults(&env).await;
    sim.set_value(STARTUP, Value::Int(252));
    let file = env.write_preset("tilt.toml", &tilt(&sim));
    let d = Draft::open(&file, &env.defaults).unwrap();
    let h = connect(&sim).await;
    let prep = preset::prepare(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        env.backups.clone(),
        false,
    )
    .await
    .unwrap();
    assert!(
        prep.check.startup_last(),
        "warn: a temporary send survives a reboot"
    );
    preset::send(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        false,
    )
    .await
    .unwrap();
    h.close().await;
    sim.power_cycle();
    assert_eq!(
        sim.value(gain(OUT1)),
        Some(Value::Int(-300)),
        "last setting kept"
    );

    // Offered fix: set the startup preset to a slot; then a power cycle
    // resets the temporary change.
    let h = connect(&sim).await;
    let raw = preset::set_startup(h.clone(), 1, false).await.unwrap();
    assert_eq!(sync::startup_slot(raw), Some(1));
    h.close().await;
    sim.power_cycle();
    assert_eq!(sim.value(gain(OUT1)), sim.preset_value(1, gain(OUT1)));
    sim.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn refusals_write_nothing() {
    let env = Env::new("refuse");
    let sim = sim_with_learned_defaults(&env).await;
    let file = env.write_preset("tilt.toml", &tilt(&sim));
    let d = Draft::open(&file, &env.defaults).unwrap();
    let before = sim.value(gain(OUT1));

    // Read-only factory slots (slots 1-5 at Admin level).
    sim.set_value(STARTUP, Value::Int((5 << 8) | 1));
    let h = connect(&sim).await;
    let e = preset::save_to_slot(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        false,
        3,
        "X".into(),
    )
    .await
    .unwrap_err();
    assert!(e.contains("read-only factory"), "{e}");
    assert_eq!(sim.value(gain(OUT1)), before, "nothing applied");

    // A blocking issue in the file.
    let mut bad = d.setup.clone();
    bad.values.insert(
        "out9.gain".into(),
        dspctl_client::proto::setup::EngValue::Number(0.0),
    );
    let e = preset::send(h.clone(), bad, d.model, env.defaults.clone(), false)
        .await
        .unwrap_err();
    assert!(e.contains("out9.gain"), "{e}");
    assert_eq!(sim.value(gain(OUT1)), before);

    // Model mismatch.
    let mut other = d.setup.clone();
    other.model = Some("9_9_9".into());
    let e = preset::send(h.clone(), other, d.model, env.defaults.clone(), false)
        .await
        .unwrap_err();
    assert!(e.contains("9_9_9"), "{e}");
    h.close().await;

    // A unit that does not report its model firmware is read-only.
    sim.remove_value(k(13, 49, 0, 0));
    let h = connect(&sim).await;
    assert!(h.is_read_only());
    let prep = preset::prepare(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        env.backups.clone(),
        false,
    )
    .await
    .unwrap();
    assert!(prep.check.refusal.as_deref().unwrap().contains("read-only"));
    let e = preset::send(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        false,
    )
    .await
    .unwrap_err();
    assert!(e.contains("read-only"), "{e}");
    let e = preset::save_to_slot(
        h.clone(),
        d.setup.clone(),
        d.model,
        env.defaults.clone(),
        false,
        9,
        "X".into(),
    )
    .await
    .unwrap_err();
    assert!(e.contains("read-only"), "{e}");
    assert_eq!(sim.value(gain(OUT1)), before);
    h.close().await;
    assert!(sim.violations().is_empty());
    sim.shutdown().await;
}

/// The folder and the unit's slots as one library: offline saves are
/// pending, "Sync all" stores them verified, a power cycle and recall give
/// 0 differences, a unit-only slot pulls into a new file.
#[tokio::test(flavor = "multi_thread")]
async fn library_offline_save_sync_all_power_cycle_and_pull() {
    use dspctl_app::library::{self, Ledger, SlotStatus, UnitView};
    let env = Env::new("library");
    let sim = sim_with_learned_defaults(&env).await;
    let ledger = env.dir.join("ledger.json");
    let skin = {
        let ann = Announcement::parse(&sim.announcement()).unwrap();
        dspctl_client::proto::setup::skin_id(dspctl_client::model_for(&ann).unwrap())
    };

    // Offline: two files bound to slots 7 and 8; the second saved from an
    // edited draft.
    env.write_preset(
        "tilt.toml",
        &tilt(&sim).replace("name = \"TiltTop\"", "name = \"TiltTop\"\nslot = 7"),
    );
    let b = env.write_preset(
        "bass.toml",
        &format!("[meta]\nname = \"Bass\"\nmodel = {skin:?}\nslot = 8\n[in1]\ngain = -4.0\n"),
    );
    let mut d = Draft::open(&b, &env.defaults).unwrap();
    d.edit(gain(OUT1), Value::Int(-200)).unwrap();
    d.save_to(&b).unwrap();
    let files = library::scan(&env.presets);
    let model = files[0].model.unwrap();
    let rows = library::status(&files, model, None, Ledger::load(&ledger).last());
    assert!(
        rows.iter().all(|r| r.status == SlotStatus::Pending),
        "{rows:?}"
    );

    // Connect. A named user slot exists only on the unit.
    let h = connect(&sim).await;
    h.store_preset(20, Some("Live set")).await.unwrap();
    sync::full_read(&h, true).await.unwrap();
    let mac = h.announcement().mac.clone();
    let view = |h: &UnitHandle| UnitView::from_values(h.model(), |k| h.state().get(k).cloned());
    let rows = library::status(
        &files,
        model,
        Some(&view(&h)),
        Ledger::load(&ledger).unit(&mac),
    );
    let st = |rows: &[library::SlotRow], n: u8| rows.iter().find(|r| r.slot == n).unwrap().status;
    assert_eq!(st(&rows, 7), SlotStatus::FileOnly);
    assert_eq!(st(&rows, 8), SlotStatus::FileOnly);
    assert_eq!(st(&rows, 20), SlotStatus::UnitOnly);
    let plan = library::sync_all_plan(&rows);
    assert_eq!(
        plan.push.iter().map(|p| p.0).collect::<Vec<_>>(),
        vec![7, 8]
    );
    assert!(plan.overwrite.is_empty());

    // Sync all: backup first, every slot verified.
    let items: Vec<_> = plan
        .push
        .iter()
        .map(|(n, i)| (*n, files[*i].setup.clone().unwrap(), files[*i].name.clone()))
        .collect();
    let (backup, results) = library::sync_all(
        h.clone(),
        items,
        model,
        env.defaults.clone(),
        env.backups.clone(),
        ledger.clone(),
        false,
    )
    .await
    .unwrap();
    assert!(backup.exists());
    for (n, r) in &results {
        let r = r.as_ref().unwrap();
        assert!(
            r.ok(),
            "slot {n}: {}: {:?}",
            r.verify.summary(),
            r.verify.differ
        );
    }
    sync::full_read(&h, true).await.unwrap();
    let rows = library::status(
        &files,
        model,
        Some(&view(&h)),
        Ledger::load(&ledger).unit(&mac),
    );
    assert_eq!(st(&rows, 7), SlotStatus::InSync);
    assert_eq!(st(&rows, 8), SlotStatus::InSync);
    assert_eq!(sim.preset_value(8, gain(OUT1)), Some(Value::Int(-200)));

    // A later offline edit makes the slot pending; Sync all would overwrite it.
    let mut d = Draft::open(&b, &env.defaults).unwrap();
    d.edit(gain(OUT1), Value::Int(-500)).unwrap();
    d.save_to(&b).unwrap();
    let files2 = library::scan(&env.presets);
    let rows = library::status(
        &files2,
        model,
        Some(&view(&h)),
        Ledger::load(&ledger).unit(&mac),
    );
    assert_eq!(st(&rows, 8), SlotStatus::Pending);
    assert_eq!(
        library::sync_all_plan(&rows).overwrite,
        vec![(8, "Bass".to_string())]
    );
    h.close().await;

    // Power cycle, recall 7: the stored preset matches its file.
    sim.power_cycle();
    let h = connect(&sim).await;
    h.recall_preset(7).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let unit_defaults = defaults::cached(&h, &env.defaults).await.unwrap().unwrap();
    let plan = sync::plan(
        files[1].setup.as_ref().unwrap(),
        model,
        Some(&unit_defaults),
    );
    assert_eq!(files[1].slot(), Some(7));
    let v = sync::verify(&h, &plan.writes, true).await.unwrap();
    assert!(v.ok(), "{}: {:?}", v.summary(), v.differ);

    // Pull the unit-only slot into a new file; the active slot comes back.
    sync::full_read(&h, true).await.unwrap();
    let pulled = library::pull_slot(h.clone(), 20, env.presets.clone(), None, ledger.clone())
        .await
        .unwrap();
    assert_eq!(pulled.file_name().unwrap(), "Live_set-slot20.toml");
    let s = Setup::from_toml(&std::fs::read_to_string(&pulled).unwrap()).unwrap();
    assert_eq!(s.slot, Some(20));
    assert_eq!(s.name.as_deref(), Some("Live set"));
    assert_eq!(
        sim.value(Key::new(
            StructId::PRESET_GLOBAL,
            MemberId::PRESET_NUMBER,
            0,
            0
        )),
        Some(Value::Int(7)),
        "back on the previously active slot"
    );
    let files3 = library::scan(&env.presets);
    sync::full_read(&h, true).await.unwrap();
    let rows = library::status(
        &files3,
        model,
        Some(&view(&h)),
        Ledger::load(&ledger).unit(&mac),
    );
    assert_eq!(st(&rows, 20), SlotStatus::InSync);

    // Factory slots are never written.
    sim.set_value(STARTUP, Value::Int((5 << 8) | 1));
    sync::full_read(&h, true).await.unwrap();
    let e = library::push(
        h.clone(),
        files[1].setup.clone().unwrap(),
        model,
        "tilt.toml".into(),
        3,
        env.defaults.clone(),
        ledger.clone(),
        false,
    )
    .await
    .unwrap_err();
    assert!(e.contains("read-only factory"), "{e}");
    h.close().await;
    assert!(sim.violations().is_empty(), "{:?}", sim.violations());
    sim.shutdown().await;
}
