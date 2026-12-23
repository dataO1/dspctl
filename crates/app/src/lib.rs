//! dspctl GUI (Slint): one UI for desktop (Linux/Windows/macOS) and phones.

slint::include_modules!();

pub mod backend;
pub mod backup;
pub mod config;
pub mod curves;
pub mod library;
pub mod params;
pub mod preset;
pub mod targets;
pub mod ui;

use std::time::Duration;

/// Address to connect to on start: `--connect host:port` (or a bare
/// argument), else the `DSPCTL_CONNECT` environment variable.
fn auto_connect_target() -> Option<String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--connect" {
            return it.next().cloned();
        }
        if let Some(v) = a.strip_prefix("--connect=") {
            return Some(v.to_string());
        }
        if !a.starts_with('-') {
            return Some(a.clone());
        }
    }
    std::env::var("DSPCTL_CONNECT")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

pub fn run() -> Result<(), slint::PlatformError> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .try_init();
    // Start the network runtime before the window opens.
    let _ = backend::runtime();
    let w = AppWindow::new()?;
    let _app = ui::App::install(&w);
    // Unsaved preset-file changes are confirmed before the window closes.
    w.window().on_close_requested(|| {
        let mut keep = false;
        ui::with_app(|a| keep = a.close_requested());
        if keep {
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            slint::CloseRequestResponse::HideWindow
        }
    });
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(33),
        || ui::with_app(|a| a.tick()),
    );
    if let Some(t) = auto_connect_target() {
        ui::with_app(|a| a.connect_str(t));
    } else {
        ui::with_app(|a| a.check_known());
    }
    w.run()
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    if let Some(p) = app.internal_data_path() {
        // SAFETY: called once at start-up before any other thread exists.
        unsafe { std::env::set_var("DSPCTL_DATA_DIR", p) };
    }
    slint::android::init(app).unwrap();
    run().unwrap();
}
