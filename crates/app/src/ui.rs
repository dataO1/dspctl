//! UI controller: owns the session handle and a mirror of the unit's values,
//! builds the Slint models from the model catalog and handles callbacks.
//!
//! Everything here runs on the UI thread. Network work goes through
//! `backend::spawn`; client events arrive through the inbox drained by
//! [`App::tick`] (every 33 ms; meters at most at the chosen rate, <= 20 Hz).
//! Models are created once and updated row by row, so open dialogs and
//! drags survive refreshes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use dspctl_client::{ConnectOptions, ConnectionState, Discovered, Meters, UnitHandle};
use dspctl_proto::key::{Key, MemberId, OUTPUT_BASE, StructId, access, filter, user};
use dspctl_proto::model::{self, Kind, Model, ParamDef, SBD44_D4, Unit, status};
use dspctl_proto::value::Value;
use dspctl_proto::{Announcement, CONTROL_PORT};
use slint::{
    Color, ComponentHandle, Model as _, ModelRc, SharedString, Timer, TimerMode, VecModel,
};

use crate::CurveItem;
use crate::backend::{self, Inbox, SharedInbox, lock};
use crate::backup;
use crate::config::{self, AppConfig, UnitConfig};
use crate::curves::{self, Band, Xover};
use crate::library::{self, Ledger, SlotStatus};
use crate::params::{self, Registry};
use crate::preset::{self, Draft, SyncCheck};
use crate::{
    Api, AppWindow, BandRow, Flag, GridLine, KV, MeterV, MixRow, PV, PVGroup, PresetRow, SlotRowUi,
    Strip, Ui, UnitRow,
};
use dspctl_client::defaults;

// Pseudo ids for UI items that are not plain keys.
const ID_STARTUP: i32 = -10;
const ID_PANEL_BASE: i32 = -20;
const ID_STORE_BASE: i32 = -1000;
const ID_COPY: i32 = -30;
const ID_PRESET_SEL: i32 = -40;
const ID_STORE_SLOT: i32 = -41;
const ID_LOAD_FILE: i32 = -42;
const ID_SYNC_SLOT: i32 = -43;
const ID_OPEN_PRESET: i32 = -44;
const ID_SAVE_AS: i32 = -45;
const ID_NEW_MODEL: i32 = -46;
const ID_SLOT: i32 = -47;
const ID_NAME_NEW: i32 = -48;
const ID_COPY_SLOT: i32 = -49;
const ID_SOLO_BASE: i32 = -3000;
const ID_AMP_GAIN: i32 = -50;
const ID_LOAD_BASE: i32 = -60;
/// Range of the amplifier voltage gain setting (dB).
const AMP_GAIN_RANGE: (f64, f64) = (20.0, 50.0);
/// Ratio presets offered by the ratio picker (typed values also allowed).
const RATIOS: [f64; 11] = [1.2, 1.5, 2.0, 3.0, 4.0, 6.0, 8.0, 10.0, 15.0, 20.0, 25.0];
const PANEL_BITS: [(u32, &str); 3] = [
    (status::DIM_DISPLAY, "Dim display"),
    (status::DISABLE_DISPLAY, "Display off"),
    (status::LOCK_FRONT_PANEL_KEYS, "Lock front-panel keys"),
];
/// Deferred action run when a confirmation dialog is accepted.
type Action = Box<dyn FnOnce(&mut App)>;

const STARTUP_LAST: i64 = 252;
const HANDLE_RADIUS_PX: f64 = 26.0;

thread_local! {
    static APP: RefCell<Option<Rc<RefCell<App>>>> = const { RefCell::new(None) };
    static OPTIONS: RefCell<HashMap<usize, ModelRc<SharedString>>> = RefCell::new(HashMap::new());
}

/// Run `f` with the app, if it is not already borrowed (re-entrancy is
/// dropped instead of panicking).
pub fn with_app(f: impl FnOnce(&mut App)) {
    let app = APP.with(|a| a.borrow().clone());
    if let Some(app) = app {
        match app.try_borrow_mut() {
            Ok(mut a) => f(&mut a),
            Err(_) => tracing::warn!("ui callback dropped (re-entrant)"),
        }
    }
}

fn ss(s: impl AsRef<str>) -> SharedString {
    SharedString::from(s.as_ref())
}

fn vm<T: Clone + 'static>() -> Rc<VecModel<T>> {
    Rc::new(VecModel::default())
}

/// Update a model in place: only changed rows are touched.
fn sync<T: Clone + PartialEq + 'static>(m: &VecModel<T>, v: Vec<T>) {
    if m.row_count() != v.len() {
        m.set_vec(v);
        return;
    }
    for (i, item) in v.into_iter().enumerate() {
        if m.row_data(i).as_ref() != Some(&item) {
            m.set_row_data(i, item);
        }
    }
}

fn options_model(opts: &'static [(i64, &'static str)]) -> ModelRc<SharedString> {
    let ptr = opts.as_ptr() as usize;
    OPTIONS.with(|c| {
        c.borrow_mut()
            .entry(ptr)
            .or_insert_with(|| {
                ModelRc::new(VecModel::from(
                    opts.iter().map(|(_, n)| ss(n)).collect::<Vec<_>>(),
                ))
            })
            .clone()
    })
}

fn ratio_options() -> ModelRc<SharedString> {
    thread_local! {
        static R: ModelRc<SharedString> = ModelRc::new(VecModel::from(
            RATIOS.iter().map(|r| ss(format!("{r}:1"))).chain(std::iter::once(ss("Other value…"))).collect::<Vec<_>>(),
        ));
    }
    R.with(|r| r.clone())
}

fn empty_options() -> ModelRc<SharedString> {
    options_model(&[])
}

fn ch_label(ch: u8) -> String {
    if ch >= OUTPUT_BASE {
        format!("Out {}", ch - OUTPUT_BASE + 1)
    } else {
        format!("In {}", ch + 1)
    }
}

fn band_color(i: usize) -> Color {
    const P: [(u8, u8, u8); 8] = [
        (0x5d, 0xb8, 0xff),
        (0x6e, 0xe7, 0x8f),
        (0xff, 0xc8, 0x57),
        (0xff, 0x7a, 0x7a),
        (0xc3, 0x8b, 0xff),
        (0x4d, 0xe1, 0xd2),
        (0xff, 0x9f, 0x43),
        (0xf7, 0x8f, 0xd1),
    ];
    let (r, g, b) = P[i % P.len()];
    Color::from_rgb_u8(r, g, b)
}

struct Models {
    discovered: Rc<VecModel<UnitRow>>,
    inputs: Rc<VecModel<Strip>>,
    outputs: Rc<VecModel<Strip>>,
    meters_in: Rc<VecModel<MeterV>>,
    meters_out: Rc<VecModel<MeterV>>,
    mixer: Rc<VecModel<MixRow>>,
    mixer_rows: Vec<Rc<VecModel<PV>>>,
    mixer_cols: Rc<VecModel<SharedString>>,
    channel_tabs: Rc<VecModel<SharedString>>,
    copy_targets: Rc<VecModel<SharedString>>,
    ch_hpf: Rc<VecModel<PV>>,
    ch_lpf: Rc<VecModel<PV>>,
    ch_limiter: Rc<VecModel<PV>>,
    ch_blc: Rc<VecModel<PVGroup>>,
    blc_inner: Vec<Rc<VecModel<PV>>>,
    bands: Rc<VecModel<BandRow>>,
    curve_bands: Rc<VecModel<SharedString>>,
    grid_x: Rc<VecModel<GridLine>>,
    grid_y: Rc<VecModel<GridLine>>,
    presets: Rc<VecModel<PresetRow>>,
    backup_files: Rc<VecModel<SharedString>>,
    info: Rc<VecModel<KV>>,
    status_flags: Rc<VecModel<Flag>>,
    rights: Rc<VecModel<Flag>>,
    panel_toggles: Rc<VecModel<PV>>,
    load_pvs: Rc<VecModel<PV>>,
    library_rows: Rc<VecModel<SlotRowUi>>,
}

/// Minimum time between two writes of the same parameter (drags).
const WRITE_EVERY: Duration = Duration::from_millis(50);

pub struct App {
    w: slint::Weak<AppWindow>,
    m: Models,
    inbox: SharedInbox,
    sess: u64,
    handle: Option<UnitHandle>,
    reg: Registry,
    values: HashMap<Key, Value>,
    meters: Meters,
    meters_new: bool,
    last_meters: Instant,
    conn: ConnectionState,
    read_only: bool,
    meter_rate: i32,
    target: Option<(SocketAddr, Option<Announcement>)>,
    discovered: Vec<Discovered>,
    sel_ch: usize,
    sel_band: usize,
    drag: Option<(usize, f64, f64)>,
    copy_targets: Vec<u8>,
    pending: Option<Action>,
    toast_timer: Timer,
    dirty: bool,
    /// Per-key write throttle: when each key was last sent, and the newest
    /// value held back while a drag sends faster than [`WRITE_EVERY`].
    sent_at: HashMap<Key, Instant>,
    held: HashMap<Key, (Value, bool)>,
    backup_dir: PathBuf,
    backup_files: Vec<PathBuf>,
    view: curves::View,
    startup_names: Vec<String>,
    startup_opts: ModelRc<SharedString>,
    net_pushed: (i64, i64),
    syncing: bool,
    cfg: AppConfig,
    unit_cfg: UnitConfig,
    unit_key: String,
    preset_sel: u8,
    last_current: i64,
    store_slot: u8,
    slot_names: Vec<String>,
    slot_opts: ModelRc<SharedString>,
    /// Last non-off gain per mixer crosspoint, restored when switched on.
    last_mix: HashMap<Key, i64>,
    /// Open preset file (offline editing), if any.
    draft: Option<Draft>,
    /// Edits go to the draft (true) or to the live unit (false). While true,
    /// `values` mirrors the draft and the unit's values live in
    /// `unit_values`.
    edit_file: bool,
    unit_values: HashMap<Key, Value>,
    library_files: Vec<library::PresetFile>,
    /// Load picker entries (None: the file dialog).
    picker: Vec<Option<PathBuf>>,
    /// Show the library once the first full read of a connection is done.
    library_on_sync: bool,
    /// Result of comparing the draft with the connected unit.
    sync_check: Option<SyncCheck>,
    sync_slot: u8,
    new_models: Vec<&'static Model>,
    quit_ok: bool,
    /// Slot selector options (preset section).
    slot_sel_names: Vec<String>,
    slot_sel_opts: ModelRc<SharedString>,
    /// Runs once the current save (and its store) succeeded: what the
    /// unsaved-changes dialog was asked for.
    queued: Option<Action>,
    /// Slot to open once the read after its recall is complete.
    adopt_slot: Option<u8>,
    /// The open preset was copied from this unit slot (no file yet).
    pulled_slot: Option<u8>,
    /// The open preset is being written to the unit's live state (edits
    /// wait until it is there).
    going_live: bool,
    /// The unit's alignment may differ from the session's: re-apply it.
    align_due: bool,
    /// Once the open preset is live, store it silently into this slot (it
    /// has changes the unit's slot lacks).
    store_after_live: Option<u8>,
    /// The connect-time preset sync runs (its loads must not restart it).
    connect_syncing: bool,
    /// Target curves offered in the picker (named, then unnamed).
    curve_list: Vec<crate::targets::Curve>,
    /// The open preset as it was before the first curve pick: a picked
    /// curve is a preview until Save, and leaving the preset reverts it.
    curve_preview: Option<Draft>,
    /// Active solo: the channel and the mutes to restore.
    solo: Option<(u8, Vec<(Key, Value)>)>,
}

impl App {
    pub fn install(w: &AppWindow) -> Rc<RefCell<App>> {
        let m = Models {
            discovered: vm(),
            inputs: vm(),
            outputs: vm(),
            meters_in: vm(),
            meters_out: vm(),
            mixer: vm(),
            mixer_rows: (0..SBD44_D4.outputs).map(|_| vm()).collect(),
            mixer_cols: vm(),
            channel_tabs: vm(),
            copy_targets: vm(),
            ch_hpf: vm(),
            ch_lpf: vm(),
            ch_limiter: vm(),
            ch_blc: vm(),
            blc_inner: (0..SBD44_D4.blc_bands).map(|_| vm()).collect(),
            bands: vm(),
            curve_bands: vm(),
            grid_x: vm(),
            grid_y: vm(),
            presets: vm(),
            backup_files: vm(),
            info: vm(),
            status_flags: vm(),
            rights: vm(),
            panel_toggles: vm(),
            load_pvs: vm(),
            library_rows: vm(),
        };
        let ui = w.global::<Ui>();
        if let Some(a) = AppConfig::load().last_address {
            ui.set_last_address(ss(a.trim_end_matches(":50675")));
        }
        ui.set_discovered(m.discovered.clone().into());
        ui.set_inputs(m.inputs.clone().into());
        ui.set_outputs(m.outputs.clone().into());
        ui.set_meters_in(m.meters_in.clone().into());
        ui.set_meters_out(m.meters_out.clone().into());
        ui.set_mixer(m.mixer.clone().into());
        ui.set_mixer_cols(m.mixer_cols.clone().into());
        ui.set_channel_tabs(m.channel_tabs.clone().into());
        ui.set_copy_targets(m.copy_targets.clone().into());
        ui.set_ch_hpf(m.ch_hpf.clone().into());
        ui.set_ch_lpf(m.ch_lpf.clone().into());
        ui.set_ch_limiter(m.ch_limiter.clone().into());
        ui.set_ch_blc(m.ch_blc.clone().into());
        ui.set_bands(m.bands.clone().into());
        ui.set_curve_bands(m.curve_bands.clone().into());
        ui.set_grid_x(m.grid_x.clone().into());
        ui.set_grid_y(m.grid_y.clone().into());
        ui.set_presets(m.presets.clone().into());
        ui.set_backup_files(m.backup_files.clone().into());
        ui.set_info(m.info.clone().into());
        ui.set_status_flags(m.status_flags.clone().into());
        ui.set_rights(m.rights.clone().into());
        ui.set_panel_toggles(m.panel_toggles.clone().into());
        ui.set_load_pvs(m.load_pvs.clone().into());
        ui.set_library_rows(m.library_rows.clone().into());

        let backup_dir = backup::default_dir();
        ui.set_backup_dir(ss(backup_dir.display().to_string()));

        let app = App {
            w: w.as_weak(),
            m,
            inbox: SharedInbox::default(),
            sess: 0,
            handle: None,
            reg: Registry::new(&SBD44_D4),
            values: HashMap::new(),
            meters: Meters::default(),
            meters_new: true,
            last_meters: Instant::now(),
            conn: ConnectionState::Closed,
            read_only: false,
            meter_rate: 20,
            target: None,
            discovered: Vec::new(),
            sel_ch: 0,
            sel_band: 0,
            drag: None,
            copy_targets: Vec::new(),
            pending: None,
            toast_timer: Timer::default(),
            dirty: true,
            sent_at: HashMap::new(),
            held: HashMap::new(),
            backup_dir,
            backup_files: Vec::new(),
            view: curves::View::default(),
            startup_names: Vec::new(),
            startup_opts: empty_options(),
            net_pushed: (-1, -1),
            syncing: false,
            cfg: AppConfig::load(),
            unit_cfg: UnitConfig::default(),
            unit_key: "default".into(),
            preset_sel: 1,
            last_current: -1,
            store_slot: 1,
            slot_names: Vec::new(),
            slot_opts: empty_options(),
            last_mix: HashMap::new(),
            draft: None,
            edit_file: false,
            unit_values: HashMap::new(),
            library_files: Vec::new(),
            picker: Vec::new(),
            library_on_sync: false,
            sync_check: None,
            sync_slot: 1,
            new_models: Vec::new(),
            quit_ok: false,
            slot_sel_names: Vec::new(),
            slot_sel_opts: empty_options(),
            queued: None,
            adopt_slot: None,
            pulled_slot: None,
            going_live: false,
            align_due: false,
            store_after_live: None,
            connect_syncing: false,
            curve_list: Vec::new(),
            curve_preview: None,
            solo: None,
        };
        let app = Rc::new(RefCell::new(app));
        APP.with(|a| *a.borrow_mut() = Some(app.clone()));
        Self::wire(w);
        app.borrow_mut().init_static();
        app
    }

    fn wire(w: &AppWindow) {
        let api = w.global::<Api>();
        api.on_set_frac(|id, f, fine| with_app(|a| a.set_frac(id, f, fine)));
        api.on_reset(|id| with_app(|a| a.reset(id)));
        api.on_nudge(|id, d| with_app(|a| a.nudge(id, d)));
        api.on_toggle(|id| with_app(|a| a.toggle(id)));
        api.on_choose(|id, i| with_app(|a| a.choose(id, i)));
        api.on_entry_commit(|id, s| with_app(|a| a.entry_commit(id, s.to_string())));
        api.on_page_changed(|p| with_app(|a| a.page_changed(p)));
        api.on_select_channel(|i| with_app(|a| a.select_channel(i)));
        api.on_select_band(|i| with_app(|a| a.select_band(i)));
        api.on_graph_press(|x, y, w, h| with_app(|a| a.graph_press(x, y, w, h)));
        api.on_graph_drag(|x, y| with_app(|a| a.graph_drag(x, y)));
        api.on_graph_release(|| with_app(|a| a.drag = None));
        api.on_graph_wheel(|x, y, w, h, d| {
            let mut handled = false;
            with_app(|a| handled = a.graph_wheel(x, y, w, h, d));
            handled
        });
        api.on_copy_channel(|i| with_app(|a| a.copy_channel_ask(i)));
        api.on_discover(|| with_app(|a| a.discover()));
        api.on_connect_addr(|s| with_app(|a| a.connect_str(s.to_string())));
        api.on_connect_row(|i| with_app(|a| a.connect_row(i)));
        api.on_disconnect(|| with_app(|a| a.disconnect(true)));
        api.on_standby(|on| with_app(|a| a.standby(on)));
        api.on_locate(|| with_app(|a| a.locate()));
        api.on_login(|pw| with_app(|a| a.login(pw.to_string())));
        api.on_apply_network(|ip, mask, dhcp| {
            with_app(|a| a.network_ask(ip.to_string(), mask.to_string(), dhcp))
        });
        api.on_set_read_only(|on| with_app(|a| a.set_read_only(on)));
        api.on_confirm_alt(|| with_app(|a| a.confirm_alt()));
        api.on_confirm_ok(|| {
            let act = APP
                .with(|a| a.borrow().clone())
                .and_then(|app| app.try_borrow_mut().ok().and_then(|mut a| a.pending.take()));
            if let Some(act) = act {
                with_app(act);
            }
        });
        api.on_recall_selected(|| {
            with_app(|a| {
                let n = i32::from(a.preset_sel);
                a.recall_ask(n)
            })
        });
        api.on_store_dialog(|| with_app(|a| a.store_dialog()));
        api.on_store_commit(|name| {
            with_app(|a| {
                let n = a.store_slot;
                a.store_named(n, name.to_string())
            })
        });
        api.on_save_file(|| with_app(|a| a.save_file()));
        api.on_load_file(|| with_app(|a| a.load_file()));
        api.on_mixer_preset(|i| with_app(|a| a.mixer_preset_ask(i)));
        api.on_confirm_cancel(|| with_app(|a| a.pending = None));
        api.on_open_preset(|| with_app(|a| a.open_preset()));
        api.on_new_preset(|| with_app(|a| a.new_preset()));
        api.on_save_preset(|| {
            with_app(|a| {
                a.queued = None;
                a.save_current()
            })
        });
        api.on_save_preset_as(|| with_app(|a| a.save_preset_as()));
        api.on_make_startup(|| with_app(|a| a.make_startup()));
        api.on_pick_curve(|i| with_app(|a| a.pick_curve(i.max(0) as usize)));
        api.on_save_curve(|n| with_app(|a| a.save_curve(n.to_string())));
        api.on_close_preset(|| with_app(|a| a.close_preset()));
        api.on_send_to_unit(|| with_app(|a| a.send_to_unit()));
        api.on_open_library(|| with_app(|a| a.open_library()));
        api.on_library_sync_all(|| with_app(|a| a.library_sync_all()));
        api.on_library_push(|n| with_app(|a| a.library_push(n.clamp(1, 255) as u8)));
        api.on_library_pull(|n| with_app(|a| a.library_pull(n.clamp(1, 255) as u8)));
        api.on_library_verify(|n| with_app(|a| a.library_verify(n.clamp(1, 255) as u8)));
        api.on_sync_dialog(|| with_app(|a| a.start_prepare()));
        api.on_sync_send(|| with_app(|a| a.sync_send()));
        api.on_sync_store(|n| with_app(|a| a.sync_store(n.to_string())));
        api.on_sync_pull(|| with_app(|a| a.sync_pull()));
        api.on_sync_discard(|| with_app(|a| a.sync_discard()));
        api.on_sync_close(|| with_app(|a| a.close_sync_dialog()));
        api.on_sync_set_startup(|| with_app(|a| a.sync_set_startup()));
        api.on_set_preset_dir(|d| with_app(|a| a.set_preset_dir(d.to_string())));
        api.on_choose_preset_dir(|| with_app(|a| a.choose_preset_dir()));
        api.on_default_preset_dir(|| with_app(|a| a.default_preset_dir()));
    }

    fn ui<R>(&self, f: impl FnOnce(&Ui) -> R) -> Option<R> {
        self.w.upgrade().map(|w| f(&w.global::<Ui>()))
    }

    fn init_static(&mut self) {
        let mut gx = Vec::new();
        for (f, label) in [
            (20.0, "20"),
            (50.0, "50"),
            (100.0, "100"),
            (200.0, "200"),
            (500.0, "500"),
            (1000.0, "1k"),
            (2000.0, "2k"),
            (5000.0, "5k"),
            (10000.0, "10k"),
        ] {
            gx.push(GridLine {
                pos: curves::freq_to_frac(f) as f32,
                label: ss(label),
                major: true,
            });
        }
        for f in [
            30.0, 40.0, 60.0, 70.0, 80.0, 90.0, 300.0, 400.0, 600.0, 700.0, 800.0, 900.0, 3000.0,
            4000.0, 6000.0, 7000.0, 8000.0, 9000.0,
        ] {
            gx.push(GridLine {
                pos: curves::freq_to_frac(f) as f32,
                label: ss(""),
                major: false,
            });
        }
        sync(&self.m.grid_x, gx);
        let mut gy = Vec::new();
        let mut db = self.view.top_db - 6.0;
        while db > self.view.bottom_db {
            gy.push(GridLine {
                pos: self.view.db_to_frac(db) as f32,
                label: ss(format!("{db:+.0}")),
                major: db == 0.0,
            });
            db -= 6.0;
        }
        sync(&self.m.grid_y, gy);
        self.refresh_backups();
        self.refresh_library_files();
        self.refresh();
    }

    // ---- state helpers ------------------------------------------------------

