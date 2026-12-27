// SPDX-License-Identifier: GPL-3.0-or-later

//! Process entry point. `main` starts the coordinator and the tray service,
//! runs the GTK shell, then joins both top-level handles after the
//! application loop returns. No thread is detached, and no child but Windows'
//! short plugin scan.

// No console window behind the GUI on Windows; logs go to app.log.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};

use warcraft_rustcorder::config::Config;
use warcraft_rustcorder::coordinator;

#[cfg(windows)]
mod clapper_stubs;
mod ui;

use ui::tray_backend::TrayBackend;

#[cfg(not(feature = "development"))]
const APP_ID: &str = warcraft_rustcorder::config::APP_ID;
#[cfg(feature = "development")]
const APP_ID: &str = "io.github.JohanWes.WarcraftRustcorder.Devel";

fn main() {
    #[cfg(windows)]
    {
        enable_gpu_rendering();
        isolate_gstreamer();
        if std::env::args().any(|arg| arg == SCAN_PLUGINS) {
            let _ = gstreamer::init();
            return;
        }
    }
    #[cfg(target_os = "linux")]
    render_with_opengl();
    let mut setup = match coordinator::Setup::from_environment() {
        Ok(setup) => setup,
        Err(error) => {
            tracing_subscriber::fmt::init();
            tracing::error!(%error, "cannot resolve the configuration directory");
            eprintln!("warcraft-rustcorder: {error}");
            std::process::exit(1);
        }
    };

    // Claim the single instance before anything with side effects runs: a
    // second launcher must only activate the primary and exit, or it would
    // rotate the shared log, sweep live capture files into Recovery, and arm
    // a second gpu-screen-recorder against the shared IPC socket.
    let application = match ui::register(APP_ID) {
        Ok(ui::Registration::Primary(application)) => application,
        Ok(ui::Registration::Secondary(application)) => {
            std::process::exit(ui::run_remote(application));
        }
        Err(error) => {
            eprintln!("warcraft-rustcorder: cannot register the application: {error}");
            std::process::exit(1);
        }
    };

    init_logging(&setup.data_dir);
    log_panics();
    #[cfg(windows)]
    {
        ui::forward_glib_warnings();
        scan_plugins_ahead();
    }
    // Loaded once: the shell reads its startup flags, the coordinator the rest.
    let config = Config::load(&setup.config_path);
    let resume = std::env::args()
        .skip_while(|arg| arg != IN_TRAY)
        .nth(1)
        .and_then(|state| serde_json::from_str::<ui::ResumeState>(&state).ok());
    let resume = resume.map(|(playback, handoff)| {
        setup.handoff = handoff;
        playback
    });
    let options = shell_options(&setup, config.as_ref().ok(), resume);

    // One latch shared by everything that can make the shell's drain useful,
    // so a burst of wakes costs a single queued main-loop callback.
    let wake_pending = Arc::new(AtomicBool::new(false));
    let wake: Arc<dyn Fn() + Send + Sync> = {
        let pending = Arc::clone(&wake_pending);
        Arc::new(move || ui::wake_shell(&pending))
    };
    let coordinator = Rc::new(RefCell::new(coordinator::start(setup, config, {
        let wake = Arc::clone(&wake);
        Box::new(move || wake())
    })));

    let (tray_events_tx, tray_events_rx) = mpsc::sync_channel(8);
    let tray = TrayBackend::start(tray_events_tx, Arc::clone(&wake))
        .map(Rc::new)
        .map_err(|error| tracing::warn!(%error, "tray service unavailable"))
        .ok();

    tracing::info!(application_id = APP_ID, "starting application");
    let code = ui::run(
        application,
        &options,
        Rc::clone(&coordinator),
        tray.clone(),
        tray_events_rx,
    );

    // The GTK loop has exited. Take the tray icon down first: the coordinator's
    // shutdown now waits out gpu-screen-recorder's flush, and an icon that
    // outlives the window by seconds is one the user can click for nothing.
    if let Some(tray) = tray {
        tray.shutdown();
    }
    coordinator.borrow_mut().shutdown();
    // An in-app update installs now that the recorder has stopped.
    #[cfg(windows)]
    ui::windows_update::run_pending_installer();
    #[cfg(unix)]
    if let Some(state) = ui::restart_state() {
        use std::os::unix::process::CommandExt;
        let error = std::env::current_exe()
            .map(|exe| {
                std::process::Command::new(exe)
                    .args([IN_TRAY, &state])
                    .exec()
            })
            .unwrap_or_else(|error| error);
        tracing::error!(%error, "cannot restart in the tray");
    }
    exit(code)
}

