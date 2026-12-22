// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows: Windows Graphics Capture, Media Foundation encoders and WASAPI.

mod audio;
mod capture;
mod convert;
mod encoder;
mod stats;

use std::sync::OnceLock;

use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};

pub use audio::{list_devices as list_audio_devices, run as run_audio};
pub use capture::open as open_video;
pub use stats::run as log_stats;

pub fn init() -> Result<(), String> {
    init_thread();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(fail("start Media Foundation"))
    }
}

pub fn init_thread() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// 100 ns ticks since the first call, from the QPC clock that both Windows
/// Graphics Capture and WASAPI timestamps use.
pub fn now_100ns() -> i64 {
    qpc_100ns() - *START.get_or_init(qpc_100ns)
}

static START: OnceLock<i64> = OnceLock::new();

/// QPC converted to 100 ns units: the scale of WASAPI's QPC positions.
pub fn qpc_100ns() -> i64 {
    let mut counter = 0;
    let mut frequency = 0;
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    (i128::from(counter) * 10_000_000 / i128::from(frequency.max(1))) as i64
}

/// The clock's origin in absolute `qpc_100ns` units.
pub fn clock_origin() -> i64 {
    now_100ns();
    *START.get().expect("initialized above")
}

/// Turn a Windows error into "what: error".
pub fn fail(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |error| format!("{what}: {error}")
}