    fn model(&self) -> &'static Model {
        self.reg.model
    }

    fn live(&self) -> bool {
        self.handle.is_some()
            && matches!(
                self.conn,
                ConnectionState::Connected | ConnectionState::Syncing
            )
    }

    fn effective_read_only(&self) -> bool {
        self.read_only || self.handle.as_ref().is_some_and(|h| h.is_read_only())
    }

    fn can_edit(&self, key: &Key, def: &ParamDef) -> bool {
        if matches!(def.kind, Kind::ReadOnly | Kind::Command) || key.struct_id == StructId::COMMAND
        {
            return false;
        }
        if self.going_live {
            return false;
        }
        if self.file_target() {
            return self.values.contains_key(key)
                && self
                    .draft
                    .as_ref()
                    .is_some_and(|d| d.path_of(key).is_some());
        }
        self.live() && !self.effective_read_only()
    }

    /// Edits go to the open preset file, not to a unit.
    fn file_target(&self) -> bool {
        self.edit_file && self.draft.is_some()
    }

    /// The editor pages accept edits (file target, or a writable unit).
    fn editable(&self) -> bool {
        !self.going_live && (self.file_target() || (self.live() && !self.effective_read_only()))
    }

    /// The connected unit's values, whatever the editor target is.
    fn unit_vals(&self) -> &HashMap<Key, Value> {
        if self.file_target() {
            &self.unit_values
        } else {
            &self.values
        }
    }

    /// Model the editor pages are built for.
    fn set_model(&mut self, model: &'static Model) {
        if std::ptr::eq(self.reg.model, model) {
            return;
        }
        self.reg = Registry::new(model);
        self.m.mixer_rows = (0..model.outputs).map(|_| vm()).collect();
        self.m.blc_inner = (0..model.blc_bands).map(|_| vm()).collect();
        self.sel_ch = 0;
        self.sel_band = 0;
    }

    /// Switch the editor target between the open file and the live unit.
    fn set_file_target(&mut self, on: bool) {
        if on {
            let Some(d) = &self.draft else { return };
            let (vals, model) = (d.values().clone(), d.model);
            if !self.edit_file {
                self.unit_values = std::mem::take(&mut self.values);
            }
            self.values = vals;
            self.edit_file = true;
            self.set_model(model);
        } else {
            if self.edit_file {
                self.values = std::mem::take(&mut self.unit_values);
            }
            self.edit_file = false;
            if let Some(h) = &self.handle {
                let m = h.model();
                self.set_model(m);
            }
        }
        self.held.clear();
        self.drag = None;
        self.dirty = true;
    }

    fn int(&self, k: &Key) -> Option<i64> {
        self.values.get(k).and_then(Value::as_int)
    }

    fn text(&self, k: &Key) -> Option<&str> {
        self.values.get(k).and_then(Value::as_str)
    }

    fn raw_or_default(&self, k: &Key) -> i64 {
        self.int(k)
            .or_else(|| self.reg.def(k).map(|d| d.default))
            .unwrap_or(0)
    }

    fn gk(def: &ParamDef) -> Key {
        Key::new(def.struct_id, def.member_id, 0, 0)
    }

    fn ck(def: &ParamDef, ch: u8, idx: u8) -> Key {
        Key::new(def.struct_id, def.member_id, ch, idx)
    }

    fn status_bits(&self) -> Option<u32> {
        self.int(&Self::gk(&model::HW_STATUS)).map(|v| v as u32)
    }

    fn channel_at(&self, i: usize) -> u8 {
        self.model().channels().nth(i).unwrap_or(0)
    }

    fn channel_name(&self, ch: u8) -> String {
        let n = self
            .text(&Self::ck(&model::NAME, ch, 0))
            .unwrap_or("")
            .trim()
            .to_string();
        if n.is_empty() { ch_label(ch) } else { n }
    }

    fn describe(&self, k: &Key) -> String {
        match self.reg.def(k) {
            Some(d)
                if d.struct_id == StructId::GLOBAL
                    || d.struct_id == StructId::PRESET_GLOBAL && k.channel == 0 =>
            {
                d.label.to_string()
            }
            Some(d) => format!("{} {}", ch_label(k.channel), d.label),
            None => k.to_string(),
        }
    }

    fn link_key(ch: u8) -> Key {
        Self::ck(&model::LINK, ch & !1, 2)
    }

    fn pv_def(&self, key: Key, def: &'static ParamDef, label: Option<&str>) -> PV {
        let known = self.values.contains_key(&key);
        let raw = self.int(&key).unwrap_or(def.default);
        let is = |d: &ParamDef| std::ptr::eq(def, d);
        let mut pv = PV {
            id: params::encode(&key),
            label: ss(label.unwrap_or(def.label)),
            enabled: self.can_edit(&key, def),
            known,
            options: empty_options(),
            ..Default::default()
        };
        match def.kind {
            Kind::Number {
                min,
                max,
                scale,
                unit,
                ..
            } => {
                pv.kind = 0;
                pv.value = (raw as f64 / scale) as f32;
                pv.min = (min as f64 / scale) as f32;
                pv.max = (max as f64 / scale) as f32;
                pv.frac = params::frac_of(def, raw);
                pv.text = ss(params::display(def, &key, raw));
                pv.widget = if is(&model::GAIN) || is(&model::MIXER) {
                    5
                } else if unit == Unit::Ratio {
                    6
                } else {
                    0
                };
                pv.resettable = is(&model::GAIN)
                    || is(&model::MIXER)
                    || is(&model::PEQ_GAIN)
                    || is(&model::COMP_GAIN);
                if is(&model::PEQ_GAIN) || is(&model::COMP_GAIN) {
                    pv.tone = if raw > 0 {
                        1
                    } else if raw < 0 {
                        2
                    } else {
                        0
                    };
                }
                if unit == Unit::Ratio {
                    pv.options = ratio_options();
                    pv.value = RATIOS
                        .iter()
                        .position(|r| (r * 10.0).round() as i64 == raw)
                        .map(|i| i as f32)
                        .unwrap_or(-1.0);
                }
                if unit == Unit::Ms && scale >= 1000.0 {
                    pv.sub = ss(params::ms_to_distance_hint(raw as f64 / scale));
                }
                if is(&model::ALIGN_DELAY) {
                    pv.sub = ss(format!(
                        "{:.2} ms",
                        raw as f64 / 100.0 / params::SPEED_OF_SOUND * 1000.0
                    ));
                }
            }
            Kind::Bool => {
                pv.kind = 1;
                pv.widget = 1;
                pv.value = if raw != 0 { 1.0 } else { 0.0 };
                pv.text = ss(def.display(raw));
            }
            Kind::Enum(opts) => {
                pv.kind = 2;
                pv.widget = 2;
                pv.value = opts
                    .iter()
                    .position(|(v, _)| *v == raw)
                    .map(|i| i as f32)
                    .unwrap_or(-1.0);
                pv.text = ss(def.display(raw));
                pv.options = options_model(opts);
            }
            Kind::Text(_) => {
                pv.kind = 3;
                pv.widget = 3;
                pv.text = ss(self.text(&key).unwrap_or(""));
            }
            _ => {
                pv.kind = 4;
                pv.widget = 4;
                pv.value = raw as f32;
                pv.text = ss(raw.to_string());
            }
        }
        pv
    }

    fn pv(&self, key: Key, label: Option<&str>) -> PV {
        match self.reg.def(&key) {
            Some(def) => self.pv_def(key, def, label),
            None => PV {
                id: params::encode(&key),
                label: ss(label.unwrap_or("?")),
                kind: 4,
                widget: 4,
                known: false,
                options: empty_options(),
                ..Default::default()
            },
        }
    }

    // ---- toasts and dialogs -------------------------------------------------

    pub fn toast(&mut self, msg: impl Into<String>, error: bool) {
        let msg = msg.into();
        if error {
            tracing::warn!("{msg}");
        } else {
            tracing::info!("{msg}");
        }
        self.ui(|u| {
            u.set_toast(ss(&msg));
            u.set_toast_error(error);
            u.set_toast_visible(true);
        });
        let w = self.w.clone();
        self.toast_timer.start(
            TimerMode::SingleShot,
            Duration::from_secs(if error { 7 } else { 4 }),
            move || {
                if let Some(w) = w.upgrade() {
                    w.global::<Ui>().set_toast_visible(false);
                }
            },
        );
    }

    fn confirm(
        &mut self,
        title: &str,
        text: &str,
        ok: &str,
        danger: bool,
        action: impl FnOnce(&mut App) + 'static,
    ) {
        self.pending = Some(Box::new(action));
        self.ui(|u| {
            u.set_confirm_title(ss(title));
            u.set_confirm_text(ss(text));
            u.set_confirm_ok_label(ss(ok));
            u.set_confirm_alt_label(ss(""));
            u.set_confirm_danger(danger);
            u.set_confirm_open(true);
        });
    }

    // ---- event intake ---------------------------------------------------------

    pub fn tick(&mut self) {
        self.flush_held();
        if self.align_due && !self.syncing {
            self.align_due = false;
            self.apply_align();
        }
        let ib = {
            let mut g = lock(&self.inbox);
            let sess = g.sess;
            std::mem::replace(
                &mut *g,
                Inbox {
                    sess,
                    ..Default::default()
                },
            )
        };
        if !ib.values.is_empty() {
            let file = self.file_target();
            let align_changed = ib.values.iter().any(|(k, v)| self.align_differs(k, v));
            if align_changed {
                self.align_due = true;
            }
            for (k, v) in ib.values {
                if file {
                    self.unit_values.insert(k, v);
                } else {
                    self.values.insert(k, v);
                }
            }
            self.dirty = true;
        }
        if let Some(c) = ib.conn {
            self.on_conn(c);
        }
        if !ib.toasts.is_empty() {
            let err = ib.toasts.iter().any(|t| t.1);
            let n = ib.toasts.len();
            let mut msg: Vec<String> = ib.toasts.into_iter().rev().take(3).map(|t| t.0).collect();
            msg.reverse();
            if n > 3 {
                msg.insert(0, format!("({} more messages)", n - 3));
            }
            self.toast(msg.join("\n"), err);
        }
        if ib.synced {
            self.align_due = true;
            self.on_full_read();
            if self.syncing {
                self.toast("All settings read from the unit.", false);
            }
            self.syncing = false;
            self.dirty = true;
        }
        if !ib.failed.is_empty()
            && let Some(h) = &self.handle
        {
            h.read(&ib.failed);
        }
        if let Some(m) = ib.meters {
            self.meters = m;
            self.meters_new = true;
        }
        if self.dirty {
            self.dirty = false;
            self.refresh();
        }
        let period = if self.meter_rate > 0 {
            Duration::from_millis(1000 / self.meter_rate as u64)
        } else {
            Duration::MAX
        };
        if self.meters_new && self.last_meters.elapsed() >= period.min(Duration::from_secs(3600)) {
            self.meters_new = false;
            self.last_meters = Instant::now();
            self.refresh_meters();
        }
    }

    fn on_conn(&mut self, c: ConnectionState) {
        if c == ConnectionState::Syncing {
            self.syncing = true;
        }
        if c == ConnectionState::Reconnecting && self.conn != ConnectionState::Reconnecting {
            self.toast("Connection to the unit lost. Reconnecting…", true);
        }
        if c == ConnectionState::Connected && self.conn == ConnectionState::Reconnecting {
            self.toast("Reconnected.", false);
        }
        self.conn = c;
        self.dirty = true;
    }

    // ---- refresh ------------------------------------------------------------

    fn refresh(&mut self) {
        self.refresh_status();
        if self.handle.is_some() || self.file_target() {
            self.refresh_overview();
            self.refresh_channel();
            self.refresh_device();
        }
        if self.handle.is_some() {
            self.refresh_presets();
        }
        self.refresh_file();
    }

    fn refresh_settings(&mut self) {
        let g = self.unit_cfg.amp_gain_db;
        let amp = PV {
            id: ID_AMP_GAIN,
            label: ss("Amplifier voltage gain"),
            kind: 0,
            widget: 0,
            value: g as f32,
            min: AMP_GAIN_RANGE.0 as f32,
            max: AMP_GAIN_RANGE.1 as f32,
            frac: ((g - AMP_GAIN_RANGE.0) / (AMP_GAIN_RANGE.1 - AMP_GAIN_RANGE.0)) as f32,
            text: ss(format!("{g:.1} dB")),
            sub: ss(format!("≈ ×{:.0} in voltage", 10f64.powf(g / 20.0))),
            enabled: true,
            known: true,
            options: empty_options(),
            ..Default::default()
        };
        let load_opts = options_model(&[(4, "4 Ω"), (8, "8 Ω"), (16, "16 Ω")]);
        let loads: Vec<PV> = (0..self.model().outputs as usize)
            .map(|o| {
                let l = self.unit_cfg.load_of(o);
                PV {
                    id: ID_LOAD_BASE - o as i32,
                    label: ss(format!("Out {} load", o + 1)),
                    kind: 2,
                    widget: 2,
                    value: config::LOADS
                        .iter()
                        .position(|&x| x == l)
                        .map(|i| i as f32)
                        .unwrap_or(-1.0),
                    text: ss(format!("{l} Ω")),
                    options: load_opts.clone(),
                    enabled: true,
                    known: true,
                    ..Default::default()
                }
            })
            .collect();
        sync(&self.m.load_pvs, loads);
        let who = if self.handle.is_some() {
            format!("for unit {}", self.unit_key)
        } else {
            "default (no unit connected)".into()
        };
        let path = config::path();
        self.ui(|u| {
            u.set_amp_gain_pv(amp);
            u.set_amp_cfg_text(ss(format!("Saved {who} in {}.", path.display())));
        });
    }

    fn refresh_status(&mut self) {
        self.refresh_settings();
        let (txt, level) = match (self.handle.is_some(), self.conn) {
            (false, _) => ("Not connected".to_string(), 2),
            (true, ConnectionState::Connected) => ("Connected".into(), 0),
            (true, ConnectionState::Syncing) => ("Reading…".into(), 1),
            (true, ConnectionState::Connecting) => ("Connecting…".into(), 1),
            (true, ConnectionState::Reconnecting) => ("Reconnecting…".into(), 1),
            (true, ConnectionState::Closed) => ("Disconnected".into(), 2),
        };
        let title = match &self.handle {
            Some(h) => {
                let name = self
                    .text(&Self::gk(&model::UNIT_NAME))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let name = if name.is_empty() {
                    "Unit".to_string()
                } else {
                    name
                };
                format!("{name} · {}", h.addr().ip())
            }
            None => "dspctl".into(),
        };
        let title = match (&self.draft, self.file_target()) {
            (Some(d), true) => d.title(),
            (Some(d), false) => format!("{title} · {}", d.title()),
            (None, _) => title,
        };
        let editing = self.handle.is_some() || self.file_target();
        let ro = self.effective_read_only();
        let connected = self.handle.is_some();
        let sync = if self.syncing || self.conn == ConnectionState::Syncing {
            "Reading settings from the unit…"
        } else {
            ""
        };
        self.ui(|u| {
            u.set_conn_text(ss(&txt));
            u.set_conn_level(level);
            u.set_unit_title(ss(&title));
            u.set_read_only(ro);
            u.set_connected(connected);
            u.set_editing(editing);
            u.set_sync_text(ss(sync));
        });
    }

    fn strip(&self, ch: u8) -> Strip {
        let out = ch >= OUTPUT_BASE;
        let pair = if out {
            format!("Link {}+{}", ch - OUTPUT_BASE + 1, ch - OUTPUT_BASE + 2)
        } else {
            format!("Link {}+{}", ch + 1, ch + 2)
        };
        let mut link = self.pv(Self::link_key(ch), Some("Link"));
        link.label = ss(&pair);
        // An input that selects a summed jack pair ("Analog 1+2") uses both
        // jacks; its partner input is then unused and the pair link means
        // nothing.
        let summed = |c: u8| self.summed_source(c);
        let note = if !out && ch % 2 == 1 && summed(ch - 1) {
            format!("Unused: In {} sums both jacks", ch)
        } else {
            String::new()
        };
        let has_link = ch.is_multiple_of(2) && (out || !summed(ch));
        Strip {
            ch: i32::from(ch),
            title: ss(ch_label(ch).to_uppercase()),
            name: self.pv(Self::ck(&model::NAME, ch, 0), Some("Name")),
            source: if out {
                PV::default()
            } else {
                self.pv(Self::ck(&model::INPUT_SELECT, ch, 0), Some("Source"))
            },
            gain: self.pv(Self::ck(&model::GAIN, ch, 0), Some("Gain")),
            mute: self.pv(Self::ck(&model::MUTE, ch, 0), Some("Mute")),
            invert: self.pv(Self::ck(&model::INVERT, ch, 0), Some("Polarity")),
            link,
            solo: self.solo_pv(ch),
            align: if out {
                self.pv(Self::ck(&model::ALIGN_DELAY, ch, 0), Some("Alignment"))
            } else {
                PV::default()
            },
            has_source: !out,
            has_link,
            note: ss(&note),
        }
    }

    /// Name of the input's selected source contains "+" (a summed jack pair).
    fn summed_source(&self, ch: u8) -> bool {
        let k = Self::ck(&model::INPUT_SELECT, ch, 0);
        let Some(Value::Int(v)) = self.values.get(&k) else {
            return false;
        };
        match model::INPUT_SELECT.kind {
            Kind::Enum(opts) => opts.iter().any(|(c, n)| c == v && n.contains('+')),
            _ => false,
        }
    }

    fn refresh_overview(&mut self) {
        let model = self.model();
        let ins: Vec<Strip> = model.input_channels().map(|c| self.strip(c)).collect();
        let outs: Vec<Strip> = model.output_channels().map(|c| self.strip(c)).collect();
        sync(&self.m.inputs, ins);
        sync(&self.m.outputs, outs);
        // Routing matrix: rows = outputs, columns = inputs.
        sync(
            &self.m.mixer_cols,
            model
                .input_channels()
                .map(|c| ss(self.channel_name(c)))
                .collect(),
        );
        let mut rows = Vec::new();
        for (r, out) in model.output_channels().enumerate() {
            let cells: Vec<PV> = model
                .input_channels()
                .map(|i| self.pv(Self::ck(&model::MIXER, out, i), None))
                .collect();
            let inner = &self.m.mixer_rows[r];
            sync(inner, cells);
            rows.push(MixRow {
                label: ss(self.channel_name(out)),
                cells: inner.clone().into(),
            });
        }
        sync(&self.m.mixer, rows);

        let pnum = self.int(&Self::gk(&model::PRESET_NUMBER));
        let pname = self
            .text(&Self::gk(&model::PRESET_NAME))
            .map(|s| s.trim().to_string());
        let ptxt = match (pnum, pname) {
            (Some(n), Some(name)) if !name.is_empty() => format!("{n} · {name}"),
            (Some(n), _) => {
                let slot = self
                    .text(&Key::new(
                        StructId::PRESET_GLOBAL,
                        MemberId::SHORT_NAME,
                        n as u8,
                        0,
                    ))
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if slot.is_empty() {
                    format!("{n}")
                } else {
                    format!("{n} · {slot}")
                }
            }
            _ => "—".into(),
        };
        let st = self.status_bits();
        let standby = st.is_some_and(|s| s & status::STANDBY != 0);
        let changed = st.is_some_and(|s| s & status::PRESET_CHANGED != 0);
        self.ui(|u| {
            u.set_preset_text(ss(&ptxt));
            u.set_standby(standby);
            u.set_preset_changed(changed);
        });
    }

    fn refresh_meters(&mut self) {
        let m = &self.meters;
        let live = |o: usize| -> String {
            match (m.out_voltage.get(o), m.out_current.get(o)) {
                (Some(v), Some(a)) => format!("{v:.1} V · {a:.2} A · {:.0} W", v * a),
                (Some(v), None) => format!("{v:.1} V"),
                _ => String::new(),
            }
        };
        let mk = |vu: Option<&i8>, gr: Option<&i8>, on: bool| -> MeterV {
            if !on {
                return MeterV {
                    text: ss("—"),
                    ..Default::default()
                };
            }
            let db = vu.copied().map(f32::from).unwrap_or(-48.0);
            let g = gr.copied().map(f32::from).unwrap_or(0.0).max(0.0);
            MeterV {
                vu: ((db + 48.0) / 60.0).clamp(0.0, 1.0),
                gr: (g / 24.0).clamp(0.0, 1.0),
                text: ss(if db <= -48.0 {
                    "-∞".to_string()
                } else {
                    format!("{db:+.0} dB")
                }),
                gr_text: ss(if g >= 1.0 {
                    format!("GR {g:.0}")
                } else {
                    String::new()
                }),
                level: if db >= 10.0 {
                    2
                } else if db > 0.0 {
                    1
                } else {
                    0
                },
                live: ss(""),
            }
        };
        let on = self.meter_rate > 0 && self.live();
        let model = self.model();
        let ins: Vec<MeterV> = (0..model.inputs as usize)
            .map(|i| mk(m.vu_in.get(i), m.gr_in.get(i), on))
            .collect();
        let outs: Vec<MeterV> = (0..model.outputs as usize)
            .map(|i| MeterV {
                live: ss(live(i)),
                ..mk(m.vu_out.get(i), m.gr_out.get(i), on)
            })
            .collect();
        let ch = self.channel_at(self.sel_ch);
        let (ch_meter, live_text) = if ch >= OUTPUT_BASE {
            let o = (ch - OUTPUT_BASE) as usize;
            let l = live(o);
            (
                outs.get(o).cloned().unwrap_or_default(),
                if l.is_empty() {
                    "Measured output voltage/current: not reported by this unit (measured gain unavailable).".to_string()
                } else {
                    format!("Live output: {l}")
                },
            )
        } else {
            (
                ins.get(ch as usize).cloned().unwrap_or_default(),
                String::new(),
            )
        };
        sync(&self.m.meters_in, ins);
        sync(&self.m.meters_out, outs);
        let (t, lvl) = match m.temperature {
            Some(t) => (
                format!("{t} °C"),
                if t >= 75 {
                    2
                } else if t >= 60 {
                    1
                } else {
                    0
                },
            ),
            None => ("— °C".into(), 0),
        };
        self.ui(|u| {
            u.set_ch_meter(ch_meter);
            u.set_live_text(ss(&live_text));
            u.set_temperature(ss(&t));
            u.set_temp_level(lvl);
        });
    }

    fn channel_curve(&self, ch: u8) -> curves::Channel {
        let model = self.model();
        let bands = (0..model.peq_bands(ch))
            .map(|b| Band {
                kind: self.raw_or_default(&Self::ck(&model::PEQ_TYPE, ch, b)) as u8,
                freq: self.raw_or_default(&Self::ck(&model::PEQ_FREQ, ch, b)) as f64,
                q: self.raw_or_default(&Self::ck(&model::PEQ_Q, ch, b)) as f64 / 10.0,
                gain_db: self.raw_or_default(&Self::ck(&model::PEQ_GAIN, ch, b)) as f64 / 100.0,
                on: self.raw_or_default(&Self::ck(&model::PEQ_ON, ch, b)) != 0,
            })
            .collect();
        let xo = |hp: bool| {
            let (f, t, o) = if hp {
                (&model::HPF_FREQ, &model::HPF_TYPE_IN, &model::HPF_ON)
            } else {
                (&model::LPF_FREQ, &model::LPF_TYPE_IN, &model::LPF_ON)
            };
            Some(Xover {
                high_pass: hp,
                code: self.raw_or_default(&Self::ck(t, ch, 0)) as u8,
                freq: self.raw_or_default(&Self::ck(f, ch, 0)) as f64,
                on: self.raw_or_default(&Self::ck(o, ch, 0)) != 0,
            })
        };
        curves::Channel {
            bands,
            hpf: xo(true),
            lpf: xo(false),
        }
    }

    fn band_pos(&self, b: &Band) -> (f64, f64) {
        let g = if curves::type_has_gain(b.kind) {
            b.gain_db
        } else {
            0.0
        };
        (curves::freq_to_frac(b.freq), self.view.db_to_frac(g))
    }

    fn refresh_channel(&mut self) {
        let model = self.model();
        let ch = self.channel_at(self.sel_ch);
        let out = ch >= OUTPUT_BASE;
        sync(
            &self.m.channel_tabs,
            model.channels().map(|c| ss(ch_label(c))).collect(),
        );
        let k = |d: &ParamDef, i: u8| Self::ck(d, ch, i);

        let name_pv = self.pv(k(&model::NAME, 0), Some("Name"));
        let source_pv = self.pv(k(&model::INPUT_SELECT, 0), Some("Source"));
        let gain_pv = self.pv(k(&model::GAIN, 0), Some("Gain"));
        let mute_pv = self.pv(k(&model::MUTE, 0), Some("Mute"));
        let solo_pv = self.solo_pv(ch);
        let invert_pv = self.pv(k(&model::INVERT, 0), Some("Polarity"));
        let delay_pv = self.pv(
            k(&model::DELAY_IN, 0),
            Some(if out { "Speaker delay" } else { "Delay" }),
        );
        let align_pv = self.pv(k(&model::ALIGN_DELAY, 0), Some("Alignment"));

        sync(
            &self.m.ch_hpf,
            vec![
                self.pv(k(&model::HPF_FREQ, 0), Some("Frequency")),
                self.pv(k(&model::HPF_TYPE_IN, 0), Some("Slope")),
                self.pv(k(&model::HPF_ON, 0), Some("On")),
            ],
        );
        sync(
            &self.m.ch_lpf,
            vec![
                self.pv(k(&model::LPF_FREQ, 0), Some("Frequency")),
                self.pv(k(&model::LPF_TYPE_IN, 0), Some("Slope")),
                self.pv(k(&model::LPF_ON, 0), Some("On")),
            ],
        );
        let mut lim = vec![
            self.pv(k(&model::LIM_THRESHOLD_IN, 0), Some("Threshold")),
            self.pv(k(&model::LIM_ATTACK, 0), Some("Attack")),
            self.pv(k(&model::LIM_RELEASE, 0), Some("Release")),
        ];
        if out {
            let o = (ch - OUTPUT_BASE) as usize;
            let (g, z) = (self.unit_cfg.amp_gain_db, self.unit_cfg.load_of(o));
            if let Some(r) = self.int(&k(&model::LIM_THRESHOLD_OUT, 0)) {
                lim[0].sub = ss(config::limiter_text(r as f64 / 100.0, g, z));
            }
        }
        sync(&self.m.ch_limiter, lim);
        let amp_info = if out {
            let o = (ch - OUTPUT_BASE) as usize;
            format!(
                "Thresholds are dBu (0 dBu = 0.775 V). Speaker equivalents use the amplifier gain {:.1} dB and {} Ω load set in Settings (this unit does not report its gain).",
                self.unit_cfg.amp_gain_db,
                self.unit_cfg.load_of(o)
            )
        } else {
            "Thresholds are dBu (0 dBu = 0.775 V).".to_string()
        };
        let lim_note = if out {
            "Capped at +12.6 dB (factory amp protection)."
        } else {
            "+24 dB = off."
        };
        let mut groups = Vec::new();
        for n in 0..model.blc_bands {
            let fi = Model::BLC_PEQ_BASE + n;
            let ci = 1 + n;
            let ps = vec![
                self.pv(k(&model::BLC_ON, fi), Some("Enable")),
                self.pv(k(&model::BLC_TYPE, fi), Some("Filter")),
                self.pv(k(&model::BLC_FREQ, fi), Some("Frequency")),
                self.pv(k(&model::BLC_Q, fi), Some("Q")),
                self.pv(k(&model::BLC_THRESHOLD, ci), Some("Threshold")),
                self.pv(k(&model::BLC_RATIO, ci), Some("Ratio")),
                self.pv(k(&model::BLC_ATTACK, ci), Some("Attack")),
                self.pv(k(&model::BLC_RELEASE, ci), Some("Release")),
            ];
            let mut ps = ps;
            // A full-range band compressor has no band: frequency and Q do nothing.
            if self.int(&k(&model::BLC_TYPE, fi)) == Some(255) {
                for p in &mut ps[2..4] {
                    p.enabled = false;
                    p.text = ss("—");
                }
            }
            if out {
                let o = (ch - OUTPUT_BASE) as usize;
                if let Some(r) = self.int(&k(&model::BLC_THRESHOLD, ci))
                    && r < 2400
                {
                    ps[4].sub = ss(config::rms_text(
                        r as f64 / 100.0,
                        self.unit_cfg.amp_gain_db,
                        self.unit_cfg.load_of(o),
                    ));
                }
            }
            let inner = &self.m.blc_inner[n as usize];
            sync(inner, ps);
            groups.push(PVGroup {
                title: ss(format!("Band {}", n + 1)),
                params: inner.clone().into(),
            });
        }
        sync(&self.m.ch_blc, groups);
        let dyn_summary = {
            let g = |d: &ParamDef, i: u8| self.int(&k(d, i));
            let bands_on: Vec<String> = (0..model.blc_bands)
                .filter(|n| {
                    g(&model::BLC_ON, Model::BLC_PEQ_BASE + n) == Some(1)
                        && g(&model::BLC_THRESHOLD, 1 + n).is_some_and(|t| t < 2400)
                })
                .map(|n| (n + 1).to_string())
                .collect();
            let fmt = |d: &'static ParamDef, i: u8| {
                g(d, i)
                    .map(|r| params::display(d, &k(d, i), r))
                    .unwrap_or_else(|| "—".into())
            };
            format!(
                "RMS comp {} · {} · rel {} / hold {} · band comps active: {}",
                fmt(&model::COMP_GAIN, 0),
                fmt(&model::COMP_RATIO, 0),
                fmt(&model::COMP_RELEASE, 0),
                fmt(&model::COMP_HOLD, 0),
                if bands_on.is_empty() {
                    "none".to_string()
                } else {
                    bands_on.join(", ")
                }
            )
        };

        // PEQ bands and curves.
        let curve = self.channel_curve(ch);
        let nb = model.peq_bands(ch) as usize;
        if self.sel_band >= nb {
            self.sel_band = 0;
        }
        let mut rows = Vec::new();
        for (b, band) in curve.bands.iter().enumerate() {
            let bi = b as u8;
            let (x, y) = self.band_pos(band);
            let mut gain = self.pv(k(&model::PEQ_GAIN, bi), Some("Gain"));
            if !curves::type_has_gain(band.kind) {
                gain.enabled = false;
            }
            rows.push(BandRow {
                index: b as i32,
                label: ss((b + 1).to_string()),
                r#type: self.pv(k(&model::PEQ_TYPE, bi), Some("Type")),
                freq: self.pv(k(&model::PEQ_FREQ, bi), Some("Frequency")),
                q: self.pv(k(&model::PEQ_Q, bi), Some("Q")),
                gain,
                on: self.pv(k(&model::PEQ_ON, bi), Some("On")),
                x: x as f32,
                y: y as f32,
                active: band.on,
                color: band_color(b),
            });
        }
        sync(&self.m.bands, rows);
        let view = self.view;
        let pts = 240;
        let band_paths: Vec<SharedString> = curve
            .bands
            .iter()
            .filter(|b| b.on)
            .map(|b| ss(view.svg_path(pts, |f| b.mag_db(f))))
            .collect();
        sync(&self.m.curve_bands, band_paths);
        let total = view.svg_path(pts, |f| curve.total_db(f));
        let xo_active =
            curve.hpf.is_some_and(|x| x.active()) || curve.lpf.is_some_and(|x| x.active());
        let xover = if xo_active {
            view.svg_path(pts, |f| curve.xover_db(f))
        } else {
            String::new()
        };
        let sb = curve.bands.get(self.sel_band).copied();
        let sel_path = sb
            .filter(|b| b.on)
            .map(|b| view.svg_path(pts, |f| b.mag_db(f)))
            .unwrap_or_default();
        let (sel_title, sel_hint) = match sb {
            Some(b) => {
                let tname = model::PEQ_TYPES
                    .iter()
                    .find(|(c, _)| *c == i64::from(b.kind))
                    .map(|(_, n)| *n)
                    .unwrap_or("?");
                let hint = match b.kind {
                    filter::BELL => format!(
                        "Bell Q {:.1} on this unit ≈ RBJ Q {:.2} (≈ {:.2} octaves; ALLDSP bells are 1.4× wider than RBJ).",
                        b.q,
                        b.q / curves::BELL_Q_FACTOR,
                        curves::q_to_octaves(b.q / curves::BELL_Q_FACTOR)
                    ),
                    filter::LOW_SHELF | filter::HIGH_SHELF => {
                        format!(
                            "Shelf: Q sets the slope, {:.1} dB/oct (30 / Q). Q below 3 is raised to 3.",
                            curves::shelf_slope_db_oct(b.q)
                        )
                    }
                    filter::NOTCH => format!(
                        "Notch: ALLControl shows this Q ×10 ({:.0}). No gain.",
                        b.q * 10.0
                    ),
                    filter::HIGH_PASS | filter::LOW_PASS => format!(
                        "2nd-order filter: ALLControl shows this Q ÷10 ({:.2}). No gain.",
                        b.q / 10.0
                    ),
                    filter::ALLPASS => "All-pass: phase only, flat magnitude. No gain.".into(),
                    _ => String::new(),
                };
                (
                    format!(
                        "BAND {} · {}{}",
                        self.sel_band + 1,
                        tname.to_uppercase(),
                        if b.on { "" } else { " (off)" }
                    ),
                    hint,
                )
            }
            None => (String::new(), String::new()),
        };

        // Link and copy targets.
        let lk = Self::link_key(ch);
        let partner = ch ^ 1;
        let mut link = self.pv(lk, Some("Link"));
        link.label = ss("Link");
        let linked = self.int(&lk) == Some(1);
        let link_text = format!(
            "Pair {} + {}: {}",
            ch_label(ch & !1),
            ch_label((ch & !1) + 1),
            if linked {
                format!("linked, edits also apply to {}.", ch_label(partner))
            } else {
                "not linked.".into()
            }
        );
        self.copy_targets = model
            .channels()
            .filter(|&c| c != ch && (c >= OUTPUT_BASE) == out)
            .collect();
        sync(
            &self.m.copy_targets,
            self.copy_targets.iter().map(|&c| ss(ch_label(c))).collect(),
        );

        let title = format!("{} · {}", ch_label(ch), self.channel_name(ch));
        let copy_pv = PV {
            id: ID_COPY,
            label: ss("Copy to"),
            kind: 2,
            widget: 2,
            value: -1.0,
            text: ss("Copy to…"),
            options: ModelRc::new(VecModel::from(
                self.copy_targets
                    .iter()
                    .map(|&c| ss(format!("{} ({})", ch_label(c), self.channel_name(c))))
                    .collect::<Vec<_>>(),
            )),
            enabled: self.editable(),
            known: true,
            ..Default::default()
        };
        let sel_band = self.sel_band as i32;
        let sel_ch = self.sel_ch as i32;
        self.ui(|u| {
            u.set_sel_ch(sel_ch);
            u.set_ch_output(out);
            u.set_ch_title(ss(&title));
            u.set_ch_name(name_pv);
            u.set_ch_source(source_pv);
            u.set_ch_gain(gain_pv);
            u.set_ch_mute(mute_pv);
            u.set_ch_solo(solo_pv);
            u.set_ch_invert(invert_pv);
            u.set_ch_delay(delay_pv);
            u.set_ch_align(align_pv);
            u.set_copy_pv(copy_pv);
            u.set_dyn_summary(ss(&dyn_summary));
            u.set_amp_info(ss(&amp_info));
            u.set_limiter_note(ss(lim_note));
            u.set_sel_band(sel_band);
            u.set_sel_band_title(ss(&sel_title));
            u.set_sel_band_hint(ss(&sel_hint));
            u.set_curve_total(ss(&total));
            u.set_curve_xover(ss(&xover));
            u.set_curve_sel(ss(&sel_path));
            u.set_ch_link(link);
            u.set_link_text(ss(&link_text));
        });
    }

    fn preset_slot_name(&self, n: u8) -> String {
        self.unit_vals()
            .get(&Key::new(
                StructId::PRESET_GLOBAL,
                MemberId::SHORT_NAME,
                n,
                0,
            ))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    }

    fn slot_empty(name: &str) -> bool {
        name.is_empty()
            || name.eq_ignore_ascii_case("empty")
            || name.eq_ignore_ascii_case("empty preset")
    }

    fn startup_raw(&self) -> Option<i64> {
        self.unit_vals()
            .get(&Self::gk(&model::STARTUP_PRESET))
            .and_then(Value::as_int)
    }

    fn readonly_presets(&self) -> u8 {
        self.startup_raw()
            .map(|v| ((v >> 8) & 0xff) as u8)
            .unwrap_or(0)
    }

    fn refresh_presets(&mut self) {
        let model = self.model();
        let cur = self
            .unit_vals()
            .get(&Self::gk(&model::PRESET_NUMBER))
            .and_then(Value::as_int)
            .unwrap_or(-1);
        let startup = self.startup_raw().map(|v| v & 0xff);
        let ro = self.readonly_presets();
        let rows: Vec<PresetRow> = (1..=model.presets)
            .map(|n| {
                let name = self.preset_slot_name(n);
                PresetRow {
                    n: i32::from(n),
                    empty: Self::slot_empty(&name),
                    name: ss(&name),
                    current: i64::from(n) == cur,
                    locked: n <= ro,
                    startup: startup == Some(i64::from(n)),
                }
            })
            .collect();
        sync(&self.m.presets, rows);

        let names: Vec<String> = std::iter::once("Last setting".to_string())
            .chain((1..=model.presets).map(|n| {
                let nm = self.preset_slot_name(n);
                if Self::slot_empty(&nm) {
                    format!("{n} (empty)")
                } else {
                    format!("{n} · {nm}")
                }
            }))
            .collect();
        if names != self.startup_names {
            self.startup_opts =
                ModelRc::new(VecModel::from(names.iter().map(ss).collect::<Vec<_>>()));
            self.startup_names = names;
        }
        let (idx, text) = match startup {
            Some(STARTUP_LAST) => (0.0, "Last setting".to_string()),
            Some(n) => (
                n as f32,
                self.startup_names
                    .get(n as usize)
                    .cloned()
                    .unwrap_or(format!("{n}")),
            ),
            None => (-1.0, String::new()),
        };
        let pv = PV {
            id: ID_STARTUP,
            label: ss("Startup preset"),
            kind: 2,
            value: idx,
            frac: 0.0,
            text: ss(text),
            options: self.startup_opts.clone(),
            enabled: self.live() && !self.effective_read_only(),
            known: startup.is_some(),
            widget: 2,
            ..Default::default()
        };
        if cur != self.last_current && cur > 0 {
            self.last_current = cur;
            self.preset_sel = cur as u8;
        }
        let slot_names: Vec<String> = self.startup_names.iter().skip(1).cloned().collect();
        if slot_names != self.slot_names {
            self.slot_opts = ModelRc::new(VecModel::from(
                slot_names.iter().map(ss).collect::<Vec<_>>(),
            ));
            self.slot_names = slot_names;
        }
        let mk_slot = |id: i32,
                       label: &str,
                       n: u8,
                       names: &[String],
                       opts: &ModelRc<SharedString>,
                       enabled: bool| PV {
            id,
            label: ss(label),
            kind: 2,
            widget: 2,
            value: f32::from(n) - 1.0,
            text: ss(names
                .get(usize::from(n).saturating_sub(1))
                .cloned()
                .unwrap_or_default()),
            options: opts.clone(),
            enabled,
            known: !names.is_empty(),
            ..Default::default()
        };
        let live = self.live();
        let preset_pv = mk_slot(
            ID_PRESET_SEL,
            "Preset",
            self.preset_sel,
            &self.slot_names,
            &self.slot_opts,
            live,
        );
        let store_pv = mk_slot(
            ID_STORE_SLOT,
            "Slot",
            self.store_slot,
            &self.slot_names,
            &self.slot_opts,
            live,
        );
        let store_warn = {
            let nm = self.preset_slot_name(self.store_slot);
            if Self::slot_empty(&nm) {
                String::new()
            } else {
                format!("Slot {} \"{nm}\" will be overwritten.", self.store_slot)
            }
        };
        self.ui(|u| {
            u.set_preset_pv(preset_pv);
            u.set_store_slot_pv(store_pv);
            u.set_store_warn(ss(&store_warn));
        });
        let info = if ro > 0 {
            format!("Slots 1–{ro} are read-only (factory); storing there needs Developer level.")
        } else {
            String::new()
        };
        self.ui(|u| {
            u.set_startup_pv(pv);
            u.set_preset_info(ss(&info));
        });
    }

    fn refresh_device(&mut self) {
        if self.file_target() {
            self.refresh_device_offline();
            return;
        }
        let Some(h) = self.handle.clone() else { return };
        let a = h.announcement();
        let gi = |d: &ParamDef| self.int(&Self::gk(d));
        let gt = |d: &ParamDef| self.text(&Self::gk(d)).map(|s| s.trim().to_string());
        let mut info = vec![
            KV {
                k: ss("Model"),
                v: ss(self.model().name),
            },
            KV {
                k: ss("Model name"),
                v: ss(gt(&model::MODEL_NAME).unwrap_or_else(|| "—".into())),
            },
            KV {
                k: ss("Firmware"),
                v: ss(gi(&model::SW_VERSION)
                    .map(params::sw_version)
                    .unwrap_or_else(|| "—".into())),
            },
            KV {
                k: ss("Build"),
                v: ss(gi(&model::BUILD_NUMBER)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "—".into())),
            },
            KV {
                k: ss("Model firmware"),
                v: ss(gi(&model::MODEL_FIRMWARE)
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "—".into())),
            },
            KV {
                k: ss("Address"),
                v: ss(h.addr().to_string()),
            },
            KV {
                k: ss("MAC"),
                v: ss(&a.mac),
            },
            KV {
                k: ss("Serial"),
                v: ss(a.serial.to_string()),
            },
            KV {
                k: ss("Hardware"),
                v: ss(format!(
                    "{}.{}.{}",
                    a.hw_version[0], a.hw_version[1], a.hw_version[2]
                )),
            },
            KV {
                k: ss("Skin"),
                v: ss(format!(
                    "{}.{}.{}{}",
                    a.skin[0],
                    a.skin[1],
                    a.skin[2],
                    if a.mk2 { " (MK2)" } else { "" }
                )),
            },
        ];
        if let Some(t) = self.meters.temperature {
            info.push(KV {
                k: ss("Temperature"),
                v: ss(format!("{t} °C")),
            });
        }
        sync(&self.m.info, info);

        let st = self.status_bits();
        let flags: Vec<Flag> = [
            (status::INIT_RUNNING, "Init running", false),
            (status::MEMORY_TEST_FAILED, "Memory test failed", true),
            (status::STANDBY, "Standby", false),
            (status::CODEC_FAILED, "Codec failed", true),
            (status::DSP_NOT_SYNCED, "DSP not synced", true),
            (status::PROTECT, "Protect", true),
            (status::DIM_DISPLAY, "Display dimmed", false),
            (status::DISABLE_DISPLAY, "Display off", false),
            (status::USER_CONFIG, "User config", false),
            (status::PRESET_CHANGED, "Preset changed (unsaved)", false),
            (status::AES_BACKUP, "AES/analog backup active", false),
            (status::TELNET_ENABLED, "Telnet enabled", false),
            (
                status::LOCK_FRONT_PANEL_KEYS,
                "Front-panel keys locked",
                false,
            ),
        ]
        .into_iter()
        .map(|(bit, label, bad)| Flag {
            label: ss(label),
            on: st.is_some_and(|s| s & bit != 0),
            bad,
        })
        .collect();
        sync(&self.m.status_flags, flags);

        let rights = gi(&model::ACCESS_RIGHTS).map(|v| v as u32);
        let rflags: Vec<Flag> = [
            (access::IN_CHANNEL, "Input channels"),
            (access::OUT_CHANNEL, "Output channels"),
            (access::LOAD_PRESET, "Load preset"),
            (access::SAVE_PRESET, "Save preset"),
            (access::FRONT_PANEL_ENABLED, "Front panel"),
            (access::UNIT_NAME, "Unit name"),
            (access::UNIT_CONFIGURATION, "Unit configuration"),
            (access::LOAD_EMPTY_PRESET, "Load empty preset"),
            (access::ADMIN_ACCESS_RIGHTS, "Admin rights"),
            (access::DEVELOPER_ACCESS_RIGHTS, "Developer rights"),
            (access::SHOW_FULL_SKIN, "Full skin"),
        ]
        .into_iter()
        .map(|(bit, label)| Flag {
            label: ss(label),
            on: rights.is_some_and(|r| r & bit != 0),
            bad: false,
        })
        .collect();
        sync(&self.m.rights, rflags);

        let level = gi(&model::CURRENT_USER);
        let lt = match level {
            Some(l) => {
                let mut s = format!("{} ({l})", user::name(l as u32));
                if l > i64::from(user::ADMIN) {
                    s.push_str(". The vendor app only allows the main panel at this level; log in as Admin if the unit refuses edits.");
                }
                s
            }
            None => "—".into(),
        };

        let panel: Vec<PV> = PANEL_BITS
            .iter()
            .enumerate()
            .map(|(i, (bit, label))| PV {
                id: ID_PANEL_BASE - i as i32,
                label: ss(*label),
                kind: 1,
                widget: 1,
                value: if st.is_some_and(|s| s & bit != 0) {
                    1.0
                } else {
                    0.0
                },
                text: ss(""),
                enabled: self.live() && !self.effective_read_only() && st.is_some(),
                known: st.is_some(),
                ..Default::default()
            })
            .collect();
        sync(&self.m.panel_toggles, panel);

        let ip = gi(&model::IP);
        let mask = gi(&model::SUBNET);
        let net_text = match (ip, mask) {
            (Some(0), Some(0)) => "Current: DHCP".to_string(),
            (Some(i), Some(m)) => format!("Current: {} / {}", params::ipv4(i), params::ipv4(m)),
            _ => "Current: —".into(),
        };
        let push = (ip.unwrap_or(-1), mask.unwrap_or(-1));
        let push_net = push != self.net_pushed && ip.is_some();
        if push_net {
            self.net_pushed = push;
        }
        let name_pv = self.pv(Self::gk(&model::UNIT_NAME), Some("Unit name"));
        let sd_pv = self.pv(Self::gk(&model::STANDBY_DELAY), Some("Auto standby"));
        self.ui(|u| {
            u.set_user_level(ss(&lt));
            u.set_unit_name_pv(name_pv);
            u.set_standby_delay_pv(sd_pv);
            u.set_net_text(ss(&net_text));
            if push_net {
                let (i, m) = (ip.unwrap_or(0), mask.unwrap_or(0));
                u.set_net_dhcp(i == 0 && m == 0);
                u.set_net_ip(ss(if i == 0 {
                    String::new()
                } else {
                    params::ipv4(i).to_string()
                }));
                u.set_net_mask(ss(if m == 0 {
                    "255.255.255.0".to_string()
                } else {
                    params::ipv4(m).to_string()
                }));
            }
        });
    }

    // ---- writes ---------------------------------------------------------------

    /// Write a value, at most once per [`WRITE_EVERY`] per key: a drag
    /// updates the screen at once, the unit gets the newest value every
    /// 50 ms and always the final one (flushed from `tick`).
    fn write(&mut self, key: Key, value: Value, linked: bool) -> bool {
        let now = Instant::now();
        if self
            .sent_at
            .get(&key)
            .is_some_and(|t| now.duration_since(*t) < WRITE_EVERY)
        {
            self.values.insert(key, value.clone());
            self.held.insert(key, (value, linked));
            self.dirty = true;
            return true;
        }
        self.held.remove(&key);
        self.sent_at.insert(key, now);
        self.send_write(key, value, linked)
    }

    /// Send held drag values whose throttle window has passed.
    fn flush_held(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let now = Instant::now();
        let due: Vec<Key> = self
            .held
            .keys()
            .filter(|k| {
                self.sent_at
                    .get(k)
                    .is_none_or(|t| now.duration_since(*t) >= WRITE_EVERY)
            })
            .copied()
            .collect();
        for k in due {
            if let Some((v, linked)) = self.held.remove(&k) {
                self.sent_at.insert(k, now);
                self.send_write(k, v, linked);
            }
        }
    }

    /// Queue a validated write. `linked` mirrors it to a linked partner.
    fn send_write(&mut self, key: Key, value: Value, linked: bool) -> bool {
        if self.file_target() {
            return self.draft_edit(key, value);
        }
        let Some(h) = self.handle.clone() else {
            return false;
        };
        if self.effective_read_only() {
            self.toast("Read-only mode: nothing was written.", true);
            return false;
        }
        let r = if linked {
            h.set_linked(key, value.clone())
        } else {
            h.set(key, value.clone())
        };
        match r {
            Ok(()) => {
                self.mirror_to_draft(key, &value);
                self.remember_align(key, &value);
                self.values.insert(key, value.clone());
                if linked
                    && key.struct_id != StructId::MUTE
                    && self.int(&Self::link_key(key.channel)) == Some(1)
                {
                    let pk = Key {
                        channel: key.channel ^ 1,
                        ..key
                    };
                    if self.reg.def(&pk).is_some() && Self::mirrors(&key) {
                        self.values.insert(pk, value);
                    }
                }
                self.dirty = true;
                true
            }
            Err(e) => {
                let d = self.describe(&key);
                self.toast(format!("{d}: {e}"), true);
                false
            }
        }
    }

    /// Whether a key is mirrored to the linked partner (vendor U15 rules).
    fn mirrors(k: &Key) -> bool {
        !matches!(
            k.struct_id,
            StructId::LINK
                | StructId::CHANNEL
                | StructId::GLOBAL
                | StructId::PRESET_GLOBAL
                | StructId::MIXER
                | StructId::COMMAND
                | StructId::MUTE
                | StructId::UI_CONTROL
        )
    }

    /// A user edit of a key: validation, link mirroring and the vendor's
    /// coupled writes.
    fn edit(&mut self, key: Key, raw: i64) {
        let Some(def) = self.reg.def(&key) else {
            return;
        };
        if !self.can_edit(&key, def) {
            return;
        }
        if key.struct_id == StructId::LINK {
            self.link_flow(key, raw != 0);
            return;
        }
        // Editing a band in the table selects it (graph handle follows).
        if key.struct_id == StructId::PEQ
            && key.index < Model::BLC_PEQ_BASE
            && key.channel == self.channel_at(self.sel_ch)
        {
            self.sel_band = key.index as usize;
        }
        if self.int(&key) == Some(raw) {
            return;
        }
        if !self.write(key, Value::Int(raw), true) {
            return;
        }
        let ch = key.channel;
        if key.struct_id == StructId::PEQ && key.index < Model::BLC_PEQ_BASE {
            let kind = self.raw_or_default(&Self::ck(&model::PEQ_TYPE, ch, key.index)) as u8;
            if key.member_id == MemberId::GAIN && curves::type_has_gain(kind) {
                let on = Self::ck(&model::PEQ_ON, ch, key.index);
                let want = i64::from(raw != 0);
                if self.int(&on) != Some(want) {
                    self.write(on, Value::Int(want), true);
                }
            }
            if key.member_id == MemberId::TYPE
                && matches!(raw as u8, filter::LOW_SHELF | filter::HIGH_SHELF)
            {
                let q = Self::ck(&model::PEQ_Q, ch, key.index);
                if self.raw_or_default(&q) < 30 {
                    self.write(q, Value::Int(30), true);
                }
            }
        }
        if key.member_id == MemberId::FREQ && matches!(key.struct_id, StructId::HPF | StructId::LPF)
        {
            // Vendor: ON follows whether the frequency is inside its range.
            let (min, max) = match def.kind {
                Kind::Number { min, max, .. } => (min, max),
                _ => (0, 0),
            };
            let on_def = if key.struct_id == StructId::HPF {
                &model::HPF_ON
            } else {
                &model::LPF_ON
            };
            let on = Self::ck(on_def, ch, 0);
            let want = i64::from(raw > min && raw < max);
            if self.int(&on) != Some(want) {
                self.write(on, Value::Int(want), true);
            }
        }
        // The input EQ is the target curve: the same on every input.
        if key.struct_id == StructId::PEQ && key.index < Model::BLC_PEQ_BASE && ch < OUTPUT_BASE {
            self.mirror_input_band(ch, key.index);
            self.refresh_curves();
        }
    }

    /// Copy input `ch`'s PEQ band `b` onto every other input.
    fn mirror_input_band(&mut self, ch: u8, b: u8) {
        let defs = [
            &model::PEQ_TYPE,
            &model::PEQ_FREQ,
            &model::PEQ_Q,
            &model::PEQ_GAIN,
            &model::PEQ_ON,
        ];
        for other in 0..self.model().inputs {
            if other == ch {
                continue;
            }
            for d in defs {
                let (src, dst) = (Self::ck(d, ch, b), Self::ck(d, other, b));
                if let Some(v) = self.values.get(&src).cloned()
                    && self.values.get(&dst) != Some(&v)
                {
                    self.write(dst, v, false);
                }
            }
        }
    }

    fn set_amp_gain(&mut self, g: f64) {
        self.unit_cfg.amp_gain_db =
            ((g * 10.0).round() / 10.0).clamp(AMP_GAIN_RANGE.0, AMP_GAIN_RANGE.1);
        self.save_unit_cfg();
    }

    fn save_unit_cfg(&mut self) {
        self.cfg
            .units
            .insert(self.unit_key.clone(), self.unit_cfg.clone());
        if let Err(e) = self.cfg.save() {
            self.toast(
                format!("Cannot save settings to {}: {e}", config::path().display()),
                true,
            );
        }
        self.dirty = true;
    }

    fn set_frac(&mut self, id: i32, f: f32, fine: bool) {
        if id == ID_AMP_GAIN {
            let _ = fine;
            self.set_amp_gain(
                AMP_GAIN_RANGE.0 + f64::from(f) * (AMP_GAIN_RANGE.1 - AMP_GAIN_RANGE.0),
            );
            return;
        }
        let Some(key) = params::decode(id) else {
            return;
        };
        let Some(def) = self.reg.def(&key) else {
            return;
        };
        self.edit(key, params::raw_of_frac_res(def, f64::from(f), fine));
    }

    /// Double-click reset of gains to 0 dB.
    fn reset(&mut self, id: i32) {
        let Some(key) = params::decode(id) else {
            return;
        };
        let Some(def) = self.reg.def(&key) else {
            return;
        };
        if let Kind::Number { min, max, .. } = def.kind
            && min <= 0
            && max >= 0
        {
            self.edit(key, 0);
        }
    }

    fn nudge(&mut self, id: i32, dir: i32) {
        if id == ID_AMP_GAIN {
            let g = self.unit_cfg.amp_gain_db + if dir > 0 { 0.1 } else { -0.1 };
            self.set_amp_gain(g);
            return;
        }
        let Some(key) = params::decode(id) else {
            return;
        };
        let Some(def) = self.reg.def(&key) else {
            return;
        };
        let Some(cur) = self.int(&key) else { return };
        self.edit(key, params::nudge(def, cur, dir));
    }

    fn toggle(&mut self, id: i32) {
        if id <= ID_SOLO_BASE && id > ID_SOLO_BASE - 256 {
            self.toggle_solo((ID_SOLO_BASE - id) as u8);
            return;
        }
        if id <= ID_PANEL_BASE && id > ID_PANEL_BASE - PANEL_BITS.len() as i32 {
            self.panel_toggle((ID_PANEL_BASE - id) as usize);
            return;
        }
        let Some(key) = params::decode(id) else {
            return;
        };
        let Some(cur) = self.int(&key) else { return };
        if key.struct_id == StructId::MIXER {
            if cur > -4800 {
                self.last_mix.insert(key, cur);
                self.edit(key, -4800);
            } else {
                let g = self.last_mix.get(&key).copied().unwrap_or(0);
                self.edit(key, g);
            }
        } else {
            self.edit(key, i64::from(cur == 0));
        }
    }

    fn choose(&mut self, id: i32, idx: i32) {
        if id == ID_STARTUP {
            let Some(cur) = self.startup_raw() else {
                return;
            };
            let slot = if idx == 0 {
                STARTUP_LAST
            } else {
                i64::from(idx)
            };
            let raw = (cur & !0xff) | slot;
            if raw != cur {
                self.write(Self::gk(&model::STARTUP_PRESET), Value::Int(raw), false);
            }
            return;
        }
        if id == ID_COPY {
            self.copy_channel_ask(idx);
            return;
        }
        if id == ID_COPY_SLOT {
            let max = i32::from(self.slot_sel_names.len().max(1) as u8);
            self.copy_to_slot((idx + 1).clamp(1, max) as u8);
            return;
        }
        if id == ID_SLOT {
            let max = i32::from(self.slot_sel_names.len().max(1) as u8);
            self.select_slot((idx + 1).clamp(1, max) as u8);
            return;
        }
        if id == ID_PRESET_SEL {
            self.preset_sel = (idx + 1).clamp(1, i32::from(self.model().presets)) as u8;
            self.dirty = true;
            return;
        }
        if id == ID_STORE_SLOT {
            self.store_slot = (idx + 1).clamp(1, i32::from(self.model().presets)) as u8;
            let slot = self.preset_slot_name(self.store_slot);
            if !Self::slot_empty(&slot) {
                self.ui(|u| u.set_store_name(ss(&slot)));
            }
            self.dirty = true;
            self.refresh_presets();
            return;
        }
        if id == ID_SYNC_SLOT {
            self.sync_slot = (idx + 1).clamp(1, i32::from(self.model().presets)) as u8;
            let name = self.preset_slot_name(self.sync_slot);
            if !Self::slot_empty(&name) {
                self.ui(|u| u.set_sync_name(ss(&name)));
            }
            self.dirty = true;
            return;
        }
        if id == ID_OPEN_PRESET {
            match self.picker.get(idx.max(0) as usize).cloned() {
                Some(Some(p)) => self.open_preset_path(p),
                Some(None) => self.open_preset_dialog(),
                None => {}
            }
            return;
        }
        if id == ID_NEW_MODEL {
            if let Some(m) = self.new_models.get(idx.max(0) as usize).copied() {
                self.discard_guard("Start a new preset?", move |a| a.new_preset_for(m));
            }
            return;
        }
        if id == ID_LOAD_FILE {
            if let Some(p) = self.backup_files.get(idx.max(0) as usize).cloned() {
                self.load_setup_path(p);
            }
            return;
        }
        if id <= ID_LOAD_BASE && id > ID_LOAD_BASE - 4 {
            let out = (ID_LOAD_BASE - id) as usize;
            if let Some(&ohms) = config::LOADS.get(idx.max(0) as usize) {
                while self.unit_cfg.loads.len() <= out {
                    self.unit_cfg.loads.push(config::DEFAULT_LOAD_OHMS);
                }
                self.unit_cfg.loads[out] = ohms;
                self.save_unit_cfg();
            }
            return;
        }
        let Some(key) = params::decode(id) else {
            return;
        };
        let Some(def) = self.reg.def(&key) else {
            return;
        };
        if let Kind::Number {
            unit: Unit::Ratio, ..
        } = def.kind
        {
            match RATIOS.get(idx.max(0) as usize) {
                Some(r) => self.edit(key, (r * 10.0).round() as i64),
                None => {
                    let cur = self
                        .int(&key)
                        .map(|r| params::display(def, &key, r))
                        .unwrap_or_default();
                    self.ui(|u| {
                        u.set_entry_id(id);
                        u.set_entry_title(ss("Ratio (1.2 to 25)"));
                        u.set_entry_initial(ss(cur.trim_end_matches(":1")));
                        u.set_entry_hint(ss("e.g. 3.5"));
                        u.set_entry_password(false);
                        u.set_entry_open(true);
                    });
                }
            }
            return;
        }
        if let Some((v, _)) = params::options(def).get(idx.max(0) as usize) {
            self.edit(key, *v);
        }
    }

    fn entry_commit(&mut self, id: i32, s: String) {
        if id == ID_AMP_GAIN {
            match s
                .trim()
                .trim_end_matches("dB")
                .trim()
                .replace(',', ".")
                .parse::<f64>()
            {
                Ok(g) => self.set_amp_gain(g),
                Err(_) => self.toast(format!("Cannot read \"{s}\" as dB"), true),
            }
            return;
        }
        if id <= ID_STORE_BASE {
            self.store_named((ID_STORE_BASE - id) as u8, s);
            return;
        }
        if id == ID_NAME_NEW {
            self.save_new_file(s);
            return;
        }
        if id == ID_SAVE_AS {
            let name: String = s
                .trim()
                .chars()
                .map(|c| if c == '/' || c == '\\' { '_' } else { c })
                .collect();
            if name.is_empty() {
                self.toast("Enter a file name.", true);
                return;
            }
            let p = self.cfg.preset_dir().join(name);
            self.save_preset_to(p);
            return;
        }
        let Some(key) = params::decode(id) else {
            return;
        };
        let Some(def) = self.reg.def(&key) else {
            return;
        };
        match def.kind {
            Kind::Text(n) => {
                if !self.can_edit(&key, def) {
                    return;
                }
                let t: String = s
                    .trim()
                    .chars()
                    .filter(|c| c.is_ascii() && !c.is_ascii_control())
                    .take(n)
                    .collect();
                if s.trim().chars().count() > n || t.chars().count() != s.trim().chars().count() {
                    self.toast(
                        format!("Names are limited to {n} plain ASCII characters; stored \"{t}\"."),
                        false,
                    );
                }
                if self.text(&key) != Some(t.as_str()) {
                    self.write(key, Value::Str(t), false);
                }
            }
            Kind::Number { .. } => match params::parse_entry(def, &s) {
                Ok(raw) => self.edit(key, raw),
                Err(e) => self.toast(e, true),
            },
            _ => {}
        }
    }

    fn link_flow(&mut self, key: Key, on: bool) {
        let a = key.channel;
        let b = a + 1;
        if !on {
            self.write(key, Value::Int(0), false);
            return;
        }
        let (na, nb) = (ch_label(a), ch_label(b));
        let text = format!(
            "{nb} will get all processing settings of {na} (gain, EQ, crossover, dynamics, limiter, delay, polarity). From then on, edits on either channel apply to both. Names, routing and mute stay separate."
        );
        self.confirm(
            &format!("Link {na} + {nb}?"),
            &text,
            "Link and copy",
            false,
            move |app| {
                if app.write(key, Value::Int(1), false) {
                    let (n, skipped) = app.copy_params(a, b, true);
                    app.toast(
                        format!(
                            "Linked. Copied {n} settings from {na} to {nb}{}.",
                            skipped_note(skipped)
                        ),
                        false,
                    );
                }
            },
        );
    }

    /// Copy per-channel DSP settings. Link copies follow the mirror rules.
    fn copy_params(&mut self, src: u8, dst: u8, for_link: bool) -> (usize, usize) {
        let model = self.model();
        if !self.editable() {
            return (0, 0);
        }
        let (mut n, mut skipped) = (0, 0);
        for p in model.channel_params(src) {
            let s = p.key.struct_id;
            let copyable = matches!(
                s,
                StructId::GAIN
                    | StructId::DELAY
                    | StructId::LPF
                    | StructId::HPF
                    | StructId::PEQ
                    | StructId::LIMITER
                    | StructId::MUTE
                    | StructId::INVERT
                    | StructId::COMPRESSOR
                    | StructId::PRESET_GLOBAL
            );
            if !copyable || (for_link && !Self::mirrors(&p.key)) {
                continue;
            }
            let dk = Key {
                channel: dst,
                ..p.key
            };
            let Some(def) = self.reg.def(&dk) else {
                continue;
            };
            let Some(v) = self.values.get(&p.key).cloned() else {
                skipped += 1;
                continue;
            };
            if !self.can_edit(&dk, def) {
                skipped += 1;
                continue;
            }
            if self.values.get(&dk) == Some(&v) {
                continue;
            }
            if self.raw_set(dk, v) {
                n += 1;
            } else {
                skipped += 1;
            }
        }
        self.dirty = true;
        (n, skipped)
    }

    fn copy_channel_ask(&mut self, i: i32) {
        let src = self.channel_at(self.sel_ch);
        let Some(&dst) = self.copy_targets.get(i.max(0) as usize) else {
            return;
        };
        if !self.editable() {
            return;
        }
        let (ns, nd) = (ch_label(src), ch_label(dst));
        let extra = "";
        self.confirm(
            &format!("Copy {ns} to {nd}?"),
            &format!("All DSP settings of {nd} (gain, mute, polarity, delay, EQ, crossover, dynamics, limiter) are replaced by those of {ns}. Name, link and routing are kept.{extra}"),
            "Copy",
            true,
            move |app| {
                let (n, skipped) = app.copy_params(src, dst, false);
                app.toast(format!("Copied {n} settings from {ns} to {nd}{}.", skipped_note(skipped)), false);
            },
        );
    }

    /// One-click routing presets (0 mono sum, 1 stereo, 2 one-to-one, 3 clear).
    fn mixer_preset_ask(&mut self, which: i32) {
        if !self.editable() {
            return;
        }
        let model = self.model();
        let (title, text) = match which {
            0 => (
                "Mono sum?",
                "Every output gets In 1 + In 2 at -6 dB each; In 3/4 off.",
            ),
            1 => (
                "Stereo routing?",
                "In 1 → Out 1 and Out 3, In 2 → Out 2 and Out 4 at 0 dB; everything else off.",
            ),
            2 => ("1:1 routing?", "In n → Out n at 0 dB; everything else off."),
            _ => (
                "Clear routing?",
                "All crosspoints off: every output goes silent.",
            ),
        };
        let mut plan = Vec::new();
        for (o, out) in model.output_channels().enumerate() {
            for (i, inp) in model.input_channels().enumerate() {
                let g = match which {
                    0 if i < 2 => -600,
                    1 if i == o % 2 => 0,
                    2 if i == o => 0,
                    _ => -4800,
                };
                plan.push((Self::ck(&model::MIXER, out, inp), g));
            }
        }
        self.confirm(
            title,
            &format!(
                "{text} {}",
                if self.file_target() {
                    "Changes only the open preset file."
                } else {
                    "Applies to the unit immediately."
                }
            ),
            "Apply",
            true,
            move |app| {
                for (k, g) in plan {
                    if let Some(cur) = app.int(&k)
                        && cur > -4800
                    {
                        app.last_mix.insert(k, cur);
                    }
                    app.edit(k, g);
                }
            },
        );
    }

    fn panel_toggle(&mut self, i: usize) {
        let Some(h) = self.handle.clone() else { return };
        let Some(st) = self.status_bits() else { return };
        if self.effective_read_only() {
            return;
        }
        let (bit, label) = PANEL_BITS[i];
        let on = st & bit == 0;
        let (set, clear) = if on { (bit, 0) } else { (0, bit) };
        backend::spawn(
            async move { h.set_status_bits(set, clear).await },
            move |r| {
                with_app(|a| match r {
                    Ok(()) => a.toast(format!("{label}: {}", if on { "on" } else { "off" }), false),
                    Err(e) => a.toast(format!("{label}: {e}"), true),
                })
            },
        );
    }

    // ---- channel editor -------------------------------------------------------

    fn page_changed(&mut self, p: i32) {
        if p == 4 {
            self.ui(|u| u.set_page(0));
        }
        self.update_meter_want();
        if p == 3 {
            self.refresh_backups();
            self.refresh_library_files();
            self.reread_preset_names();
        }
        if p == 1 {
            self.reread_overview();
        }
        if p == 2 {
            self.reread_channel();
        }
        self.dirty = true;
    }

    /// Re-read the keys of the selected channel (they can change behind our
    /// back: front panel, other clients).
    fn reread_channel(&self) {
        if let Some(h) = &self.handle {
            let keys: Vec<Key> = self
                .model()
                .channel_params(self.channel_at(self.sel_ch))
                .iter()
                .map(|p| p.key)
                .collect();
            h.read(&keys);
        }
    }

    fn reread_overview(&self) {
        if let Some(h) = &self.handle {
            let model = self.model();
            let mut keys = Vec::new();
            for ch in model.channels() {
                for p in model.channel_params(ch) {
                    if matches!(
                        p.key.struct_id,
                        StructId::GAIN
                            | StructId::MUTE
                            | StructId::INVERT
                            | StructId::CHANNEL
                            | StructId::MIXER
                            | StructId::LINK
                            | StructId::GLOBAL
                    ) {
                        keys.push(p.key);
                    }
                }
            }
            keys.extend([
                Self::gk(&model::PRESET_NUMBER),
                Self::gk(&model::PRESET_NAME),
                Self::gk(&model::HW_STATUS),
            ]);
            h.read(&keys);
        }
    }

    fn select_channel(&mut self, i: i32) {
        self.sel_ch = (i.max(0) as usize).min(self.model().channels().count() - 1);
        self.reread_channel();
        self.drag = None;
        self.dirty = true;
    }

    fn select_band(&mut self, i: i32) {
        self.sel_band = i.max(0) as usize;
        self.dirty = true;
    }

    fn nearest_band(&self, x: f64, y: f64, w: f64, h: f64) -> Option<(usize, f64, f64)> {
        let ch = self.channel_at(self.sel_ch);
        let curve = self.channel_curve(ch);
        let mut best: Option<(usize, f64, f64, f64)> = None;
        for (i, b) in curve.bands.iter().enumerate() {
            let (bx, by) = self.band_pos(b);
            let d = (((bx - x) * w).powi(2) + ((by - y) * h).powi(2)).sqrt();
            // Prefer enabled bands and the selected one on ties.
            let d = d - if b.on { 2.0 } else { 0.0 } - if i == self.sel_band { 3.0 } else { 0.0 };
            if d < HANDLE_RADIUS_PX && best.is_none_or(|bb| d < bb.3) {
                best = Some((i, bx, by, d));
            }
        }
        best.map(|(i, bx, by, _)| (i, bx, by))
    }

    fn graph_press(&mut self, x: f32, y: f32, w: f32, h: f32) {
        let (x, y) = (f64::from(x), f64::from(y));
        match self.nearest_band(x, y, f64::from(w), f64::from(h)) {
            Some((i, bx, by)) => {
                self.sel_band = i;
                self.dirty = true;
                let fk = Self::ck(&model::PEQ_FREQ, self.channel_at(self.sel_ch), i as u8);
                if self.can_edit(&fk, &model::PEQ_FREQ) {
                    self.drag = Some((i, bx - x, by - y));
                } else {
                    self.drag = None;
                }
            }
            None => self.drag = None,
        }
    }

    fn graph_drag(&mut self, x: f32, y: f32) {
        let Some((b, ox, oy)) = self.drag else { return };
        let ch = self.channel_at(self.sel_ch);
        let bi = b as u8;
        let nx = f64::from(x) + ox;
        let ny = f64::from(y) + oy;
        let fk = Self::ck(&model::PEQ_FREQ, ch, bi);
        let freq = params::snap(&model::PEQ_FREQ, curves::frac_to_freq(nx));
        self.edit(fk, freq);
        let kind = self.raw_or_default(&Self::ck(&model::PEQ_TYPE, ch, bi)) as u8;
        if curves::type_has_gain(kind) {
            let db = self.view.frac_to_db(ny).clamp(-12.0, 12.0);
            let raw = ((db * 10.0).round() * 10.0) as i64;
            self.edit(Self::ck(&model::PEQ_GAIN, ch, bi), raw);
        }
    }

    /// Mouse wheel over the graph: changes Q only when the pointer is on a
    /// band handle. Returns false otherwise so the page scrolls instead.
    fn graph_wheel(&mut self, x: f32, y: f32, w: f32, h: f32, dir: i32) -> bool {
        let Some((b, _, _)) =
            self.nearest_band(f64::from(x), f64::from(y), f64::from(w), f64::from(h))
        else {
            return false;
        };
        self.sel_band = b;
        let ch = self.channel_at(self.sel_ch);
        let qk = Self::ck(&model::PEQ_Q, ch, b as u8);
        if let Some(cur) = self.int(&qk) {
            self.edit(qk, params::nudge(&model::PEQ_Q, cur, dir));
        }
        self.dirty = true;
        true
    }

    // ---- devices / connection -----------------------------------------------

    /// Probe only the remembered addresses (no sweep): run at startup so a
    /// unit seen before is listed without pressing Scan.
    pub fn check_known(&mut self) {
        let hosts = self.cfg.known_hosts();
        if hosts.is_empty() || self.handle.is_some() {
            return;
        }
        self.ui(|u| {
            u.set_scanning(true);
            u.set_scan_text(ss("Checking addresses where a unit was reachable before…"));
        });
        backend::spawn(
            async move { dspctl_client::discover(&hosts, Duration::from_millis(1500)).await },
            |r| with_app(|a| a.on_discovered(r)),
        );
    }

    fn discover(&mut self) {
        // Known addresses first (every address a unit was reachable at,
        // hosts the OS already talked to, the local simulator), then the
        // local network sweeps. Probes run in parallel, but order decides
        // who goes first.
        let mut hosts: Vec<SocketAddr> = self.cfg.known_hosts();
        hosts.extend(dspctl_client::neighbor_hosts());
        hosts.push(SocketAddr::from((Ipv4Addr::LOCALHOST, CONTROL_PORT)));
        let nets = dspctl_client::local_ipv4_subnets();
        for (ip, prefix) in &nets {
            hosts.extend(dspctl_client::subnet_hosts(&format!(
                "{ip}/{}",
                (*prefix).max(24)
            )));
        }
        let nets_txt = nets
            .iter()
            .map(|(ip, p)| format!("{ip}/{}", (*p).max(24)))
            .collect::<Vec<_>>()
            .join(", ");
        self.ui(|u| {
            u.set_scanning(true);
            u.set_scan_text(ss(format!(
                "Listening for announcements and probing {}…",
                if nets_txt.is_empty() {
                    "localhost".into()
                } else {
                    nets_txt
                }
            )));
        });
        backend::spawn(
            async move { dspctl_client::discover(&hosts, Duration::from_secs(5)).await },
            |r| with_app(|a| a.on_discovered(r)),
        );
    }

    fn on_discovered(&mut self, r: dspctl_client::Result<Vec<Discovered>>) {
        let (rows, text) = match r {
            Ok(list) => {
                let rows: Vec<UnitRow> = list
                    .iter()
                    .map(|d| {
                        let a = &d.announcement;
                        UnitRow {
                            title: ss(match d.model {
                                Some(m) => m.name.to_string(),
                                None => format!(
                                    "Unknown unit (skin {}.{}.{})",
                                    a.skin[0], a.skin[1], a.skin[2]
                                ),
                            }),
                            detail: ss(format!(
                                "{} · MAC {} · serial {}{}",
                                d.addr,
                                a.mac,
                                a.serial,
                                if d.model.is_none() {
                                    " · not supported by dspctl"
                                } else {
                                    ""
                                }
                            )),
                            addr: ss(d.addr.to_string()),
                            supported: d.model.is_some(),
                        }
                    })
                    .collect();
                let t = format!("{} unit(s) found.", rows.len());
                let mut changed = false;
                for d in &list {
                    changed |= self.cfg.remember(&d.addr.to_string());
                }
                if changed {
                    let _ = self.cfg.save();
                }
                self.discovered = list;
                (rows, t)
            }
            Err(e) => (Vec::new(), format!("Scan failed: {e}")),
        };
        sync(&self.m.discovered, rows);
        self.ui(|u| {
            u.set_scanning(false);
            u.set_scan_text(ss(&text));
        });
    }

    fn connect_row(&mut self, i: i32) {
        if let Some(d) = self.discovered.get(i.max(0) as usize).cloned() {
            self.connect_to(d.addr.to_string(), Some(d.announcement));
        }
    }

    pub fn connect_str(&mut self, s: String) {
        let s = s.trim().to_string();
        if s.is_empty() {
            self.toast("Enter an IP address first.", true);
            return;
        }
        self.connect_to(s, None);
    }

    fn connect_to(&mut self, s: String, ann: Option<Announcement>) {
        self.disconnect(false);
        let opts = ConnectOptions {
            read_only: self.read_only,
            ..Default::default()
        };
        let show = s.clone();
        self.ui(|u| {
            u.set_connect_error(ss(""));
            u.set_conn_text(ss(format!("Connecting to {show}…")));
            u.set_conn_level(1);
        });
        backend::spawn(
            async move {
                let addr = resolve(&s).await?;
                dspctl_client::connect(addr, ann, opts).await.map_err(|e| match e {
                    dspctl_client::Error::Unsupported(skin) => format!(
                        "Unsupported unit (skin {skin}). dspctl supports the ALLDSP SBD44 + D4 (Sinbosen D4-3500) only. Nothing was written."
                    ),
                    e => format!("Cannot connect to {addr}: {e}"),
                })
            },
            |r| with_app(|a| a.on_connected(r)),
        );
    }

    fn on_connected(&mut self, r: Result<UnitHandle, String>) {
        match r {
            Ok(h) => {
                let same_unit = self
                    .target
                    .as_ref()
                    .and_then(|t| t.1.as_ref())
                    .is_some_and(|a| a.mac == h.announcement().mac);
                if !same_unit {
                    if self.file_target() {
                        self.unit_values.clear();
                    } else {
                        self.values.clear();
                    }
                    self.meters = Meters::default();
                }
                self.sess += 1;
                {
                    let mut ib = lock(&self.inbox);
                    *ib = Inbox {
                        sess: self.sess,
                        ..Default::default()
                    };
                }
                let addr = h.addr().to_string();
                let mut changed = self.cfg.remember(&addr);
                if self.cfg.last_address.as_deref() != Some(addr.as_str()) {
                    self.cfg.last_address = Some(addr.clone());
                    changed = true;
                }
                if changed {
                    let _ = self.cfg.save();
                }
                self.ui(|u| u.set_last_address(ss(addr.trim_end_matches(":50675"))));
                let model = h.model();
                if !self.file_target() {
                    self.set_model(model);
                }
                backend::spawn_pump(&h, self.inbox.clone(), self.sess, move |k| {
                    match model.param(k) {
                        Some(p) => format!("{} {}", ch_label(k.channel), p.def.label),
                        None => k.to_string(),
                    }
                });
                self.conn = h.connection_state();
                self.syncing = true;
                // With a preset file open nothing is read into the editor:
                // the sync check reads the unit (and backs it up) itself.
                let file = self.file_target();
                if !file {
                    h.read_all(true);
                }
                if h.is_read_only() && !self.read_only {
                    self.toast("The unit did not report its model firmware: connected read-only for safety.", true);
                } else {
                    self.toast(
                        format!("Connected to {}. Reading settings…", h.addr()),
                        false,
                    );
                }
                self.unit_key = h.announcement().mac.clone();
                self.unit_cfg = self.cfg.unit(&self.unit_key);
                self.target = Some((h.addr(), Some(h.announcement().clone())));
                self.handle = Some(h);
                let page = self.ui(|u| u.get_page()).unwrap_or(0);
                if page == 0 {
                    self.ui(|u| u.set_page(1));
                }
                self.update_meter_want();
                self.library_on_sync = true;
                self.ui(|u| u.set_connect_error(ss("")));
                self.dirty = true;
            }
            Err(e) => {
                self.ui(|u| u.set_connect_error(ss(&e)));
                self.toast(e, true);
                self.dirty = true;
            }
        }
    }

    fn disconnect(&mut self, user: bool) {
        self.stop_solo(true);
        self.solo = None;
        self.adopt_slot = None;
        self.connect_syncing = false;
        self.going_live = false;
        self.store_after_live = None;
        // A file associated with the unit stays open: edits go to it again.
        if self.handle.is_some() && self.draft.is_some() && !self.edit_file {
            self.set_file_target(true);
        }
        self.close_sync_dialog();
        if let Some(h) = self.handle.take() {
            backend::spawn(async move { h.close().await }, |_| {});
            if user {
                self.toast("Disconnected.", false);
                self.ui(|u| u.set_page(0));
            }
        }
        self.sess += 1;
        lock(&self.inbox).sess = self.sess;
        self.conn = ConnectionState::Closed;
        self.syncing = false;
        self.drag = None;
        self.dirty = true;
    }

    fn reconnect(&mut self) {
        if self.handle.is_none() {
            return;
        }
        if let Some((addr, ann)) = self.target.clone() {
            self.connect_to(addr.to_string(), ann);
        }
    }

    // ---- presets ------------------------------------------------------------

    fn recall_ask(&mut self, n: i32) {
        let Some(h) = self.handle.clone() else { return };
        let n = n.clamp(1, 255) as u8;
        let name = self.preset_slot_name(n);
        if Self::slot_empty(&name) {
            self.toast(format!("Preset {n} is empty."), true);
            return;
        }
        self.confirm(
            &format!("Recall preset {n} \"{name}\"?"),
            "All settings on the unit are replaced by this preset immediately. Unsaved changes are lost.",
            "Recall",
            true,
            move |app| {
                app.toast(format!("Recalling preset {n}…"), false);
                app.syncing = true;
                backend::spawn(async move { dspctl_client::sync::load_checked(&h, n).await }, move |r| {
                    with_app(|a| match r {
                        Ok(()) => {
                            a.reread_preset_names();
                            a.toast(format!("Preset {n} \"{name}\" recalled. Reading settings…"), false)
                        }
                        Err(e) => a.toast(format!("Recall failed: {e}"), true),
                    })
                });
            },
        );
    }

    /// Store dialog: slot (default: current preset) and name.
    fn store_dialog(&mut self) {
        let cur = self
            .int(&Self::gk(&model::PRESET_NUMBER))
            .unwrap_or(i64::from(self.preset_sel));
        let n = cur.clamp(1, i64::from(self.model().presets)) as u8;
        self.store_dialog_for(n);
    }

    fn store_dialog_for(&mut self, n: u8) {
        if self.handle.is_none() || self.effective_read_only() {
            return;
        }
        self.store_slot = n;
        let slot = self.preset_slot_name(n);
        let name = if Self::slot_empty(&slot) {
            self.text(&Self::gk(&model::PRESET_NAME))
                .unwrap_or("")
                .trim()
                .to_string()
        } else {
            slot
        };
        self.dirty = true;
        self.refresh_presets();
        self.ui(|u| {
            u.set_store_name(ss(&name));
            u.set_store_open(true);
        });
    }

    fn store_named(&mut self, n: u8, name: String) {
        let level = self
            .int(&Self::gk(&model::CURRENT_USER))
            .unwrap_or(i64::from(user::LOCKED));
        if n <= self.readonly_presets() && level > i64::from(user::DEVELOPER) {
            self.toast(
                format!("Preset {n} is read-only at the current user level."),
                true,
            );
            return;
        }
        let Some(h) = self.handle.clone() else { return };
        let name: String = name
            .trim()
            .chars()
            .filter(|c| c.is_ascii() && !c.is_ascii_control())
            .take(16)
            .collect();
        if name.is_empty() {
            self.toast("A preset needs a name.", true);
            return;
        }
        let old = self.preset_slot_name(n);
        let go = move |app: &mut App| {
            app.toast(format!("Storing preset {n}…"), false);
            let nm = name.clone();
            backend::spawn(
                async move { h.store_preset(n, Some(&nm)).await },
                move |r| {
                    with_app(|a| match r {
                        Ok(()) => {
                            a.reread_preset_names();
                            a.toast(format!("Stored to preset {n} \"{name}\"."), false)
                        }
                        Err(e) => a.toast(format!("Store failed: {e}"), true),
                    })
                },
            );
        };
        if Self::slot_empty(&old) {
            go(self);
        } else {
            self.confirm(
                &format!("Overwrite preset {n} \"{old}\"?"),
                "The stored preset in this slot is replaced by the current settings.",
                "Overwrite",
                true,
                go,
            );
        }
    }

    // ---- backup ---------------------------------------------------------------

    /// Slot names can change behind our back (front panel, other clients).
    fn reread_preset_names(&self) {
        if let Some(h) = &self.handle {
            let mut keys = self.model().preset_name_keys();
            keys.push(Self::gk(&model::PRESET_NUMBER));
            keys.push(Self::gk(&model::PRESET_NAME));
            keys.push(Self::gk(&model::STARTUP_PRESET));
            h.read(&keys);
        }
    }

    fn refresh_backups(&mut self) {
        self.backup_files = backup::list(&self.backup_dir);
        sync(
            &self.m.backup_files,
            self.backup_files
                .iter()
                .map(|p| {
                    ss(p.file_name()
                        .map(|f| f.to_string_lossy().to_string())
                        .unwrap_or_default())
                })
                .collect(),
        );
    }

    fn unit_name_or(&self, dflt: &str) -> String {
        let n = self
            .text(&Self::gk(&model::UNIT_NAME))
            .unwrap_or("")
            .trim()
            .to_string();
        if n.is_empty() { dflt.to_string() } else { n }
    }

    /// Save to file: native dialog on desktop, app-data folder on phones
    /// (or with DSPCTL_NO_NATIVE_DIALOG set).
    fn save_file(&mut self) {
        if self.handle.is_none() {
            return;
        }
        let unit = self.unit_name_or("unit");
        let fname = backup::file_name(&unit);
        if let Some(dialog) = native_dialog() {
            let dir = self.backup_dir.clone();
            let _ = std::fs::create_dir_all(&dir);
            backend::spawn(
                async move {
                    dialog
                        .set_directory(&dir)
                        .set_file_name(&fname)
                        .add_filter("dspctl setup", &["toml"])
                        .save_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                |p| {
                    with_app(|a| match p {
                        Some(p) => a.write_setup(p),
                        None => a.toast("No file chosen; nothing saved.", false),
                    })
                },
            );
        } else {
            let p = self.backup_dir.join(fname);
            self.write_setup(p);
        }
    }

    fn write_setup(&mut self, path: PathBuf) {
        let path = if path.extension().is_none() {
            path.with_extension(backup::EXT)
        } else {
            path
        };
        let unit = self.unit_name_or("unit");
        let (text, n) = backup::export(self.model(), &self.values, &unit);
        let total = dspctl_proto::setup::paths(self.model()).len();
        let res = path
            .parent()
            .map(std::fs::create_dir_all)
            .unwrap_or(Ok(()))
            .and_then(|_| std::fs::write(&path, text));
        match res {
            Ok(()) => {
                let missing = total.saturating_sub(n);
                let warn = if missing > 0 {
                    format!(" {missing} values were not read yet and are missing.")
                } else {
                    String::new()
                };
                self.toast(
                    format!("Saved {n} values to {}.{warn}", path.display()),
                    missing > 0,
                );
            }
            Err(e) => self.toast(format!("Cannot save {}: {e}", path.display()), true),
        }
        self.refresh_backups();
    }

    /// Load from file: native dialog on desktop, list of the app-data
    /// folder on phones.
    fn load_file(&mut self) {
        if self.handle.is_none() {
            return;
        }
        if let Some(dialog) = native_dialog() {
            let dir = self.backup_dir.clone();
            backend::spawn(
                async move {
                    dialog
                        .set_directory(&dir)
                        .add_filter("dspctl setup", &["toml"])
                        .pick_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                |p| {
                    with_app(|a| {
                        if let Some(p) = p {
                            a.load_setup_path(p)
                        }
                    })
                },
            );
            return;
        }
        self.refresh_backups();
        if self.backup_files.is_empty() {
            self.toast(
                format!("No setup files in {}.", self.backup_dir.display()),
                true,
            );
            return;
        }
        let names: Vec<SharedString> = self
            .backup_files
            .iter()
            .map(|p| {
                ss(p.file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default())
            })
            .collect();
        self.ui(|u| {
            u.set_pick_id(ID_LOAD_FILE);
            u.set_pick_title(ss("Load setup file"));
            u.set_pick_options(ModelRc::new(VecModel::from(names)));
            u.set_pick_current(-1.0);
            u.set_pick_open(true);
        });
    }

    fn load_setup_path(&mut self, path: PathBuf) {
        use dspctl_proto::setup::Setup;
        let fname = path
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_default();
        let setup = match std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|t| Setup::from_toml(&t))
        {
            Ok(s) => s,
            Err(e) => {
                self.toast(format!("{fname}: {e}"), true);
                return;
            }
        };
        let (writes, issues) = setup.resolve(self.model());
        let (blocking, warnings): (Vec<_>, Vec<_>) =
            issues.iter().partition(|i| backup::is_blocking(i));
        if !blocking.is_empty() {
            let mut text = format!("\"{fname}\" does not match this unit. Nothing was written.\n");
            for i in blocking.iter().take(8) {
                text.push_str(&format!("\n• {i}"));
            }
            if blocking.len() > 8 {
                text.push_str(&format!("\n… and {} more", blocking.len() - 8));
            }
            self.confirm("Cannot apply setup", &text, "Close", false, |_| {});
            return;
        }
        let Some(h) = self.handle.clone() else { return };
        let warnings: Vec<dspctl_proto::setup::Issue> = warnings.into_iter().cloned().collect();
        let name = setup.name.clone();
        if setup.partial {
            self.load_setup_compare(fname, name, writes, warnings);
            return;
        }
        // Complete setup: unlisted parameters go back to this unit's own
        // defaults, learned from the unit once per model and firmware.
        let dir = dspctl_client::defaults::cache_dir();
        backend::spawn(
            async move { dspctl_client::defaults::cached(&h, &dir).await },
            move |r| {
                with_app(|a| {
                    a.tick();
                    match r {
                        Ok(Some(d)) => {
                            let mut writes = writes;
                            setup.fill_defaults(a.model(), &d, &mut writes);
                            a.load_setup_compare(fname, name, writes, warnings);
                        }
                        Ok(None) => {
                            let text = format!(
                                "\"{fname}\" is a complete setup: everything it does not list goes back to \
                                 this unit's own defaults, which are not known yet.\n\nLearning them loads the \
                                 unit's empty preset once, so the sound changes until the setup is applied. \
                                 They are then saved for this model and firmware."
                            );
                            a.confirm(
                                "Learn this unit's defaults?",
                                &text,
                                "Learn",
                                true,
                                move |app| app.learn_defaults_then_load(path),
                            );
                        }
                        Err(e) => {
                            a.toast(format!("Could not check the unit's defaults: {e}"), true)
                        }
                    }
                })
            },
        );
    }

    fn learn_defaults_then_load(&mut self, path: PathBuf) {
        let Some(h) = self.handle.clone() else { return };
        let dir = dspctl_client::defaults::cache_dir();
        self.toast(
            "Loading the unit's empty preset to learn its defaults…",
            false,
        );
        backend::spawn(
            async move { dspctl_client::defaults::learn(&h, &dir).await },
            move |r| {
                with_app(|a| {
                    a.tick();
                    match r {
                        Ok(_) => a.load_setup_path(path),
                        Err(e) => {
                            a.toast(format!("Learning the unit's defaults failed: {e}"), true)
                        }
                    }
                })
            },
        );
    }

    fn load_setup_compare(
        &mut self,
        fname: String,
        name: Option<String>,
        writes: Vec<dspctl_proto::setup::Write>,
        warnings: Vec<dspctl_proto::setup::Issue>,
    ) {
        // Values can have changed on the unit (front panel, other clients):
        // re-read everything the file touches before computing the diff.
        let Some(h) = self.handle.clone() else { return };
        let keys: Vec<Key> = writes.iter().map(|w| w.param.key).collect();
        self.toast("Reading the unit's current values to compare…", false);
        backend::spawn(async move { h.read_wait(&keys).await }, move |r| {
            with_app(|a| {
                a.tick();
                if let Err(e) = r {
                    a.toast(
                        format!(
                            "Could not read all current values ({e}); the comparison may be stale."
                        ),
                        true,
                    );
                }
                a.load_backup_confirm(fname, name, writes, warnings);
            })
        });
    }

    fn load_backup_confirm(
        &mut self,
        fname: String,
        name: Option<String>,
        writes: Vec<dspctl_proto::setup::Write>,
        warnings: Vec<dspctl_proto::setup::Issue>,
    ) {
        // Only values that differ from the unit.
        let resets = writes
            .iter()
            .filter(|w| w.default && self.values.get(&w.param.key) != Some(&w.value))
            .count();
        let mut apply = Vec::new();
        let mut changes = Vec::new();
        for w in writes {
            let k = w.param.key;
            if self.values.get(&k) == Some(&w.value) {
                continue;
            }
            let show = |v: Option<&Value>| match v {
                Some(Value::Int(r)) => params::display(w.param.def, &k, *r),
                Some(Value::Str(t)) => format!("\"{t}\""),
                None => "?".into(),
            };
            changes.push(format!(
                "{}: {} → {}{}",
                w.path,
                show(self.values.get(&k)),
                show(Some(&w.value)),
                if w.default { " (default)" } else { "" }
            ));
            apply.push((k, w.value));
        }
        let mut text = format!(
            "\"{fname}\"{}: {} value(s) differ from the unit and will be written immediately.{}",
            name.as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default(),
            apply.len(),
            match resets {
                0 => String::new(),
                n => format!(" {n} of them are not in the file and go back to their default."),
            }
        );
        for c in changes.iter().take(12) {
            text.push_str(&format!("\n• {c}"));
        }
        if changes.len() > 12 {
            text.push_str(&format!("\n… and {} more", changes.len() - 12));
        }
        if !warnings.is_empty() {
            text.push_str("\n\nWarnings:");
            for w in warnings.iter().take(6) {
                text.push_str(&format!("\n• {w}"));
            }
            if warnings.len() > 6 {
                text.push_str(&format!("\n… and {} more", warnings.len() - 6));
            }
        }
        if apply.is_empty() {
            self.confirm("Setup already matches", &text, "Close", false, |_| {});
            return;
        }
        self.confirm("Apply setup from file?", &text, "Apply", true, move |app| {
            let Some(h) = app.handle.clone() else { return };
            let (mut ok, mut failed) = (0, 0);
            for (k, v) in apply {
                match h.set(k, v.clone()) {
                    Ok(()) => {
                        app.values.insert(k, v);
                        ok += 1;
                    }
                    Err(_) => failed += 1,
                }
            }
            app.dirty = true;
            let msg = format!("Applied {ok} value(s){}.", if failed > 0 { format!(", {failed} refused by validation") } else { String::new() });
            match app.int(&Self::gk(&model::PRESET_NUMBER)) {
                Some(n) if (1..=i64::from(app.model().presets)).contains(&n) => {
                    let slot = app.preset_slot_name(n as u8);
                    app.confirm(
                        "Store to a preset slot?",
                        &format!("{msg} The setup is live but not stored: it is lost at power-off unless stored. Store it to the current slot {n} \"{slot}\" now? (Use Store on any other slot in the Slots tab to pick a different one.)"),
                        &format!("Store to {n}…"),
                        false,
                        move |app| {
                            app.store_slot = n as u8;
                            app.store_dialog_for(n as u8)
                        },
                    );
                }
                _ => app.toast(format!("{msg} Store it to a preset slot to keep it over a power cycle."), failed > 0),
            }
        });
    }

    // ---- device ---------------------------------------------------------------

    fn standby(&mut self, on: bool) {
        let Some(h) = self.handle.clone() else { return };
        let run = move |app: &mut App| {
            let hs = Self::gk(&model::HW_STATUS);
            backend::spawn(
                async move {
                    let r = h.command(if on { 4 } else { 5 }).await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    let _ = h.read_wait(&[hs]).await;
                    r
                },
                move |r| {
                    with_app(|a| match r {
                        Ok(()) => a.toast(
                            if on {
                                "Unit is going to standby."
                            } else {
                                "Unit is waking up."
                            },
                            false,
                        ),
                        Err(e) => a.toast(
                            format!("{}: {e}", if on { "Standby" } else { "Wake" }),
                            true,
                        ),
                    })
                },
            );
            app.dirty = true;
        };
        if on {
            self.confirm(
                "Put the unit in standby?",
                "All outputs go silent until you wake the unit.",
                "Standby",
                true,
                run,
            );
        } else {
            run(self);
        }
    }

    fn locate(&mut self) {
        let Some(h) = self.handle.clone() else { return };
        backend::spawn(async move { h.command(6).await }, |r| {
            with_app(|a| match r {
                Ok(()) => a.toast("Locate sent: the unit's display flashes.", false),
                Err(e) => a.toast(format!("Locate: {e}"), true),
            })
        });
    }

    fn login(&mut self, pw: String) {
        let Some(h) = self.handle.clone() else { return };
        if pw.is_empty() {
            self.toast("Enter a password.", true);
            return;
        }
        backend::spawn(async move { h.login(&pw).await }, |r| {
            with_app(|a| {
                a.tick();
                match r {
                    Ok(()) => {
                        let lvl = a
                            .int(&Self::gk(&model::CURRENT_USER))
                            .map(|l| user::name(l as u32))
                            .unwrap_or("unknown");
                        a.toast(
                            format!("Login sent. The unit reports user level: {lvl}."),
                            false,
                        );
                    }
                    Err(e) => a.toast(format!("Login failed: {e}"), true),
                }
            })
        });
    }

    fn network_ask(&mut self, ip: String, mask: String, dhcp: bool) {
        let Some(h) = self.handle.clone() else { return };
        let (ip_a, mask_a) = if dhcp {
            (Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED)
        } else {
            match (
                ip.trim().parse::<Ipv4Addr>(),
                mask.trim().parse::<Ipv4Addr>(),
            ) {
                (Ok(i), Ok(m)) => (i, m),
                _ => {
                    self.toast("Enter a valid IP address and subnet mask (e.g. 192.168.1.50 / 255.255.255.0).", true);
                    return;
                }
            }
        };
        let target = if dhcp {
            "DHCP (address assigned by your router)".to_string()
        } else {
            format!("{ip_a} / {mask_a}")
        };
        self.confirm(
            "Change the unit's network settings?",
            &format!("New setting: {target}. The unit moves to the new address and this connection drops. If the address is outside your network, you can only reach the unit again from a matching network."),
            "Apply",
            true,
            move |app| {
                app.toast("Applying network settings…", false);
                backend::spawn(async move { h.set_network(ip_a, mask_a).await }, move |r| {
                    with_app(|a| match r {
                        Ok(()) => a.toast(format!("Network settings applied ({target}). Reconnect at the new address."), false),
                        Err(e) => a.toast(format!("Network settings: {e}"), true),
                    })
                });
            },
        );
    }

    // ---- settings ---------------------------------------------------------------

    fn set_read_only(&mut self, on: bool) {
        self.read_only = on;
        self.dirty = true;
        if self.handle.is_some() {
            self.toast(
                if on {
                    "Read-only mode on. Reconnecting…"
                } else {
                    "Read-only mode off. Reconnecting…"
                },
                false,
            );
            self.reconnect();
        }
    }
}