/// GStreamer's and Mesa's threads outlive the GTK loop once a recording was
/// played. `std::process::exit` would run the C libraries' exit handlers under
/// them, which crashed when quitting during playback; everything worth saving
/// is on disk by now. Windows ends the other threads before its handlers.
fn exit(code: i32) -> ! {
    #[cfg(unix)]
    // SAFETY: ends the process without running any more of its code.
    unsafe {
        libc::_exit(code)
    }
    #[cfg(windows)]
    std::process::exit(code)
}

/// The app passes this to itself, followed by a `ResumeState`, when it
/// restarts in the tray (`Shell::restart_due`).
const IN_TRAY: &str = "--in-tray";

/// The shell options that come from outside the GTK loop: paths the shell
/// launches but never reads, plus the initial interface flags read once
/// before the loop starts (live values arrive with the first snapshot).
fn shell_options(
    setup: &coordinator::Setup,
    config: Option<&Config>,
    resume: Option<ui::PlaybackState>,
) -> ui::ShellOptions {
    let config = config.cloned().unwrap_or_default();
    ui::ShellOptions {
        data_dir: setup.data_dir.clone(),
        config_dir: config_dir(&setup.config_path),
        // The installer restarts the app with `--updated` after an in-app
        // update, which the user just watched: show the window.
        start_minimized: config.interface.start_minimized
            && !std::env::args().any(|arg| arg == "--updated"),
        resume,
        close_to_tray: config.interface.close_to_tray,
        minimize_to_tray: config.interface.minimize_to_tray,
        theme: config.interface.theme,
        layout: config.interface.layout,
    }
}

fn config_dir(config_path: &std::path::Path) -> PathBuf {
    config_path
        .parent()
        .map_or_else(PathBuf::new, std::path::Path::to_owned)
}

/// GTK 4.24 renders with OpenGL or Vulkan on Windows only through
/// DirectComposition, which it leaves off by default; without it every frame
/// is drawn by the CPU. Runs before any other thread exists.
#[cfg(windows)]
fn enable_gpu_rendering() {
    let mut flags = std::env::var("GDK_DEBUG").unwrap_or_default();
    if !flags.split(',').any(|flag| flag == "dcomp") {
        if !flags.is_empty() {
            flags.push(',');
        }
        flags.push_str("dcomp");
    }
    // SAFETY: single-threaded here; nothing else reads the environment yet.
    unsafe { std::env::set_var("GDK_DEBUG", flags) };
}

/// Clapper hands GTK its video frames as OpenGL textures. GTK's default
/// Vulkan renderer cannot draw those: it reads every frame back to the CPU
/// and uploads it again on the main thread, which at 3440x1440 and 60 fps
/// cost a quarter of a core during playback against a twentieth with OpenGL.
/// The OpenGL renderer adds about 35 MB while a window is open. A renderer
/// the user chose (`GSK_RENDERER=vulkan`) is left alone. Runs before any
/// other thread exists.
#[cfg(target_os = "linux")]
fn render_with_opengl() {
    if std::env::var_os("GSK_RENDERER").is_none_or(|value| value.is_empty()) {
        // SAFETY: single-threaded here; nothing else reads the environment yet.
        unsafe { std::env::set_var("GSK_RENDERER", "opengl") };
    }
}

/// A panic is logged before the default hook prints it: the Windows build
/// has no console, so stderr goes nowhere.
fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(%info, "panic");
        default(info);
    }));
}

