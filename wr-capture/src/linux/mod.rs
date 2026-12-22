// SPDX-License-Identifier: GPL-3.0-or-later

//! Linux: the desktop portal's screen cast over PipeWire, VAAPI encoders and
//! PulseAudio.

mod audio;
mod ffi;
mod portal;
mod video;

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::session::Shared;

pub use audio::{list_devices as list_audio_devices, run as run_audio};
pub use video::open as open_video;

const STATS_INTERVAL: Duration = Duration::from_secs(30);

pub fn init() -> Result<(), String> {
    // Ctrl+C in a terminal reaches this process too; the app ends it by
    // closing stdin, so an open recording is completed first.
    unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    Ok(())
}

pub fn init_thread() {}

/// 100 ns ticks since the first call, the one clock everything is stamped with.
pub fn now_100ns() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    (START.get_or_init(Instant::now).elapsed().as_nanos() / 100) as i64
}

pub fn log_stats(shared: &Shared) {
    loop {
        std::thread::sleep(STATS_INTERVAL);
        eprintln!("stats {}", shared.frames.line());
    }
}