// ---- preset files and sync ------------------------------------------------------

impl App {
    /// Edit of the open preset file (file target): validated, clamped and
    /// link-mirrored by the draft.
    fn draft_edit(&mut self, key: Key, value: Value) -> bool {
        let r = match self.draft.as_mut() {
            Some(d) => d.edit(key, value),
            None => return false,
        };
        match r {
            Ok(changed) => {
                for (k, v) in changed {
                    self.values.insert(k, v);
                }
                self.dirty = true;
                true
            }
            Err(e) => {
                self.toast(e, true);
                false
            }
        }
    }

    /// A confirmed live edit also changes the associated file (DSP values
    /// only; unit settings stay out of preset files).
    fn mirror_to_draft(&mut self, key: Key, value: &Value) {
        if let Some(d) = self.draft.as_mut()
            && d.path_of(&key).is_some_and(|p| !p.starts_with("unit."))
        {
            let _ = d.edit(key, value.clone());
        }
    }

    /// Set one value on the current target without the vendor's coupled
    /// writes (channel copies).
    fn raw_set(&mut self, k: Key, v: Value) -> bool {
        if self.file_target() {
            return match self.draft.as_mut().map(|d| d.edit(k, v)) {
                Some(Ok(changed)) => {
                    for (k, v) in changed {
                        self.values.insert(k, v);
                    }
                    true
                }
                _ => false,
            };
        }
        let Some(h) = self.handle.clone() else {
            return false;
        };
        match h.set(k, v.clone()) {
            Ok(()) => {
                self.mirror_to_draft(k, &v);
                self.values.insert(k, v);
                true
            }
            Err(_) => false,
        }
    }