/// The installed app (`bin/` beside `lib/gstreamer-1.0/`) loads only its own
/// GStreamer plugins, with a registry of its own, so another GStreamer on the
/// machine can neither leak plugins in nor share a stale registry. Runs before
/// any other thread exists. The registry is named after the display adapters:
/// GStreamer caches which hardware decoders exist and only rescans when plugin
/// files change, so a new GPU or driver would otherwise keep software decoding.
#[cfg(windows)]
fn isolate_gstreamer() {
    let Some(root) = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.to_path_buf()))
    else {
        return;
    };
    let plugins = root.join("lib").join("gstreamer-1.0");
    if !plugins.is_dir() {
        return;
    }
    let registry = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.clone())
        .join(warcraft_rustcorder::config::APP_ID)
        .join(format!("gstreamer-registry-{:016x}.bin", gpu_fingerprint()));
    let scanner = root.join("libexec/gstreamer-1.0/gst-plugin-scanner.exe");
    // Clapper's own Windows lookup resolves relative to lib/gstreamer-1.0.
    let importers = root.join("lib/clapper-0.0/gst/plugin/importers");
    // SAFETY: single-threaded here; nothing else reads the environment yet.
    unsafe {
        std::env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", &plugins);
        std::env::remove_var("GST_PLUGIN_PATH_1_0");
        std::env::remove_var("GST_PLUGIN_PATH");
        std::env::set_var("GST_REGISTRY_1_0", registry);
        std::env::set_var("GST_PLUGIN_SCANNER_1_0", scanner);
        std::env::set_var("CLAPPER_SINK_IMPORTER_PATH", importers);
    }
}

/// The app passes this to a child that only fills GStreamer's registry.
#[cfg(windows)]
const SCAN_PLUGINS: &str = "--scan-plugins";

/// GStreamer scans every plugin on first use after an install or update. That
/// takes seconds, and would freeze the window when the first recording is
/// opened, so a background process does it as soon as the app starts. The
/// installer deletes the old registry.
#[cfg(windows)]
fn scan_plugins_ahead() {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::BELOW_NORMAL_PRIORITY_CLASS;
    let Some(registry) = std::env::var_os("GST_REGISTRY_1_0").map(PathBuf::from) else {
        return;
    };
    if registry.exists() {
        return;
    }
    let scan = std::env::current_exe().and_then(|exe| {
        std::process::Command::new(exe)
            .arg(SCAN_PLUGINS)
            .creation_flags(BELOW_NORMAL_PRIORITY_CLASS)
            .spawn()
    });
    if let Err(error) = scan {
        tracing::warn!(%error, "plugins not scanned ahead");
    }
}

/// Hash of every display adapter's hardware ID and driver-provided name.
#[cfg(windows)]
fn gpu_fingerprint() -> u64 {
    use std::hash::{Hash, Hasher};
    use windows_sys::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for index in 0.. {
        // SAFETY: DISPLAY_DEVICEW is plain data; cb is set as the API requires.
        let mut device: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
        device.cb = size_of::<DISPLAY_DEVICEW>() as u32;
        if unsafe { EnumDisplayDevicesW(std::ptr::null(), index, &mut device, 0) } == 0 {
            break;
        }
        device.DeviceID.hash(&mut hasher);
        device.DeviceString.hash(&mut hasher);
    }
    hasher.finish()
}

/// App log size cap; the previous log is kept as `.old`, so on-disk logging
/// stays bounded to two files.
const LOG_LIMIT_BYTES: u64 = 4 * 1024 * 1024;

/// `tracing` output goes to `app.log` next to the recorder diagnostics that
/// "Open logs" reveals; stderr is the fallback when the file cannot open.
fn init_logging(data_dir: &std::path::Path) {
    let path = data_dir.join("app.log");
    let open = |path: &std::path::Path| {
        std::fs::create_dir_all(data_dir)?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    };
    match open(&path) {
        Ok(file) => {
            let writer = RotatingLog {
                path,
                file,
                written: 0,
            };
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(writer))
                .init();
        }
        Err(error) => {
            tracing_subscriber::fmt::init();
            tracing::warn!(%error, "file logging unavailable; logging to stderr");
        }
    }
}

struct RotatingLog {
    path: PathBuf,
    file: std::fs::File,
    /// Bytes in the current file; seeded lazily from metadata on first write.
    written: u64,
}

impl std::io::Write for RotatingLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.written == 0 {
            self.written = self.file.metadata().map(|meta| meta.len()).unwrap_or(0) + 1;
        }
        if self.written.saturating_add(buf.len() as u64) > LOG_LIMIT_BYTES {
            let _ = std::fs::rename(&self.path, self.path.with_extension("log.old"));
            self.file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            self.written = 1;
        }
        let count = self.file.write(buf)?;
        self.written += count as u64;
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}