    fn refresh_file(&mut self) {
        let (open, target, dirty, title, info) = match &self.draft {
            Some(d) => (
                true,
                self.file_target(),
                d.is_dirty(),
                d.title(),
                format!(
                    "{} ({}) · {} · {}{}",
                    d.model.name,
                    dspctl_proto::setup::skin_id(d.model),
                    if d.setup.partial {
                        "partial file: only the listed values are written"
                    } else {
                        "complete file: everything it does not list is the unit's own default"
                    },
                    d.path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "not saved yet".into()),
                    d.defaults_build
                        .map(|b| format!(" · defaults learned from firmware build {b}"))
                        .unwrap_or_default()
                ),
            ),
            None => (false, false, false, String::new(), String::new()),
        };
        let presets = self.model().presets;
        let slot = self.sync_slot.clamp(1, presets);
        let names = &self.slot_names;
        let slot_pv = PV {
            id: ID_SYNC_SLOT,
            label: ss("Slot"),
            kind: 2,
            widget: 2,
            value: f32::from(slot) - 1.0,
            text: ss(names
                .get(usize::from(slot) - 1)
                .cloned()
                .unwrap_or_else(|| format!("{slot}"))),
            options: self.slot_opts.clone(),
            enabled: !names.is_empty(),
            known: !names.is_empty(),
            ..Default::default()
        };
        let old = self.preset_slot_name(slot);
        let refusal =
            preset::slot_refusal(self.model(), |k| self.unit_vals().get(k).cloned(), slot);
        let slot_warn = match refusal {
            Some(r) => r,
            None if !Self::slot_empty(&old) => {
                format!("Slot {slot} \"{old}\" will be overwritten (you are asked to confirm).")
            }
            None => String::new(),
        };
        let fname = self
            .draft
            .as_ref()
            .map(|d| d.file_name())
            .unwrap_or_default();
        self.ui(|u| {
            u.set_file_name(ss(&fname));
            u.set_file_open(open);
            u.set_file_target(target);
            u.set_file_dirty(dirty);
            u.set_file_title(ss(&title));
            u.set_file_info(ss(&info));
            u.set_sync_slot_pv(slot_pv);
            u.set_sync_slot_warn(ss(&slot_warn));
        });
    }

    /// Device page for the open file: identity and the unit settings the
    /// file may carry; everything live is hidden.
    fn refresh_device_offline(&mut self) {
        let model = self.model();
        let mut info = vec![
            KV {
                k: ss("Model"),
                v: ss(model.name),
            },
            KV {
                k: ss("Skin"),
                v: ss(dspctl_proto::setup::skin_id(model)),
            },
        ];
        if let Some(d) = &self.draft {
            info.push(KV {
                k: ss("Preset file"),
                v: ss(d.file_name()),
            });
            if let Some(b) = d.defaults_build {
                info.push(KV {
                    k: ss("Defaults"),
                    v: ss(format!("learned from firmware build {b}")),
                });
            }
        }
        sync(&self.m.info, info);
        let name_pv = self.pv(Self::gk(&model::UNIT_NAME), Some("Unit name"));
        let sd_pv = self.pv(Self::gk(&model::STANDBY_DELAY), Some("Auto standby"));
        self.ui(|u| {
            u.set_unit_name_pv(name_pv);
            u.set_standby_delay_pv(sd_pv);
        });
    }

    /// Re-read the preset folder (files, models, slots) and the folder
    /// setting shown in Settings.
    fn refresh_library_files(&mut self) {
        let (dir, src) = self.cfg.preset_dir_source();
        self.library_files = library::scan(&dir);
        self.refresh_curves();
        let note = match src {
            config::PresetDirSource::Env => format!(
                "Set by the environment variable {} (e.g. the Nix option programs.dspctl.presetDir); change it there.",
                config::PRESET_DIR_ENV
            ),
            config::PresetDirSource::Settings => "Set here.".to_string(),
            config::PresetDirSource::Default => "Platform default.".to_string(),
        };
        let env = src == config::PresetDirSource::Env;
        self.ui(|u| {
            u.set_preset_dir(ss(dir.display().to_string()));
            u.set_preset_dir_note(ss(&note));
            u.set_preset_dir_env(env);
        });
        self.refresh_library();
        self.dirty = true;
    }

    /// Load: the preset folder's files (with model and slot), plus the
    /// system file dialog on desktop.
    fn open_preset(&mut self) {
        self.refresh_library_files();
        let mut picker: Vec<Option<PathBuf>> = Vec::new();
        let mut names: Vec<SharedString> = Vec::new();
        if native_dialog().is_some() {
            picker.push(None);
            names.push(ss("Browse… (file dialog)"));
        }
        for f in &self.library_files {
            picker.push(Some(f.path.clone()));
            names.push(ss(match (f.slot(), f.model, &f.error) {
                (_, _, Some(_)) => format!("{} · not usable", f.name),
                (Some(n), Some(m), None) => format!(
                    "{} · slot {n} · {}",
                    f.name,
                    dspctl_proto::setup::skin_id(m)
                ),
                (None, Some(m), None) => {
                    format!("{} · no slot · {}", f.name, dspctl_proto::setup::skin_id(m))
                }
                _ => f.name.clone(),
            }));
        }
        if picker.is_empty() {
            let dir = self.cfg.preset_dir();
            self.toast(format!("No preset files in {}.", dir.display()), true);
            return;
        }
        self.picker = picker;
        self.ui(|u| {
            u.set_pick_id(ID_OPEN_PRESET);
            u.set_pick_title(ss("Load preset"));
            u.set_pick_options(ModelRc::new(VecModel::from(names)));
            u.set_pick_current(-1.0);
            u.set_pick_open(true);
        });
    }

    fn open_preset_dialog(&mut self) {
        let dir = self.cfg.preset_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Some(dialog) = native_dialog() {
            backend::spawn(
                async move {
                    dialog
                        .set_directory(&dir)
                        .add_filter("dspctl preset", &["toml"])
                        .pick_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                |p| {
                    with_app(|a| {
                        if let Some(p) = p {
                            a.open_preset_path(p)
                        }
                    })
                },
            );
        }
    }

    fn open_preset_path(&mut self, p: PathBuf) {
        self.discard_guard("Open another preset file?", move |a| a.load_draft(p));
    }

    /// Run `then` now, or after confirming that unsaved file changes may go.
    fn discard_guard(&mut self, title: &str, then: impl FnOnce(&mut App) + 'static) {
        match &self.draft {
            Some(d) if d.is_dirty() => {
                let text = format!(
                    "\"{}\" has unsaved changes. They are lost if you continue.",
                    d.file_name()
                );
                self.confirm(title, &text, "Discard changes", true, then);
            }
            _ => then(self),
        }
    }

    fn load_draft(&mut self, p: PathBuf) {
        let fname = p
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_default();
        match Draft::open(&p, &defaults::cache_dir()) {
            Ok(d) => self.install_draft(d),
            Err(e) => self.confirm(
                "Cannot open preset file",
                &format!("\"{fname}\": {e}"),
                "Close",
                false,
                |_| {},
            ),
        }
    }

    fn install_draft(&mut self, d: Draft) {
        let issues = d.issues();
        let title = d.file_name();
        self.close_sync_dialog();
        self.draft = Some(d);
        self.set_file_target(true);
        let blocking = issues.iter().filter(|i| backup::is_blocking(i)).count();
        if blocking > 0 {
            self.toast(
                format!(
                    "Opened {title}, but it has {blocking} error(s) (e.g. {}). Editing works; Send and Save to slot are refused until they are fixed.",
                    issues.iter().find(|i| backup::is_blocking(i)).map(|i| i.to_string()).unwrap_or_default()
                ),
                true,
            );
        } else if self.handle.is_none() {
            self.toast(
                format!("Opened {title}. No unit connected: edits change only the file."),
                false,
            );
        }
        let page = self.ui(|u| u.get_page()).unwrap_or(0);
        if page == 0 || page == 3 {
            self.ui(|u| u.set_page(1));
        }
        self.go_live(false, None);
        self.refresh_library_files();
        self.dirty = true;
    }

    fn new_preset(&mut self) {
        let dir = defaults::cache_dir();
        let models: Vec<&'static Model> = match &self.handle {
            Some(h) => vec![h.model()],
            None => model::MODELS
                .iter()
                .copied()
                .filter(|m| defaults::cached_offline(&dir, m).is_some())
                .collect(),
        };
        match models.len() {
            0 => self.confirm(
                "No learned defaults",
                &format!(
                    "A new preset starts from a unit's own defaults, learned once while connected to it. None are cached in {}. Connect to the unit first.",
                    dir.display()
                ),
                "Close",
                false,
                |_| {},
            ),
            1 => {
                let m = models[0];
                self.discard_guard("Start a new preset?", move |a| a.new_preset_for(m));
            }
            _ => {
                let names: Vec<SharedString> = models
                    .iter()
                    .map(|m| ss(format!("{} ({})", m.name, dspctl_proto::setup::skin_id(m))))
                    .collect();
                self.new_models = models;
                self.ui(|u| {
                    u.set_pick_id(ID_NEW_MODEL);
                    u.set_pick_title(ss("New preset for model"));
                    u.set_pick_options(ModelRc::new(VecModel::from(names)));
                    u.set_pick_current(-1.0);
                    u.set_pick_open(true);
                });
            }
        }
    }

    fn new_preset_for(&mut self, m: &'static Model) {
        match Draft::new_from_defaults(m, &defaults::cache_dir()) {
            Ok(d) => self.install_draft(d),
            Err(e) => self.confirm(
                "Cannot start a preset",
                &e.to_string(),
                "Close",
                false,
                |_| {},
            ),
        }
    }

    fn save_preset(&mut self) {
        match self.draft.as_ref().map(|d| d.path.clone()) {
            Some(Some(p)) => self.save_preset_to(p),
            Some(None) => self.save_preset_as(),
            None => {}
        }
    }

    fn save_preset_as(&mut self) {
        let Some(d) = &self.draft else { return };
        let fname = match &d.path {
            Some(_) => d.file_name(),
            None => format!(
                "{}.toml",
                d.preset_name()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' {
                        c
                    } else {
                        '_'
                    })
                    .collect::<String>()
            ),
        };
        let dir = self.cfg.preset_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Some(dialog) = native_dialog() {
            backend::spawn(
                async move {
                    dialog
                        .set_directory(&dir)
                        .set_file_name(&fname)
                        .add_filter("dspctl preset", &["toml"])
                        .save_file()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                |p| {
                    with_app(|a| match p {
                        Some(p) => a.save_preset_to(p),
                        None => a.toast("No file chosen; nothing saved.", false),
                    })
                },
            );
        } else {
            self.ui(|u| {
                u.set_entry_id(ID_SAVE_AS);
                u.set_entry_title(ss("Save preset as"));
                u.set_entry_initial(ss(&fname));
                u.set_entry_hint(ss(format!("File name in {}", dir.display())));
                u.set_entry_password(false);
                u.set_entry_open(true);
            });
        }
    }

    fn save_preset_to(&mut self, path: PathBuf) {
        let path = if path.extension().is_none() {
            path.with_extension(backup::EXT)
        } else {
            path
        };
        let Some(d) = self.draft.as_mut() else { return };
        if let Err(e) = d.save_to(&path) {
            self.queued = None;
            self.toast(format!("Cannot save {}: {e}", path.display()), true);
            return;
        }
        self.refresh_library_files();
        if !self.after_save(&path) {
            self.run_queued();
        }
        self.dirty = true;
    }

    fn close_preset(&mut self) {
        self.discard_guard("Close the preset file?", |a| a.drop_draft());
    }

    fn drop_draft(&mut self) {
        if self.edit_file {
            self.set_file_target(false);
        }
        self.draft = None;
        self.edit_file = false;
        if self.handle.is_none() {
            self.values.clear();
        }
        self.close_sync_dialog();
        self.refresh_library_files();
        self.dirty = true;
    }

    // ---- sync with a connected unit ------------------------------------------

    /// Read the unit, back it up and show the comparison with the file.
    /// Writes nothing.
    fn start_prepare(&mut self) {
        let (Some(h), Some(d)) = (self.handle.clone(), self.draft.as_ref()) else {
            return;
        };
        let (setup, model) = (d.setup.clone(), d.model);
        let ro = self.read_only;
        let backups = self.backup_dir.clone();
        self.sync_check = None;
        let cur = self
            .unit_vals()
            .get(&Self::gk(&model::PRESET_NUMBER))
            .and_then(Value::as_int)
            .filter(|n| (1..=i64::from(self.model().presets)).contains(n));
        // The file's own slot first (disk and slot belong together).
        if let Some(n) = d.setup.slot.map(i64::from).or(cur) {
            self.sync_slot = n as u8;
        }
        let name = d.preset_name();
        self.ui(|u| {
            u.set_sync_title(ss("Reading the unit…"));
            u.set_sync_diff(ss(
                "Reading every value from the unit and writing an automatic backup. Nothing is written to the unit.",
            ));
            u.set_sync_refusal(ss(""));
            u.set_sync_startup_warn(ss(""));
            u.set_sync_can_send(false);
            u.set_sync_can_pull(false);
            u.set_sync_name(ss(&name));
            u.set_sync_busy(true);
            u.set_sync_open(true);
        });
        backend::spawn(
            preset::prepare(h, setup, model, defaults::cache_dir(), backups, ro),
            |r| {
                with_app(|a| {
                    a.tick();
                    a.on_prepared(r)
                })
            },
        );
    }

    fn on_prepared(&mut self, r: Result<preset::Prepared, String>) {
        match r {
            Ok(p) => {
                let target = if self.file_target() {
                    &mut self.unit_values
                } else {
                    &mut self.values
                };
                for (k, v) in p.unit_values {
                    target.insert(k, v);
                }
                self.refresh_backups();
                self.refresh_library();
                self.sync_check = Some(p.check);
                self.show_sync(Some(p.backup));
            }
            Err(e) => {
                self.ui(|u| {
                    u.set_sync_title(ss("Cannot compare with the unit"));
                    u.set_sync_diff(ss(&e));
                    u.set_sync_busy(false);
                });
            }
        }
        self.dirty = true;
    }

    fn show_sync(&mut self, backup: Option<PathBuf>) {
        let (Some(c), Some(d)) = (&self.sync_check, &self.draft) else {
            return;
        };
        let unit = self.handle.as_ref().map(|h| {
            let name = self
                .unit_vals()
                .get(&Self::gk(&model::UNIT_NAME))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unit".into());
            format!("{name} ({})", h.addr().ip())
        });
        let title = format!(
            "{} vs {}",
            d.file_name(),
            unit.unwrap_or_else(|| "unit".into())
        );
        let mut text = if c.plan.writes.is_empty() {
            String::new()
        } else if c.changes.is_empty() {
            format!(
                "The unit already matches the file ({} values compared).\n",
                c.plan.writes.len()
            )
        } else {
            format!(
                "{} of {} values differ. Unit value -> file value (what Send writes):\n{}",
                c.changes.len(),
                c.plan.writes.len(),
                c.diff_text(300)
            )
        };
        if !c.warnings.is_empty() {
            text.push_str("\nNotes:\n");
            for w in c.warnings.iter().take(10) {
                text.push_str(&format!("• {w}\n"));
            }
        }
        if let Some(raw) = c.startup_raw
            && let Some(slot) = dspctl_client::sync::startup_slot(raw)
        {
            text.push_str(&format!(
                "\nStartup preset: slot {slot}. A power cycle loads it, so a temporary Send is undone by a reboot.\n"
            ));
        }
        if let Some(b) = backup {
            text.push_str(&format!("\nThe unit was backed up to {}.", b.display()));
        }
        let startup_warn = if c.startup_last() {
            "The unit's startup preset is \"last setting\": a temporary Send survives a power cycle. Set the startup preset to the slot below so a reboot restores that slot.".to_string()
        } else {
            String::new()
        };
        let refusal = c.refusal.clone().unwrap_or_default();
        let (can_send, can_pull) = (c.can_send(), c.can_pull);
        self.ui(|u| {
            u.set_sync_title(ss(&title));
            u.set_sync_diff(ss(text.trim_end()));
            u.set_sync_refusal(ss(&refusal));
            u.set_sync_startup_warn(ss(&startup_warn));
            u.set_sync_can_send(can_send);
            u.set_sync_can_pull(can_pull);
            u.set_sync_busy(false);
            u.set_sync_open(true);
        });
        self.dirty = true;
    }

    fn close_sync_dialog(&mut self) {
        self.ui(|u| {
            u.set_sync_open(false);
            u.set_sync_busy(false);
        });
    }

    fn sync_busy(&mut self, on: bool) {
        self.ui(|u| u.set_sync_busy(on));
    }

    /// Send (temporary): the file goes to the unit's live state only.
    fn sync_send(&mut self) {
        let (Some(h), Some(d)) = (self.handle.clone(), self.draft.as_ref()) else {
            return;
        };
        if !self.sync_check.as_ref().is_some_and(SyncCheck::can_send) {
            return;
        }
        let (setup, model, ro) = (d.setup.clone(), d.model, self.read_only);
        self.sync_busy(true);
        backend::spawn(
            preset::send(h, setup, model, defaults::cache_dir(), ro),
            |r| {
                with_app(|a| {
                    a.tick();
                    a.on_sent(r)
                })
            },
        );
    }

    fn differ_text(v: &dspctl_client::sync::Verify) -> String {
        let mut t = String::new();
        for c in v.differ.iter().take(8) {
            t.push_str(&format!("\n• {}", c.describe()));
        }
        if v.differ.len() > 8 {
            t.push_str(&format!("\n… and {} more", v.differ.len() - 8));
        }
        t
    }

    fn on_sent(
        &mut self,
        r: Result<
            (
                dspctl_client::sync::ApplyReport,
                dspctl_client::sync::Verify,
            ),
            String,
        >,
    ) {
        match r {
            Ok((ap, v)) => {
                self.close_sync_dialog();
                self.sync_check = None;
                self.set_file_target(false);
                let mut msg = format!(
                    "The file is on the unit's live state, not stored: {} value(s) written. Re-read from the unit: {}.",
                    ap.changed,
                    v.summary()
                );
                for (p, why) in ap.problems.iter().take(6) {
                    msg.push_str(&format!("\n• {p}: {why}"));
                }
                msg.push_str(&Self::differ_text(&v));
                msg.push_str("\n\nEdits now go to the unit; the file stays open (Save writes it, Sync… stores it to a slot).");
                if self
                    .startup_raw()
                    .is_some_and(|r| dspctl_client::sync::startup_slot(r).is_none())
                {
                    msg.push_str(
                        " Startup preset is \"last setting\": this survives a power cycle.",
                    );
                }
                self.confirm(
                    if v.ok() {
                        "Sent (temporary)"
                    } else {
                        "Sent, but the unit differs"
                    },
                    &msg,
                    "OK",
                    !v.ok(),
                    |_| {},
                );
            }
            Err(e) => {
                self.sync_busy(false);
                self.ui(|u| u.set_sync_refusal(ss(&e)));
            }
        }
        self.dirty = true;
    }

    /// Save to slot: apply, store, recall, verify (0 differ = success).
    fn sync_store(&mut self, name: String) {
        let Some(d) = self.draft.as_ref() else { return };
        if self.handle.is_none() || !self.sync_check.as_ref().is_some_and(SyncCheck::can_send) {
            return;
        }
        let model = d.model;
        let slot = self.sync_slot;
        if let Some(why) = preset::slot_refusal(model, |k| self.unit_vals().get(k).cloned(), slot) {
            self.toast(why, true);
            return;
        }
        let name = preset::clean_name(&name);
        if name.is_empty() {
            self.toast("A preset needs a name.", true);
            return;
        }
        let old = self.preset_slot_name(slot);
        let nm = name.clone();
        let go = move |a: &mut App| a.do_store(slot, nm);
        if Self::slot_empty(&old) {
            go(self);
        } else {
            self.confirm(
                &format!("Overwrite preset {slot} \"{old}\"?"),
                &format!(
                    "The file is written to the unit, stored into slot {slot} as \"{name}\", recalled and verified. The preset now in this slot is replaced."
                ),
                "Overwrite",
                true,
                go,
            );
        }
    }

    /// Save to slot (sync dialog): the file is bound to the slot and name,
    /// saved, and stored (disk and slot change together).
    fn do_store(&mut self, slot: u8, name: String) {
        let Some(d) = self.draft.as_mut() else { return };
        d.set_slot_name(Some(slot), Some(name));
        let Some(path) = d.path.clone() else {
            self.toast(
                "Save the file first (Save as…); a preset is stored together with its file.",
                true,
            );
            return;
        };
        if let Err(e) = d.save_to(&path) {
            self.toast(format!("Cannot save {}: {e}", path.display()), true);
            return;
        }
        self.refresh_library_files();
        self.push_draft(slot);
    }

    /// Store the open (saved) file into `slot`, verified, ledger updated.
    fn push_draft(&mut self, slot: u8) {
        let (Some(h), Some(d)) = (self.handle.clone(), self.draft.as_ref()) else {
            return;
        };
        let (setup, model, ro, file) = (d.setup.clone(), d.model, self.read_only, d.file_name());
        self.sync_busy(true);
        self.ui(|u| u.set_library_busy(true));
        self.toast(format!("Storing {file} into preset {slot}…"), false);
        // Silent: store without the recall check (no audio change); the
        // slot is checked on its next load.
        backend::spawn(
            library::push_silent(
                h,
                setup,
                model,
                file,
                slot,
                defaults::cache_dir(),
                library::ledger_path(),
                ro,
            ),
            move |r| {
                with_app(|a| {
                    a.tick();
                    a.on_stored_silent(slot, r)
                })
            },
        );
    }

    fn on_stored_silent(&mut self, slot: u8, r: Result<(), String>) {
        self.align_due = true;
        self.sync_busy(false);
        self.ui(|u| u.set_library_busy(false));
        self.reread_preset_names();
        self.refresh_library_files();
        match r {
            Ok(()) => {
                self.close_sync_dialog();
                self.sync_check = None;
                if self.draft.is_some() && self.handle.is_some() {
                    self.set_file_target(false);
                }
                self.pulled_slot = None;
                self.toast(format!("Stored to preset {slot}."), false);
                if self.queued.is_some() {
                    self.run_queued();
                }
            }
            Err(e) => {
                self.queued = None;
                self.toast(e, true);
            }
        }
        self.dirty = true;
    }

    /// Pull: replace the file copy with the unit's current state.
    fn sync_pull(&mut self) {
        if !self.sync_check.as_ref().is_some_and(|c| c.can_pull) {
            return;
        }
        self.discard_guard("Replace the file with the unit?", |a| {
            let unit = a.unit_vals().clone();
            if let Some(d) = a.draft.as_mut() {
                d.pull(&unit);
            }
            a.close_sync_dialog();
            a.sync_check = None;
            a.edit_file = false;
            a.values = unit;
            a.set_file_target(true);
            a.toast(
                "The file now holds the unit's current settings (unsaved). Edits change only the file.",
                false,
            );
        });
    }

    /// Discard the file and use the unit.
    fn sync_discard(&mut self) {
        self.discard_guard("Discard the preset file?", |a| a.drop_draft());
    }

    fn sync_set_startup(&mut self) {
        let Some(h) = self.handle.clone() else { return };
        let slot = i64::from(self.sync_slot);
        let ro = self.read_only;
        self.sync_busy(true);
        backend::spawn(preset::set_startup(h, slot, ro), move |r| {
            with_app(|a| {
                a.tick();
                match r {
                    Ok(raw) => {
                        if let Some(c) = a.sync_check.as_mut() {
                            c.startup_raw = Some(raw);
                        }
                        a.toast(format!("Startup preset set to slot {slot}."), false);
                        a.show_sync(None);
                    }
                    Err(e) => {
                        a.sync_busy(false);
                        a.toast(e, true);
                    }
                }
            })
        });
    }

    // ---- settings: preset folder ---------------------------------------------

    fn set_preset_dir(&mut self, s: String) {
        let s = s.trim();
        if s.is_empty() {
            self.toast("Enter a folder path, or press Default.", true);
            return;
        }
        self.cfg.preset_dir = Some(PathBuf::from(s));
        self.save_cfg_and_list();
    }

    fn default_preset_dir(&mut self) {
        self.cfg.preset_dir = None;
        self.save_cfg_and_list();
    }

    fn save_cfg_and_list(&mut self) {
        if let Err(e) = self.cfg.save() {
            self.toast(
                format!("Cannot save settings to {}: {e}", config::path().display()),
                true,
            );
        } else {
            self.toast(
                format!("Preset folder: {}", self.cfg.preset_dir().display()),
                false,
            );
        }
        self.refresh_library_files();
    }

    fn choose_preset_dir(&mut self) {
        let dir = self.cfg.preset_dir();
        let _ = std::fs::create_dir_all(&dir);
        match native_dialog() {
            Some(dialog) => backend::spawn(
                async move {
                    dialog
                        .set_directory(&dir)
                        .pick_folder()
                        .await
                        .map(|h| h.path().to_path_buf())
                },
                |p| {
                    with_app(|a| {
                        if let Some(p) = p {
                            a.set_preset_dir(p.display().to_string())
                        }
                    })
                },
            ),
            None => self.toast("Type the folder path and press Set.", false),
        }
    }

    /// Window close: keep the window while a preset file has unsaved
    /// changes, and ask first. Returns true to keep the window open.
    pub fn close_requested(&mut self) -> bool {
        self.stop_solo(true);
        if self.quit_ok || !self.draft.as_ref().is_some_and(Draft::is_dirty) {
            return false;
        }
        self.unsaved_guard(|a| {
            a.quit_ok = true;
            let _ = slint::quit_event_loop();
        });
        true
    }
}

// ---- preset library: folder and unit slots ----------------------------------------

impl App {
    /// Ledger key of the connected unit.
    fn unit_mac(&self) -> Option<String> {
        self.handle.as_ref().map(|h| h.announcement().mac.clone())
    }

    /// Status rows for the library model (the unit's, else the last unit's).
    fn library_rows(&self) -> (Option<&'static Model>, Vec<library::SlotRow>) {
        let ledger = Ledger::load(&library::ledger_path());
        let unit_model = self.handle.as_ref().map(|h| h.model());
        let Some(model) = library::library_model(unit_model, &ledger) else {
            return (None, Vec::new());
        };
        let view = self.handle.as_ref().map(|h| {
            library::UnitView::from_values(h.model(), |k| self.unit_vals().get(k).cloned())
        });
        let unit_ledger = match self.unit_mac() {
            Some(mac) => ledger.unit(&mac).cloned(),
            None => ledger.last().cloned(),
        };
        let rows = library::status(
            &self.library_files,
            model,
            view.as_ref(),
            unit_ledger.as_ref(),
        );
        (Some(model), rows)
    }

    /// Status of the open file's slot, if it has one.
    fn draft_slot_status(&self) -> Option<(u8, SlotStatus, Option<String>)> {
        let d = self.draft.as_ref()?;
        let slot = d.setup.slot?;
        let (_, rows) = self.library_rows();
        let r = rows.into_iter().find(|r| r.slot == slot)?;
        Some((slot, r.status, r.unit_name))
    }

    /// Preset section text and the library dialog rows.
    fn refresh_library(&mut self) {
        let (model, rows) = self.library_rows();
        let dups = library::duplicates(&self.library_files);
        let err = if dups.is_empty() {
            String::new()
        } else {
            dups.iter()
                .map(|(n, f)| {
                    format!(
                        "Slot {n} is claimed by {}: fix one of them.",
                        f.join(" and ")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let sec = library::section(self.draft.as_ref(), &rows, self.handle.is_some());
        let (name, sub) = (sec.name, sec.sub);
        let live = self.live() && !self.effective_read_only();
        let ui_rows: Vec<SlotRowUi> = rows
            .iter()
            .map(|r| {
                let files: Vec<&str> = r
                    .files
                    .iter()
                    .map(|i| self.library_files[*i].name.as_str())
                    .collect();
                let has_file = files.len() == 1;
                let level = match r.status {
                    SlotStatus::InSync => 0,
                    SlotStatus::Pending
                    | SlotStatus::FileOnly
                    | SlotStatus::Unknown
                    | SlotStatus::UnitOnly => 1,
                    SlotStatus::Duplicate => 2,
                    SlotStatus::Factory => 3,
                };
                SlotRowUi {
                    slot: i32::from(r.slot),
                    title: ss(if files.is_empty() {
                        r.unit_name.clone().unwrap_or_default()
                    } else {
                        files.join(", ")
                    }),
                    detail: ss(match &r.unit_name {
                        Some(n) => format!("on the unit: \"{n}\""),
                        None if self.handle.is_some() => "empty on the unit".into(),
                        None => "unit not connected (last known state)".into(),
                    }),
                    status: ss(r.status.label()),
                    level,
                    can_push: live
                        && has_file
                        && matches!(
                            r.status,
                            SlotStatus::Pending | SlotStatus::FileOnly | SlotStatus::Unknown
                        ),
                    can_pull: live
                        && r.unit_name.is_some()
                        && r.status != SlotStatus::Duplicate
                        && r.status != SlotStatus::InSync,
                    can_verify: live && has_file && r.status == SlotStatus::Unknown,
                }
            })
            .collect();
        let plan = library::sync_all_plan(&rows);
        let count = |st: SlotStatus| rows.iter().filter(|r| r.status == st).count();
        let summary = format!(
            "{} · {} in sync, {} pending, {} file only, {} unit only, {} unknown{}. Folder: {}",
            match (self.handle.as_ref(), model) {
                (Some(h), _) => format!("Unit {} ({})", h.addr().ip(), h.announcement().mac),
                (None, _) => "Offline: status against the last unit seen".into(),
            },
            count(SlotStatus::InSync),
            count(SlotStatus::Pending),
            count(SlotStatus::FileOnly),
            count(SlotStatus::UnitOnly),
            count(SlotStatus::Unknown),
            if dups.is_empty() {
                String::new()
            } else {
                format!(", {} duplicate", dups.len())
            },
            self.cfg.preset_dir().display()
        );
        let n = plan.push.len() as i32;
        sync(&self.m.library_rows, ui_rows);
        self.ui(|u| {
            u.set_file_name(ss(&name));
            u.set_file_sub(ss(&sub));
            u.set_file_error(ss(&err));
            u.set_library_title(ss("Preset slots: folder and unit"));
            u.set_library_summary(ss(&summary));
            u.set_library_sync_count(n);
        });
        self.refresh_slot_selector();
    }

    fn open_library(&mut self) {
        self.reread_preset_names();
        self.refresh_library_files();
        self.ui(|u| u.set_library_open(true));
    }

    /// First full read of a connection: remember the unit in the ledger and
    /// show the library when something needs attention (no file open; with
    /// a file open the sync dialog comes up instead).
    fn on_full_read(&mut self) {
        if self.connect_syncing {
            return;
        }
        let Some(h) = self.handle.clone() else { return };
        let ro = self
            .unit_vals()
            .get(&Self::gk(&model::STARTUP_PRESET))
            .and_then(Value::as_int)
            .map(dspctl_client::sync::readonly_presets)
            .unwrap_or(0);
        let path = library::ledger_path();
        let mut l = Ledger::load(&path);
        l.touch(&h.announcement().mac, h.model(), ro);
        let _ = l.save(&path);
        self.refresh_library_files();
        if self.library_on_sync && self.adopt_slot.is_none() && self.start_connect_sync() {
            return;
        }
        self.after_connect();
    }

    /// The rest of a full read: open the slot that was asked for or the
    /// unit's current one.
    fn after_connect(&mut self) {
        if let Some(n) = self.adopt_slot.take() {
            self.adopt_recalled(n, true);
        } else if self.file_target() {
            // A preset open from before (offline edits included): the unit
            // plays what the editor shows.
            self.go_live(true, None);
        } else if self.library_on_sync
            && self.draft.is_none()
            && let Some(n) = self.current_slot()
            && !Self::slot_empty(&self.preset_slot_name(n))
        {
            // First contact without an open preset: open the unit's current
            // slot (no recall: the unit already plays it).
            self.adopt_recalled(n, false);
        }
        if std::mem::take(&mut self.library_on_sync) && self.draft.is_none() {
            let (_, rows) = self.library_rows();
            // Two files claiming one slot need a decision.
            if rows.iter().any(|r| r.status == SlotStatus::Duplicate) {
                self.ui(|u| u.set_library_open(true));
            }
        }
    }

    /// After a file save: store it into its slot when a unit is connected.
    /// Returns whether a store to the slot was started.
    fn after_save(&mut self, path: &std::path::Path) -> bool {
        let Some(d) = self.draft.as_ref() else {
            return false;
        };
        let fname = d.file_name();
        let Some(slot) = d.setup.slot else {
            self.toast(
                format!("Saved {}. The file is not bound to a slot ([meta] slot); Sync… → Save to slot binds it.", path.display()),
                false,
            );
            return false;
        };
        let same_model = self
            .handle
            .as_ref()
            .is_some_and(|h| preset::models_match(&d.setup, d.model, h.announcement().skin));
        if self.handle.is_none() || !same_model {
            self.toast(
                format!(
                    "Saved {fname}. Slot {slot} is pending until a unit of this model is connected."
                ),
                false,
            );
            return false;
        }
        if self.pulled_slot == Some(slot) {
            // Copied from this very slot: storing it back needs no overwrite question.
            self.push_draft(slot);
            return true;
        }
        if self.effective_read_only() {
            self.toast(
                format!("Saved {fname}. The unit is read-only: slot {slot} stays pending."),
                true,
            );
            return false;
        }
        match self.draft_slot_status() {
            Some((_, SlotStatus::Factory, _)) => {
                self.toast(
                    format!("Saved {fname}. Slot {slot} is a read-only factory slot: the file is an export only."),
                    true,
                );
                false
            }
            Some((_, SlotStatus::Duplicate, _)) => {
                self.toast(
                    format!(
                        "Saved {fname}. Another file also claims slot {slot}: nothing was stored."
                    ),
                    true,
                );
                false
            }
            Some((_, SlotStatus::InSync, _)) => {
                self.toast(
                    format!("Saved {fname}. Slot {slot} already holds it."),
                    false,
                );
                false
            }
            Some((_, SlotStatus::Unknown, Some(name)))
                if !name.trim().eq_ignore_ascii_case(d.preset_name().trim()) =>
            {
                self.confirm(
                &format!("Overwrite preset {slot} \"{name}\"?"),
                &format!("Slot {slot} holds \"{name}\", which this app cannot match to {fname}. Saving stores the file there (apply, store, recall, verify); the preset now in the slot is replaced."),
                "Overwrite",
                true,
                move |a| a.push_draft(slot),
                );
                true
            }
            _ => {
                self.push_draft(slot);
                true
            }
        }
    }

    /// Send to unit (preset section): back up, then write the open file to
    /// the unit's live state only, and report the verification.
    fn send_to_unit(&mut self) {
        let (Some(h), Some(d)) = (self.handle.clone(), self.draft.as_ref()) else {
            return;
        };
        let (setup, model, ro) = (d.setup.clone(), d.model, self.read_only);
        let backups = self.backup_dir.clone();
        self.toast(
            "Backing up the unit, then sending the file (live only)…",
            false,
        );
        backend::spawn(
            async move {
                library::backup_live(&h, &backups).await?;
                preset::send(h, setup, model, defaults::cache_dir(), ro).await
            },
            |r| {
                with_app(|a| {
                    a.tick();
                    a.on_sent(r)
                })
            },
        );
    }

    fn library_file_for(
        &self,
        slot: u8,
    ) -> Option<(library::SlotRow, Option<library::PresetFile>)> {
        let (_, rows) = self.library_rows();
        let r = rows.into_iter().find(|r| r.slot == slot)?;
        let f = (r.files.len() == 1).then(|| self.library_files[r.files[0]].clone());
        Some((r, f))
    }

    fn library_push(&mut self, slot: u8) {
        let Some((row, Some(f))) = self.library_file_for(slot) else {
            return;
        };
        let (Some(setup), Some(model)) = (f.setup.clone(), f.model) else {
            return;
        };
        let go = move |a: &mut App| {
            let Some(h) = a.handle.clone() else { return };
            a.ui(|u| u.set_library_busy(true));
            let ro = a.read_only;
            let name = f.name.clone();
            backend::spawn(
                library::push(
                    h,
                    setup,
                    model,
                    name,
                    slot,
                    defaults::cache_dir(),
                    library::ledger_path(),
                    ro,
                ),
                move |r| {
                    with_app(|a| {
                        a.tick();
                        a.on_library_done(
                            slot,
                            r.map(|rep| {
                                if rep.ok() {
                                    format!(
                                        "Preset {slot} stored and verified: {}.",
                                        rep.verify.summary()
                                    )
                                } else {
                                    format!(
                                        "Preset {slot} stored but NOT verified: {}.",
                                        rep.verify.summary()
                                    )
                                }
                            }),
                        );
                    })
                },
            );
        };
        let fname = row_file_name(&row, &self.library_files);
        match row.unit_name {
            Some(n) => self.confirm(
                &format!("Overwrite preset {slot} \"{n}\"?"),
                &format!("{fname} is stored into slot {slot} (apply, store, recall, verify). The live sound changes to it."),
                "Overwrite",
                true,
                go,
            ),
            None => go(self),
        }
    }

    fn library_pull(&mut self, slot: u8) {
        let Some((row, f)) = self.library_file_for(slot) else {
            return;
        };
        let dir = self.cfg.preset_dir();
        let existing = f.as_ref().map(|f| f.path.clone());
        let target = match &existing {
            Some(p) => format!("overwrites {}", p.display()),
            None => format!("writes a new file in {}", dir.display()),
        };
        let name = row.unit_name.clone().unwrap_or_default();
        self.confirm(
            &format!("Pull preset {slot} \"{name}\" into a file?"),
            &format!("Reading a stored preset needs a recall: the unit loads slot {slot} (the sound changes), dspctl reads it and then recalls the slot that was active before. This {target}."),
            "Pull",
            true,
            move |a| {
                let Some(h) = a.handle.clone() else { return };
                a.ui(|u| u.set_library_busy(true));
                backend::spawn(
                    library::pull_slot(h, slot, dir, existing, library::ledger_path()),
                    move |r| with_app(|a| {
                        a.tick();
                        a.on_library_done(slot, r.map(|p| format!("Preset {slot} written to {}.", p.display())));
                    }),
                );
            },
        );
    }

    fn library_verify(&mut self, slot: u8) {
        let Some((row, Some(f))) = self.library_file_for(slot) else {
            return;
        };
        let (Some(setup), Some(model)) = (f.setup.clone(), f.model) else {
            return;
        };
        let name = row.unit_name.clone().unwrap_or_default();
        self.confirm(
            &format!("Verify preset {slot} \"{name}\"?"),
            &format!("The unit recalls slot {slot} (the sound changes), dspctl compares it with {} and then recalls the slot that was active before.", f.name),
            "Verify",
            true,
            move |a| {
                let Some(h) = a.handle.clone() else { return };
                a.ui(|u| u.set_library_busy(true));
                let fname = f.name.clone();
                backend::spawn(
                    library::verify_slot(h, setup, model, fname, slot, defaults::cache_dir(), library::ledger_path()),
                    move |r| with_app(|a| {
                        a.tick();
                        a.on_library_done(slot, r.map(|v| if v.ok() {
                            format!("Preset {slot} matches its file ({}).", v.summary())
                        } else {
                            format!("Preset {slot} does NOT match its file: {}.", v.summary())
                        }));
                    }),
                );
            },
        );
    }

    fn library_sync_all(&mut self) {
        let (model, rows) = self.library_rows();
        let Some(model) = model else { return };
        let plan = library::sync_all_plan(&rows);
        if plan.push.is_empty() {
            return;
        }
        let items: Vec<(u8, dspctl_proto::setup::Setup, String)> = plan
            .push
            .iter()
            .filter_map(|(n, i)| {
                let f = &self.library_files[*i];
                Some((*n, f.setup.clone()?, f.name.clone()))
            })
            .collect();
        let mut text = format!(
            "The unit is backed up first. Then {} slot(s) are stored, each applied, stored, recalled and verified: {}.",
            items.len(),
            items
                .iter()
                .map(|(n, _, f)| format!("{n} ({f})"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        if !plan.overwrite.is_empty() {
            text.push_str("\n\nOverwritten on the unit:");
            for (n, name) in &plan.overwrite {
                text.push_str(&format!("\n• slot {n} \"{name}\""));
            }
        }
        if !plan.skipped.is_empty() {
            text.push_str(&format!(
                "\n\nLeft alone: {}.",
                plan.skipped
                    .iter()
                    .map(|(n, st)| format!("slot {n} ({})", st.label()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        text.push_str("\n\nThe sound changes during the stores; the slot active before is recalled at the end.");
        self.confirm("Sync all to unit?", &text, "Sync all", true, move |a| {
            let Some(h) = a.handle.clone() else { return };
            a.ui(|u| u.set_library_busy(true));
            let (backups, ro) = (a.backup_dir.clone(), a.read_only);
            backend::spawn(
                library::sync_all(
                    h,
                    items,
                    model,
                    defaults::cache_dir(),
                    backups,
                    library::ledger_path(),
                    ro,
                ),
                |r| {
                    with_app(|a| {
                        a.tick();
                        a.on_synced_all(r)
                    })
                },
            );
        });
    }

    fn on_synced_all(&mut self, r: Result<(PathBuf, library::SyncAllResult), String>) {
        self.ui(|u| u.set_library_busy(false));
        self.reread_preset_names();
        self.refresh_backups();
        match r {
            Ok((backup, results)) => {
                let ok = results
                    .iter()
                    .filter(|(_, r)| r.as_ref().is_ok_and(|x| x.ok()))
                    .count();
                let mut text = format!(
                    "{ok} of {} slot(s) stored and verified (0 differences).",
                    results.len()
                );
                for (n, r) in &results {
                    match r {
                        Ok(rep) if rep.ok() => {}
                        Ok(rep) => text.push_str(&format!(
                            "\n• slot {n}: NOT verified, {}",
                            rep.verify.summary()
                        )),
                        Err(e) => text.push_str(&format!("\n• slot {n}: {e}")),
                    }
                }
                text.push_str(&format!(
                    "\n\nBackup of the live state: {}",
                    backup.display()
                ));
                let all = ok == results.len();
                self.confirm(
                    if all { "Synced" } else { "Sync incomplete" },
                    &text,
                    "OK",
                    !all,
                    |_| {},
                );
            }
            Err(e) => self.confirm("Sync failed", &e, "OK", true, |_| {}),
        }
        self.refresh_library_files();
    }

    fn on_library_done(&mut self, slot: u8, r: Result<String, String>) {
        let _ = slot;
        self.ui(|u| u.set_library_busy(false));
        self.reread_preset_names();
        match r {
            Ok(m) => self.toast(m, false),
            Err(e) => self.toast(e, true),
        }
        self.refresh_library_files();
    }
}

fn row_file_name(row: &library::SlotRow, files: &[library::PresetFile]) -> String {
    row.files
        .first()
        .map(|i| files[*i].name.clone())
        .unwrap_or_default()
}

/// Native file dialog (desktop, XDG portal on Linux). None on phones or
/// when DSPCTL_NO_NATIVE_DIALOG is set (then the app-data list is used).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn native_dialog() -> Option<rfd::AsyncFileDialog> {
    if std::env::var_os("DSPCTL_NO_NATIVE_DIALOG").is_some() {
        return None;
    }
    Some(rfd::AsyncFileDialog::new())
}

#[cfg(any(target_os = "android", target_os = "ios"))]
fn native_dialog() -> Option<NoDialog> {
    None
}

#[cfg(any(target_os = "android", target_os = "ios"))]
struct NoDialog;
#[cfg(any(target_os = "android", target_os = "ios"))]
impl NoDialog {
    fn set_directory(self, _: &std::path::Path) -> Self {
        self
    }
    async fn pick_folder(self) -> Option<NoHandle> {
        None
    }
    fn set_file_name(self, _: &str) -> Self {
        self
    }
    fn add_filter(self, _: &str, _: &[&str]) -> Self {
        self
    }
    async fn save_file(self) -> Option<NoHandle> {
        None
    }
    async fn pick_file(self) -> Option<NoHandle> {
        None
    }
}
#[cfg(any(target_os = "android", target_os = "ios"))]
struct NoHandle;
#[cfg(any(target_os = "android", target_os = "ios"))]
impl NoHandle {
    fn path(&self) -> &std::path::Path {
        std::path::Path::new("")
    }
}

fn skipped_note(n: usize) -> String {
    if n > 0 {
        format!(" ({n} skipped: unknown or locked)")
    } else {
        String::new()
    }
}

/// "a.b.c.d", "a.b.c.d:port", "host" or "host:port" -> socket address.
async fn resolve(s: &str) -> Result<SocketAddr, String> {
    if let Ok(a) = s.parse::<SocketAddr>() {
        return Ok(a);
    }
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, CONTROL_PORT));
    }
    let with_port = if s
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
    {
        s.to_string()
    } else {
        format!("{s}:{CONTROL_PORT}")
    };
    tokio::net::lookup_host(with_port)
        .await
        .map_err(|e| format!("Cannot resolve \"{s}\": {e}"))?
        .find(|a| a.is_ipv4())
        .ok_or_else(|| format!("No IPv4 address for \"{s}\""))
}

// ---- preset slot selector, unsaved-changes guard, solo ------------------------------

impl App {
    /// The slot the editor shows: the open preset's slot, else the unit's
    /// current preset.
    fn current_slot(&self) -> Option<u8> {
        if let Some(n) = self.draft.as_ref().and_then(|d| d.setup.slot) {
            return Some(n);
        }
        if self.draft.is_some() {
            return None;
        }
        self.unit_vals()
            .get(&Self::gk(&model::PRESET_NUMBER))
            .and_then(Value::as_int)
            .filter(|n| (1..=i64::from(self.model().presets)).contains(n))
            .map(|n| n as u8)
    }

    /// The slot selector in the preset section: every slot of the unit,
    /// named from the folder's file, else from the unit.
    fn refresh_slot_selector(&mut self) {
        let (model, rows) = self.library_rows();
        let presets = model.map(|m| m.presets).unwrap_or(self.model().presets);
        let opts: Vec<String> = (1..=presets)
            .map(|n| {
                let row = rows.iter().find(|r| r.slot == n);
                let file_name = row
                    .filter(|r| r.files.len() == 1)
                    .and_then(|r| self.library_files.get(r.files[0]))
                    .and_then(|f| f.setup.as_ref().map(|s| library::preset_name(s, &f.name)));
                let name = file_name
                    .or_else(|| row.and_then(|r| r.unit_name.clone()))
                    .unwrap_or_else(|| "—".into());
                let mark = match row.map(|r| r.status) {
                    Some(SlotStatus::Factory) => "  · factory",
                    Some(SlotStatus::Pending) => "  · pending",
                    Some(SlotStatus::FileOnly) => "  · not on unit",
                    Some(SlotStatus::Unknown) => "  · unknown",
                    Some(SlotStatus::Duplicate) => "  · duplicate",
                    _ => "",
                };
                format!("{n}  {name}{mark}")
            })
            .collect();
        if opts != self.slot_sel_names {
            self.slot_sel_opts =
                ModelRc::new(VecModel::from(opts.iter().map(ss).collect::<Vec<_>>()));
            self.slot_sel_names = opts;
        }
        let cur = self.current_slot();
        let draft_name = self.draft.as_ref().map(|d| d.preset_name());
        let text = match (cur, &draft_name) {
            (Some(n), Some(name)) => format!("{n}  {name}"),
            (Some(n), None) => self
                .slot_sel_names
                .get(usize::from(n) - 1)
                .cloned()
                .unwrap_or_default(),
            (None, Some(name)) => format!("—  {name} (no slot)"),
            (None, None) => "Choose a slot".into(),
        };
        let pv = PV {
            id: ID_SLOT,
            label: ss("Preset slot"),
            kind: 2,
            widget: 2,
            value: cur.map(|n| f32::from(n) - 1.0).unwrap_or(-1.0),
            text: ss(text),
            options: self.slot_sel_opts.clone(),
            enabled: model.is_some() || self.handle.is_some(),
            known: true,
            ..Default::default()
        };
        let dirty = self.draft.as_ref().is_some_and(Draft::is_dirty);
        let status = match (cur, rows.iter().find(|r| Some(r.slot) == cur)) {
            _ if self.draft.as_ref().is_some_and(Draft::is_fresh) => {
                "new: only on this computer until saved".to_string()
            }
            (Some(_), Some(r)) => match r.status {
                SlotStatus::InSync => "stored on the unit".into(),
                SlotStatus::Pending => "file changed: Save stores it".into(),
                SlotStatus::FileOnly => "not on the unit yet: Save stores it".into(),
                SlotStatus::UnitOnly => "on the unit, no file yet".into(),
                SlotStatus::Unknown => "unit slot not verified".into(),
                SlotStatus::Factory => "factory preset (read-only)".into(),
                SlotStatus::Duplicate => "two files claim this slot".into(),
            },
            _ => String::new(),
        };
        let fresh = self.draft.as_ref().is_some_and(Draft::is_fresh);
        let status = if dirty && !fresh {
            if status.is_empty() {
                "unsaved changes".to_string()
            } else {
                format!("unsaved changes · {status}")
            }
        } else {
            status
        };
        let can_save = (self.draft.is_some() || self.live())
            && !rows
                .iter()
                .any(|r| Some(r.slot) == cur && r.status == SlotStatus::Factory);
        let copy_pv = PV {
            id: ID_COPY_SLOT,
            label: ss("Copy to slot"),
            kind: 2,
            widget: 2,
            value: -1.0,
            text: ss("Copy to slot…"),
            options: self.slot_sel_opts.clone(),
            enabled: self.draft.is_some(),
            known: true,
            ..Default::default()
        };
        let startup = self
            .startup_raw()
            .and_then(dspctl_client::sync::startup_slot);
        let on_unit = cur.is_some_and(|n| !Self::slot_empty(&self.preset_slot_name(n)));
        let (startup_label, can_startup) = match cur {
            Some(n) if startup == Some(n) => ("Startup preset ✓", false),
            _ => (
                "Make startup preset",
                self.live() && !self.effective_read_only() && on_unit,
            ),
        };
        self.ui(|u| {
            u.set_slot_pv(pv);
            u.set_slot_status(ss(&status));
            u.set_can_save(can_save);
            u.set_copy_slot_pv(copy_pv);
            u.set_startup_label(ss(startup_label));
            u.set_can_startup(can_startup);
        });
    }

    /// The amp loads the current slot at power-up.
    fn make_startup(&mut self) {
        let (Some(n), Some(cur)) = (self.current_slot(), self.startup_raw()) else {
            return;
        };
        let raw = (cur & !0xff) | i64::from(n);
        if raw != cur && self.write(Self::gk(&model::STARTUP_PRESET), Value::Int(raw), false) {
            self.toast(format!("Preset {n} is now the startup preset."), false);
        }
        self.refresh_slot_selector();
    }

    /// Copy the open preset (with its unsaved edits) into slot `n`: a used
    /// slot (on the unit or claimed by a file) asks first.
    fn copy_to_slot(&mut self, n: u8) {
        if self.current_slot() == Some(n) {
            self.toast(format!("This preset already is slot {n}."), true);
            return;
        }
        let (_, rows) = self.library_rows();
        let row = rows.into_iter().find(|r| r.slot == n);
        if row
            .as_ref()
            .is_some_and(|r| r.status == SlotStatus::Factory)
        {
            self.toast(format!("Preset {n} is a read-only factory slot."), true);
            return;
        }
        let used = row.as_ref().and_then(|r| {
            r.unit_name
                .clone()
                .or_else(|| r.files.first().map(|i| self.library_files[*i].name.clone()))
        });
        match used {
            Some(name) => self.confirm(
                &format!("Overwrite preset {n} \"{name}\"?"),
                &format!(
                    "Slot {n} is used. Copying replaces it with this preset (file and unit slot)."
                ),
                "Overwrite",
                true,
                move |a| a.do_copy(n),
            ),
            None => self.do_copy(n),
        }
    }

    fn do_copy(&mut self, n: u8) {
        let Some(src) = self.draft.as_ref() else {
            return;
        };
        let name = preset::clean_name(&format!("{} copy", src.preset_name()));
        let mut c = src.clone();
        // A file that already claims the slot is replaced, so the slot
        // never has two files.
        let existing = self
            .library_file_for(n)
            .and_then(|(_, f)| f.map(|f| f.path));
        let path =
            existing.unwrap_or_else(|| library::new_file_path(&self.cfg.preset_dir(), n, &name));
        c.path = None;
        c.set_slot_name(Some(n), Some(name));
        self.stop_solo(true);
        self.draft = Some(c);
        // Asked already: store without the overwrite question.
        self.pulled_slot = Some(n);
        self.save_preset_to(path);
        self.refresh_library_files();
    }

    /// Run `then` now, or after the unsaved-changes dialog: Save (then
    /// continue once saved and stored), Discard, or Cancel.
    fn unsaved_guard(&mut self, then: impl FnOnce(&mut App) + 'static) {
        self.queued = None;
        self.revert_curve_preview();
        let Some(d) = self.draft.as_ref().filter(|d| d.is_dirty()) else {
            then(self);
            return;
        };
        let lines = d.changes(14);
        let name = d.preset_name();
        let slot = d
            .setup
            .slot
            .map(|n| format!(" (slot {n})"))
            .unwrap_or_default();
        let text = format!("Changes since the last save:\n• {}", lines.join("\n• "));
        self.pending = Some(Box::new(then));
        self.ui(|u| {
            u.set_confirm_title(ss(format!("Save \"{name}\"{slot}?")));
            u.set_confirm_text(ss(&text));
            u.set_confirm_ok_label(ss("Discard"));
            u.set_confirm_alt_label(ss("Save"));
            u.set_confirm_danger(true);
            u.set_confirm_open(true);
        });
    }

    /// "Save" in the unsaved-changes dialog: save, then run what was asked.
    fn confirm_alt(&mut self) {
        let then = self.pending.take();
        self.queued = then;
        self.save_current();
    }

    /// Run the action queued behind a save (after the save and its store).
    fn run_queued(&mut self) {
        if let Some(q) = self.queued.take() {
            q(self);
        }
    }

    /// The slot selector: open slot `n`.
    fn select_slot(&mut self, n: u8) {
        if self.current_slot() == Some(n) && self.draft.as_ref().is_some_and(|d| !d.is_dirty()) {
            return;
        }
        self.unsaved_guard(move |a| a.open_slot(n));
    }

    /// Open slot `n` (unsaved changes already handled). A slot with a preset
    /// on the connected unit is recalled (the sound changes) and opened once
    /// it is read back; a slot only in the folder opens the file; an empty
    /// slot starts a blank preset that stays on this computer until saved.
    fn open_slot(&mut self, n: u8) {
        self.stop_solo(false);
        let (model, rows) = self.library_rows();
        let row = rows.into_iter().find(|r| r.slot == n);
        let file = row
            .as_ref()
            .filter(|r| r.files.len() == 1)
            .and_then(|r| self.library_files.get(r.files[0]))
            .map(|f| f.path.clone());
        if row
            .as_ref()
            .is_some_and(|r| r.status == SlotStatus::Duplicate)
        {
            self.toast(
                format!("Two files claim slot {n}; fix one of them in the preset folder."),
                true,
            );
            return;
        }
        let unit_has = self.live() && !Self::slot_empty(&self.preset_slot_name(n));
        if unit_has {
            let Some(h) = self.handle.clone() else { return };
            self.close_sync_dialog();
            self.adopt_slot = Some(n);
            self.syncing = true;
            self.toast(format!("Recalling preset {n}…"), false);
            backend::spawn(
                async move { dspctl_client::sync::load_checked(&h, n).await },
                move |r| {
                    with_app(|a| {
                        if let Err(e) = r {
                            a.adopt_slot = None;
                            a.toast(format!("Recall of preset {n} failed: {e}"), true);
                        } else {
                            a.reread_preset_names();
                        }
                    })
                },
            );
            return;
        }
        if let Some(p) = file {
            match Draft::open(&p, &defaults::cache_dir()) {
                Ok(d) => {
                    self.set_slot_draft(d, true, None);
                    self.go_live(false, None);
                }
                Err(e) => self.toast(format!("Cannot open {}: {e}", p.display()), true),
            }
            return;
        }
        if row.as_ref().is_some_and(|r| r.unit_name.is_some()) {
            self.toast(
                format!("Preset {n} is only on the unit. Connect to the unit to open it."),
                true,
            );
            return;
        }
        let Some(m) = self.handle.as_ref().map(|h| h.model()).or(model) else {
            self.toast("Connect to a unit once so dspctl knows its model.", true);
            return;
        };
        match Draft::new_from_defaults(m, &defaults::cache_dir()) {
            Ok(mut d) => {
                d.set_slot_name(Some(n), Some(format!("Preset {n}")));
                // A blank preset has no crossover: start with the outputs
                // muted so it never sends full range to a driver.
                for i in 0..m.outputs {
                    let _ = d.edit(Self::ck(&model::MUTE, OUTPUT_BASE + i, 0), Value::Int(1));
                }
                self.set_slot_draft(d, true, None);
                if self.live() {
                    self.toast(
                        format!("Preset {n} is blank (no crossover): the outputs start muted. Unmute them once the crossover is set."),
                        false,
                    );
                }
                self.go_live(false, None);
            }
            Err(e) => self.confirm(
                "Cannot start a preset",
                &e.to_string(),
                "Close",
                false,
                |_| {},
            ),
        }
    }

    /// The read after a recall of `n` is complete: open the slot's file (or a
    /// copy of the unit's preset when there is none) and edit the unit live.
    fn adopt_recalled(&mut self, n: u8, recalled: bool) {
        let (_, rows) = self.library_rows();
        let row = rows.into_iter().find(|r| r.slot == n);
        let file = row
            .as_ref()
            .filter(|r| r.files.len() == 1)
            .and_then(|r| self.library_files.get(r.files[0]))
            .map(|f| f.path.clone());
        let status = row.as_ref().map(|r| r.status);
        if let Some(p) = file {
            match Draft::open(&p, &defaults::cache_dir()) {
                Ok(mut d) => {
                    // Merge the file with the unit's copy against what this
                    // device last synced: changes on either side are kept,
                    // on both the unit wins.
                    if let Some(m) = self.merge_with_unit(&d, n, status) {
                        if !m.from_amp.is_empty() {
                            d.replace_setup(m.setup.clone());
                            if let Err(e) = d.save_to(&p) {
                                self.toast(format!("Cannot write {}: {e}", p.display()), true);
                            }
                            let mut msg = format!(
                                "Preset {n}: {} value(s) changed on the amp were taken into {}.",
                                m.from_amp.len(),
                                d.file_name()
                            );
                            if !m.conflicts.is_empty() {
                                msg.push_str(&format!(
                                    " Changed on both sides, the amp's value kept: {}.",
                                    m.conflicts.join(", ")
                                ));
                            }
                            self.toast(msg, !m.conflicts.is_empty());
                        }
                        if !m.local_only {
                            // The unit plays exactly the file.
                            if recalled && let Some(h) = self.handle.clone() {
                                library::record_verified(
                                    &h,
                                    &d.setup,
                                    d.model,
                                    d.file_name(),
                                    n,
                                    &library::ledger_path(),
                                );
                            }
                            self.set_slot_draft(d, false, None);
                            return;
                        }
                        // Local changes the unit lacks: play them, then store.
                        self.set_slot_draft(d, true, None);
                        self.store_after_live = Some(n);
                        self.go_live(!recalled, None);
                        return;
                    }
                    let file_target = status != Some(SlotStatus::InSync);
                    self.set_slot_draft(d, file_target, None);
                    if recalled {
                        self.go_live(false, Some(n));
                    } else {
                        self.go_live(true, None);
                    }
                }
                Err(e) => self.toast(format!("Cannot open {}: {e}", p.display()), true),
            }
            return;
        }
        let Some(h) = self.handle.as_ref() else {
            return;
        };
        let model = h.model();
        match Draft::new_from_defaults(model, &defaults::cache_dir()) {
            Ok(mut d) => {
                let unit = self.unit_vals().clone();
                d.pull(&unit);
                d.set_slot_name(Some(n), Some(self.preset_slot_name(n)));
                d.mark_saved();
                self.set_slot_draft(d, false, Some(n));
            }
            Err(e) => {
                // No learned defaults: edit the unit without a file.
                self.drop_draft();
                self.toast(
                    format!("Preset {n} recalled. It cannot be saved as a file yet: {e}"),
                    true,
                );
            }
        }
    }

    fn align_key(&self, out: u8) -> Key {
        Self::ck(&model::ALIGN_DELAY, OUTPUT_BASE + out, 0)
    }

    /// Output index of an alignment key.
    fn align_out(k: &Key) -> Option<usize> {
        (k.struct_id == model::ALIGN_DELAY.struct_id
            && k.member_id == model::ALIGN_DELAY.member_id
            && k.channel >= OUTPUT_BASE)
            .then(|| usize::from(k.channel - OUTPUT_BASE))
    }

    /// The unit reports an alignment other than the session's.
    fn align_differs(&self, k: &Key, v: &Value) -> bool {
        match (Self::align_out(k), &self.unit_cfg.align) {
            (Some(i), Some(a)) => a.get(i).is_some_and(|want| v.as_int() != Some(*want)),
            _ => false,
        }
    }

    /// A confirmed alignment edit becomes the session's alignment.
    fn remember_align(&mut self, k: Key, v: &Value) {
        let (Some(i), Some(raw)) = (Self::align_out(&k), v.as_int()) else {
            return;
        };
        let n = usize::from(self.model().outputs);
        let mut a = self.unit_cfg.align.clone().unwrap_or_else(|| {
            (0..n as u8)
                .map(|o| {
                    self.unit_vals()
                        .get(&self.align_key(o))
                        .and_then(Value::as_int)
                        .unwrap_or(0)
                })
                .collect()
        });
        a.resize(n.max(i + 1), 0);
        a[i] = raw;
        self.unit_cfg.align = Some(a);
        self.save_unit_cfg();
    }

    /// Speaker alignment is per session (where the speakers stand), not per
    /// preset: write the remembered alignment to the unit wherever a recall,
    /// a preset send or a reconnect changed it. Without a remembered one,
    /// the unit's current alignment becomes the session's.
    fn apply_align(&mut self) {
        let Some(h) = self.handle.clone() else { return };
        if !self.live() || self.effective_read_only() {
            return;
        }
        let n = self.model().outputs;
        let unit: Vec<Option<i64>> = (0..n)
            .map(|o| {
                self.unit_vals()
                    .get(&self.align_key(o))
                    .and_then(Value::as_int)
            })
            .collect();
        let Some(want) = self.unit_cfg.align.clone() else {
            if unit.iter().all(Option::is_some) {
                self.unit_cfg.align = Some(unit.into_iter().flatten().collect());
                self.save_unit_cfg();
            }
            return;
        };
        for o in 0..n {
            let (Some(w), Some(cur)) = (want.get(usize::from(o)).copied(), unit[usize::from(o)])
            else {
                continue;
            };
            if w != cur {
                let k = self.align_key(o);
                if h.set(k, Value::Int(w)).is_ok() {
                    if self.file_target() {
                        self.unit_values.insert(k, Value::Int(w));
                    } else {
                        self.values.insert(k, Value::Int(w));
                    }
                }
            }
        }
        self.dirty = true;
    }

    /// The input EQ in effect (the open preset, else the unit): In 1's bands.
    fn current_curve_bands(&self) -> crate::targets::Bands {
        if let Some(d) = &self.draft {
            return crate::targets::bands_of(&d.setup, "in1");
        }
        let vals: std::collections::BTreeMap<Key, Value> =
            self.values.iter().map(|(k, v)| (*k, v.clone())).collect();
        let s = dspctl_proto::setup::Setup::from_values(self.model(), &vals, None);
        crate::targets::bands_of(&s, "in1")
    }

    /// Rebuild the curve list, the previews and the current curve.
    fn refresh_curves(&mut self) {
        use crate::targets;
        let model = self
            .draft
            .as_ref()
            .map(|d| d.model)
            .unwrap_or_else(|| self.model());
        let Some((_, defaults)) = defaults::cached_offline(&defaults::cache_dir(), model) else {
            self.ui(|u| u.set_curve_enabled(false));
            return;
        };
        let presets: Vec<(String, dspctl_proto::setup::Setup)> = self
            .library_files
            .iter()
            .filter(|f| f.model.is_some_and(|m| std::ptr::eq(m, model)))
            .filter_map(|f| {
                let s = f.setup.clone()?;
                let label = match (s.slot, &s.name) {
                    (Some(n), Some(name)) => format!("{n} {name}"),
                    (_, Some(name)) => name.clone(),
                    _ => f.name.clone(),
                };
                Some((label, s))
            })
            .collect();
        self.curve_list = targets::all(&self.cfg.preset_dir(), model, &defaults, &presets);
        let cur_bands = self.current_curve_bands();
        let cur = targets::resolved(model, &defaults, &cur_bands);
        let item = |c: &targets::Curve, label: String, bands: &targets::Bands| {
            let p = targets::preview(
                &targets::response(model, &defaults, bands, 120),
                220.0,
                56.0,
            );
            CurveItem {
                label: ss(label),
                path: ss(p.path),
                zero_y: p.zero_y,
                max_y: p.max_y,
                min_y: p.min_y,
                max_text: ss(format!("{:+.1} dB", p.max_db)),
                min_text: ss(format!("{:+.1} dB", p.min_db)),
                current: targets::resolved(model, &defaults, &c.bands) == cur,
                first_unnamed: false,
            }
        };
        let first_unnamed = self.curve_list.iter().position(|c| c.name.is_none());
        let items: Vec<CurveItem> = self
            .curve_list
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut it = item(c, c.label(), &c.bands);
                it.first_unnamed = Some(i) == first_unnamed && i > 0;
                it
            })
            .collect();
        let target = self.draft.as_ref().and_then(|d| d.setup.target.clone());
        let matching = self
            .curve_list
            .iter()
            .find(|c| targets::resolved(model, &defaults, &c.bands) == cur);
        let label = match (&target, matching) {
            (Some(t), Some(c)) if c.name.as_deref() == Some(t.as_str()) => t.clone(),
            (Some(t), _) => format!("{t} (modified)"),
            (None, Some(c)) => c.label(),
            (None, None) => "Custom (not saved as a curve)".into(),
        };
        let here = targets::Curve {
            name: None,
            source: String::new(),
            path: None,
            bands: cur_bands.clone(),
        };
        let mut current = item(&here, label, &cur_bands);
        current.current = true;
        let users: Vec<String> = match &target {
            Some(t) => presets
                .iter()
                .filter(|(_, s)| s.target.as_deref() == Some(t.as_str()))
                .map(|(l, _)| l.clone())
                .collect(),
            None => Vec::new(),
        };
        let status = if users.is_empty() {
            "Choose a curve to hear it live; Save stores it in this preset. Edit the input EQ and save it under a name to make it a curve.".to_string()
        } else {
            format!(
                "Used by: {}. Saving the curve updates all of them.",
                users.join(", ")
            )
        };
        let name = target.clone().unwrap_or_default();
        let enabled = self.draft.is_some();
        self.ui(|u| {
            u.set_curve_items(ModelRc::new(VecModel::from(items)));
            u.set_curve_current(current);
            u.set_curve_status(ss(&status));
            if u.get_curve_name().is_empty() {
                u.set_curve_name(ss(&name));
            }
            u.set_curve_enabled(enabled);
        });
    }

    /// A/B: put curve `i` on every input, live (stored with Save).
    fn pick_curve(&mut self, i: usize) {
        use crate::targets;
        let Some(c) = self.curve_list.get(i).cloned() else {
            return;
        };
        let Some(d) = self.draft.as_ref() else {
            self.toast("Open a preset first.", true);
            return;
        };
        let model = d.model;
        let Some((_, defaults)) = defaults::cached_offline(&defaults::cache_dir(), model) else {
            return;
        };
        if self.curve_preview.is_none() {
            self.curve_preview = Some(d.clone());
        }
        let new = targets::apply(&d.setup, model, &c.bands, c.name.as_deref());
        let view = Draft::new(None, new, model, defaults, None);
        let mut keys: Vec<(Key, Value)> = view
            .values()
            .iter()
            .filter(|(k, _)| {
                k.struct_id == StructId::PEQ
                    && k.index < Model::BLC_PEQ_BASE
                    && k.channel < OUTPUT_BASE
            })
            .filter(|(k, v)| self.values.get(k) != Some(v))
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        keys.sort_by_key(|(k, _)| (k.channel, k.index, k.member_id.0));
        for (k, v) in keys {
            self.write(k, v, false);
        }
        if let Some(d) = self.draft.as_mut() {
            d.set_target(c.name.clone());
        }
        self.ui(|u| u.set_curve_name(ss(c.name.clone().unwrap_or_default())));
        self.refresh_curves();
        self.dirty = true;
        self.toast(
            format!(
                "Previewing curve \"{}\". Save keeps it; leaving the preset reverts it.",
                c.name.clone().unwrap_or_else(|| "unnamed".into())
            ),
            false,
        );
    }

    /// Input PEQ keys a curve sets (inputs only, not the band compressors).
    fn is_curve_key(k: &Key) -> bool {
        k.struct_id == StructId::PEQ && k.index < Model::BLC_PEQ_BASE && k.channel < OUTPUT_BASE
    }

    /// Undo a curve preview: the input EQ and target go back to the open
    /// preset's own (on the unit too). With no other edit since the first
    /// pick, the preset is unchanged again.
    fn revert_curve_preview(&mut self) {
        let Some(snap) = self.curve_preview.take() else {
            return;
        };
        let mut keys: Vec<(Key, Value)> = snap
            .values()
            .iter()
            .filter(|(k, v)| Self::is_curve_key(k) && self.values.get(k) != Some(v))
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        keys.sort_by_key(|(k, _)| (k.channel, k.index, k.member_id.0));
        for (k, v) in keys {
            self.write(k, v, false);
        }
        if let Some(d) = self.draft.as_mut() {
            d.set_target(snap.setup.target.clone());
            let others = |m: &std::collections::HashMap<Key, Value>| {
                m.iter()
                    .filter(|(k, _)| !Self::is_curve_key(k))
                    .map(|(k, v)| (*k, v.clone()))
                    .collect::<std::collections::BTreeMap<_, _>>()
            };
            if others(d.values()) == others(snap.values()) {
                *d = snap.clone();
            }
        }
        self.ui(|u| u.set_curve_name(ss(snap.setup.target.clone().unwrap_or_default())));
        self.refresh_curves();
    }

    /// Save the input EQ as curve `name`, rewrite every other preset that
    /// uses it, then Save the open preset (file and slot).
    fn save_curve(&mut self, name: String) {
        use crate::targets;
        let name = name.trim().to_string();
        let Some(d) = self.draft.as_ref() else { return };
        if name.is_empty() {
            return;
        }
        let model = d.model;
        let bands = targets::bands_of(&d.setup, "in1");
        let dir = self.cfg.preset_dir();
        // A new name for a curve that exists unchanged is a rename: the old
        // file goes and the presets that used it follow the new name.
        let mut renamed = None;
        if let Some((_, defaults)) = defaults::cached_offline(&defaults::cache_dir(), model) {
            let named = targets::named(&dir, model);
            if !named
                .iter()
                .any(|c| c.name.as_deref() == Some(name.as_str()))
            {
                let mine = targets::resolved(model, &defaults, &bands);
                let target = d.setup.target.clone();
                let twin = named
                    .iter()
                    .filter(|c| targets::resolved(model, &defaults, &c.bands) == mine)
                    .max_by_key(|c| c.name == target);
                if let Some(t) = twin
                    && let (Some(old), Some(path)) = (t.name.clone(), t.path.clone())
                {
                    let _ = std::fs::remove_file(&path);
                    for f in self.library_files.clone() {
                        if f.setup.as_ref().and_then(|s| s.target.as_deref()) == Some(old.as_str())
                            && Some(&f.path) != d.path.as_ref()
                            && let Ok(mut dr) = Draft::open(&f.path, &defaults::cache_dir())
                        {
                            dr.set_target(Some(name.clone()));
                            let _ = dr.save_to(&f.path);
                        }
                    }
                    renamed = Some(old);
                }
            }
        }
        if let Err(e) = targets::save(&dir, model, &name, &bands) {
            self.toast(format!("Cannot save the curve: {e}"), true);
            return;
        }
        let me = d.path.clone();
        let mut updated = Vec::new();
        for f in self.library_files.clone() {
            let Some(s) = f.setup.as_ref() else { continue };
            if s.target.as_deref() != Some(name.as_str()) || Some(&f.path) == me.as_ref() {
                continue;
            }
            let new = targets::apply(s, model, &bands, Some(&name));
            if let Ok(mut dr) = Draft::open(&f.path, &defaults::cache_dir()) {
                dr.replace_setup(new);
                if dr.save_to(&f.path).is_ok() {
                    updated.push(s.slot.map(|n| n.to_string()).unwrap_or(f.name.clone()));
                }
            }
        }
        if let Some(d) = self.draft.as_mut() {
            d.set_target(Some(name.clone()));
        }
        let mut msg = match &renamed {
            Some(old) => format!("Curve \"{old}\" renamed to \"{name}\"."),
            None => format!("Curve \"{name}\" saved."),
        };
        if !updated.is_empty() {
            msg.push_str(&format!(
                " Also updated preset(s) {} (stored on the amp at the next connect).",
                updated.join(", ")
            ));
        }
        self.toast(msg, false);
        self.save_current();
        self.refresh_library_files();
    }

    /// Merge the file `d` (slot `n`) with what the unit plays now.
    fn merge_with_unit(
        &self,
        d: &Draft,
        n: u8,
        status: Option<SlotStatus>,
    ) -> Option<preset::Merged> {
        let h = self.handle.as_ref()?;
        let (_, defaults) = defaults::cached_offline(&defaults::cache_dir(), d.model)?;
        let vals: std::collections::BTreeMap<Key, Value> = self
            .unit_vals()
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        let mut amp = dspctl_proto::setup::Setup::from_values(d.model, &vals, d.setup.name.clone());
        amp.values
            .retain(|p, _| !p.starts_with("unit.") && !preset::is_session_path(p));
        // No base yet: an in-sync file is unchanged since its last sync.
        let base = library::load_base(&library::ledger_path(), &h.announcement().mac, n)
            .or_else(|| (status == Some(SlotStatus::InSync)).then(|| d.setup.clone()));
        Some(preset::merge3(
            d.model,
            &defaults,
            base.as_ref(),
            &d.setup,
            &amp,
        ))
    }

    /// Presets changed on this device since their last sync (and new ones):
    /// the connect-time sync stores them; the active slot goes last.
    fn connect_sync_jobs(&self) -> Vec<library::SyncJob> {
        let (_, rows) = self.library_rows();
        let active = self
            .unit_vals()
            .get(&Self::gk(&model::PRESET_NUMBER))
            .and_then(Value::as_int)
            .map(|n| n as u8);
        let mut jobs: Vec<library::SyncJob> = rows
            .iter()
            .filter(|r| {
                r.files.len() == 1
                    && matches!(
                        r.status,
                        SlotStatus::Pending | SlotStatus::FileOnly | SlotStatus::Unknown
                    )
            })
            .filter_map(|r| {
                let f = &self.library_files[r.files[0]];
                Some(library::SyncJob {
                    slot: r.slot,
                    setup: f.setup.clone()?,
                    model: f.model?,
                    file_name: f.name.clone(),
                    on_unit: r.unit_name.is_some(),
                })
            })
            .collect();
        jobs.sort_by_key(|j| (Some(j.slot) == active, j.slot));
        jobs
    }

    /// First contact: store this device's changed presets (standby while it
    /// runs), then open the active slot. Returns whether a sync started.
    fn start_connect_sync(&mut self) -> bool {
        let Some(h) = self.handle.clone() else {
            return false;
        };
        if self.effective_read_only() {
            return false;
        }
        let active = self
            .unit_vals()
            .get(&Self::gk(&model::PRESET_NUMBER))
            .and_then(Value::as_int)
            .map(|n| n as u8);
        let jobs = self.connect_sync_jobs();
        // Only the active slot changed: no standby, the normal open merges
        // and stores it silently.
        if !jobs.iter().any(|j| Some(j.slot) != active) {
            return false;
        }
        let return_to = active.filter(|a| !jobs.iter().any(|j| j.slot == *a));
        let names: Vec<String> = jobs.iter().map(|j| j.slot.to_string()).collect();
        self.toast(
            format!(
                "Syncing preset(s) {} to the amp. The amp is in standby meanwhile (about {} s).",
                names.join(", "),
                jobs.len() * 8
            ),
            false,
        );
        self.going_live = true;
        self.connect_syncing = true;
        self.ui(|u| u.set_library_busy(true));
        let ro = self.read_only;
        backend::spawn(
            library::sync_slots(
                h,
                jobs,
                return_to,
                defaults::cache_dir(),
                library::ledger_path(),
                ro,
            ),
            |r| {
                with_app(|a| {
                    a.tick();
                    a.on_connect_synced(r)
                })
            },
        );
        true
    }

    fn on_connect_synced(&mut self, r: Result<Vec<library::SyncDone>, String>) {
        self.going_live = false;
        self.connect_syncing = false;
        self.align_due = true;
        self.ui(|u| u.set_library_busy(false));
        match r {
            Ok(done) => {
                let mut bad = Vec::new();
                let mut merged = Vec::new();
                for d in &done {
                    if let Err(e) = &d.result {
                        bad.push(e.clone());
                        continue;
                    }
                    // Values taken from the amp go into the file.
                    if let Some(f) = self.library_files.iter().find(|f| f.name == d.file_name)
                        && let (Some(fs), Some(m)) = (f.setup.as_ref(), f.model)
                        && library::content_hash(fs, m) != library::content_hash(&d.merged, m)
                        && let Ok(mut dr) = Draft::open(&f.path, &defaults::cache_dir())
                    {
                        dr.replace_setup(d.merged.clone());
                        let _ = dr.save_to(&f.path);
                        merged.push(d.slot.to_string());
                    }
                    if !d.conflicts.is_empty() {
                        bad.push(format!(
                            "Preset {}: changed on both sides, the amp's value kept: {}",
                            d.slot,
                            d.conflicts.join(", ")
                        ));
                    }
                }
                let ok = done.iter().filter(|d| d.result.is_ok()).count();
                let mut msg = format!("{ok} of {} preset(s) synced to the amp.", done.len());
                if !merged.is_empty() {
                    msg.push_str(&format!(
                        " Amp changes merged into the files of preset(s) {}.",
                        merged.join(", ")
                    ));
                }
                for b in &bad {
                    msg.push_str(&format!("\n• {b}"));
                }
                self.toast(msg, !bad.is_empty());
            }
            Err(e) => self.toast(format!("Preset sync failed: {e}"), true),
        }
        self.refresh_library_files();
        self.after_connect();
    }

    /// While connected the unit plays what the editor shows: write the open
    /// preset's differences to the unit's live state (not stored), then edit
    /// the unit live (mirrored into the preset; the file changes on Save).
    /// `backup`: first save the unit's live state (it may hold changes no
    /// file has). `recalled`: the slot just recalled; when nothing differs
    /// it holds the file, which the ledger records.
    fn go_live(&mut self, backup: bool, recalled: Option<u8>) {
        if !self.file_target() || !self.live() || self.effective_read_only() || self.going_live {
            return;
        }
        let (Some(h), Some(d)) = (self.handle.clone(), self.draft.as_ref()) else {
            return;
        };
        if !preset::models_match(&d.setup, d.model, h.announcement().skin) {
            return;
        }
        let (setup, model, ro) = (d.setup.clone(), d.model, self.read_only);
        let fname = d.file_name();
        let has_file = d.path.is_some() && !d.is_dirty();
        let backups = self.backup_dir.clone();
        self.going_live = true;
        self.dirty = true;
        backend::spawn(
            async move {
                if backup {
                    library::backup_live(&h, &backups).await?;
                }
                // Right after a recall: does the slot hold the file?
                if let Some(n) = recalled
                    && has_file
                    && preset::slot_matches(&h, &setup, &defaults::cache_dir()).await == Ok(true)
                {
                    library::record_verified(&h, &setup, model, fname, n, &library::ledger_path());
                }
                preset::send(h.clone(), setup.clone(), model, defaults::cache_dir(), ro).await
            },
            |r| {
                with_app(|a| {
                    a.tick();
                    a.on_live(r)
                })
            },
        );
    }

    fn on_live(
        &mut self,
        r: Result<
            (
                dspctl_client::sync::ApplyReport,
                dspctl_client::sync::Verify,
            ),
            String,
        >,
    ) {
        self.going_live = false;
        self.align_due = true;
        match r {
            Ok((ap, v)) => {
                if self.draft.is_some() && self.handle.is_some() {
                    self.set_file_target(false);
                }
                if let Some(n) = self.store_after_live.take() {
                    self.push_draft(n);
                }
                if !v.ok() {
                    let mut msg = format!(
                        "The unit differs from the preset after sending it: {}.",
                        v.summary()
                    );
                    msg.push_str(&Self::differ_text(&v));
                    self.toast(msg, true);
                } else if ap.changed > 0 {
                    self.toast(
                        format!(
                            "{} value(s) sent to the unit (live, not stored).",
                            ap.changed
                        ),
                        false,
                    );
                }
                self.refresh_library_files();
            }
            Err(e) => {
                self.store_after_live = None;
                self.toast(
                    format!("The preset is not on the unit: {e} Edits change only the preset."),
                    true,
                )
            }
        }
        self.dirty = true;
    }

    /// Make `d` the open preset. `file_target`: edits go to the file (else to
    /// the live unit, mirrored into the file).
    fn set_slot_draft(&mut self, d: Draft, file_target: bool, pulled: Option<u8>) {
        self.curve_preview = None;
        self.close_sync_dialog();
        self.sync_check = None;
        let name = d.setup.target.clone().unwrap_or_default();
        self.ui(|u| u.set_curve_name(ss(&name)));
        self.draft = Some(d);
        self.pulled_slot = pulled;
        if file_target {
            self.edit_file = false;
            self.set_file_target(true);
        } else {
            self.set_file_target(false);
        }
        self.refresh_library_files();
        self.dirty = true;
    }

    /// Save: the file (a new preset asks for its name first), then the slot
    /// on a connected unit.
    fn save_current(&mut self) {
        // Save keeps a previewed curve.
        self.curve_preview = None;
        if self.draft.is_none() {
            self.queued = None;
            self.toast("Nothing to save: choose a slot first.", true);
            return;
        }
        let Some(d) = self.draft.as_ref() else { return };
        if d.path.is_some() {
            self.save_preset();
            return;
        }
        if d.setup.slot.is_none() {
            self.save_preset_as();
            return;
        }
        if d.is_fresh() {
            let name = d.preset_name();
            self.ui(|u| {
                u.set_entry_id(ID_NAME_NEW);
                u.set_entry_title(ss("Preset name"));
                u.set_entry_initial(ss(&name));
                u.set_entry_hint(ss(
                    "Stored on the unit under this name (up to 15 characters).",
                ));
                u.set_entry_password(false);
                u.set_entry_open(true);
            });
        } else {
            let name = d.preset_name();
            self.save_new_file(name);
        }
    }

    /// First save of a slot's preset: name it, write `<name>-slotN.toml` into
    /// the preset folder, store it.
    fn save_new_file(&mut self, name: String) {
        let name = preset::clean_name(&name);
        if name.is_empty() {
            self.queued = None;
            self.toast("A preset needs a name.", true);
            return;
        }
        let dir = self.cfg.preset_dir();
        let Some(d) = self.draft.as_mut() else { return };
        let Some(slot) = d.setup.slot else { return };
        d.set_slot_name(Some(slot), Some(name.clone()));
        let path = library::new_file_path(&dir, slot, &name);
        self.save_preset_to(path);
    }

    // ---- solo ---------------------------------------------------------------

    fn solo_pv(&self, ch: u8) -> PV {
        let on = self.solo.as_ref().is_some_and(|(c, _)| {
            *c == ch || (*c ^ 1 == ch && self.int(&Self::link_key(*c & !1)) == Some(1))
        });
        PV {
            id: ID_SOLO_BASE - i32::from(ch),
            label: ss("Solo"),
            kind: 1,
            widget: 1,
            value: if on { 1.0 } else { 0.0 },
            text: ss(if on { "on" } else { "off" }),
            enabled: self.live() && !self.effective_read_only() && !self.file_target(),
            known: true,
            ..Default::default()
        }
    }

    /// Channels of `ch`'s kind (inputs or outputs).
    fn same_kind(&self, ch: u8) -> Vec<u8> {
        let m = self.model();
        if ch >= OUTPUT_BASE {
            (0..m.outputs).map(|i| OUTPUT_BASE + i).collect()
        } else {
            (0..m.inputs).collect()
        }
    }

    /// Solo: mute every other channel of the same kind (a linked partner
    /// counts as the channel itself) and unmute the soloed one. The amp has
    /// no solo; these are mute writes, not mirrored into the preset file, and
    /// undone when solo ends.
    fn toggle_solo(&mut self, ch: u8) {
        let was = self.solo.as_ref().map(|(c, _)| *c);
        let linked_now = self.int(&Self::link_key(ch & !1)) == Some(1);
        self.stop_solo(true);
        // Solo of either channel of a linked pair is the pair's solo.
        if was.is_some_and(|c| c == ch || (linked_now && c == ch ^ 1)) {
            self.dirty = true;
            return;
        }
        let Some(h) = self.handle.clone() else { return };
        if self.effective_read_only() || self.file_target() {
            return;
        }
        let linked = self.int(&Self::link_key(ch & !1)) == Some(1);
        let mut saved = Vec::new();
        for c in self.same_kind(ch) {
            let keep = c == ch || (linked && c == ch ^ 1);
            let k = Self::ck(&model::MUTE, c, 0);
            let Some(cur) = self.values.get(&k).cloned() else {
                continue;
            };
            let want = Value::Int(i64::from(!keep));
            if cur != want && h.set(k, want.clone()).is_ok() {
                saved.push((k, cur));
                self.values.insert(k, want);
            }
        }
        self.solo = Some((ch, saved));
        self.dirty = true;
    }

    /// End solo; `restore`: write the mutes back (false: the unit's state was
    /// replaced anyway, e.g. by a recall).
    fn stop_solo(&mut self, restore: bool) {
        let Some((_, saved)) = self.solo.take() else {
            return;
        };
        if !restore {
            return;
        }
        let Some(h) = self.handle.clone() else { return };
        for (k, v) in saved {
            if h.set(k, v.clone()).is_ok() {
                self.values.insert(k, v);
            }
        }
        self.dirty = true;
    }

    /// Meters are read only while a page shows them.
    fn update_meter_want(&mut self) {
        let page = self.ui(|u| u.get_page()).unwrap_or(0);
        let want = matches!(page, 1 | 2);
        self.meter_rate = if want { 20 } else { 0 };
        if let Some(h) = &self.handle {
            h.want_meters(want);
        }
        self.meters_new = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_forms() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(
            rt.block_on(resolve("10.0.0.5")).unwrap(),
            "10.0.0.5:50675".parse().unwrap()
        );
        assert_eq!(
            rt.block_on(resolve("10.0.0.5:1234")).unwrap(),
            "10.0.0.5:1234".parse().unwrap()
        );
        assert_eq!(
            rt.block_on(resolve("localhost")).unwrap().port(),
            CONTROL_PORT
        );
    }

    #[test]
    fn mirror_rules() {
        assert!(App::mirrors(&Key::new(StructId::PEQ, MemberId::GAIN, 0, 0)));
        assert!(!App::mirrors(&Key::new(
            StructId::MIXER,
            MemberId::GAIN,
            128,
            0
        )));
        assert!(!App::mirrors(&Key::new(
            StructId::CHANNEL,
            MemberId::SHORT_NAME,
            0,
            0
        )));
        assert!(!App::mirrors(&Key::new(
            StructId::MUTE,
            MemberId::MUTE,
            0,
            0
        )));
    }
}
