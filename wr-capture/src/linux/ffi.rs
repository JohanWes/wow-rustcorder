// SPDX-License-Identifier: GPL-3.0-or-later

//! `shim.h` in Rust.

use std::ffi::{CStr, c_char, c_int};

pub const MAX_PLANES: usize = 4;
const MAX_MODIFIERS: usize = 64;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Format {
    pub fourcc: u32,
    pub count: u32,
    pub modifiers: [u64; MAX_MODIFIERS],
}

impl Default for Format {
    fn default() -> Self {
        Self {
            fourcc: 0,
            count: 0,
            modifiers: [0; MAX_MODIFIERS],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Frame {
    pub fourcc: u32,
    pub planes: u32,
    pub fds: [i32; MAX_PLANES],
    pub offsets: [u32; MAX_PLANES],
    pub strides: [u32; MAX_PLANES],
    pub modifier: u64,
    pub has_modifier: bool,
    pub width: i32,
    pub height: i32,
    pub crop_x: i32,
    pub crop_y: i32,
    pub crop_width: i32,
    pub crop_height: i32,
}

#[repr(C)]
pub struct Packet {
    data: *const u8,
    size: usize,
    pub pts: i64,
    pub key: bool,
}

impl Default for Packet {
    fn default() -> Self {
        Self {
            data: std::ptr::null(),
            size: 0,
            pts: 0,
            key: false,
        }
    }
}

impl Packet {
    /// A copy of the packet's bytes.
    ///
    /// # Safety
    /// The call that filled this packet must be the latest one on its encoder.
    pub unsafe fn to_vec(&self) -> Vec<u8> {
        if self.size == 0 {
            return Vec::new();
        }
        unsafe { std::slice::from_raw_parts(self.data, self.size) }.to_vec()
    }
}

#[repr(C)]
pub struct Capture {
    _opaque: [u8; 0],
}

#[repr(C)]
pub struct Video {
    _opaque: [u8; 0],
}

#[repr(C)]
pub struct Pulse {
    _opaque: [u8; 0],
}

#[repr(C)]
pub struct Aac {
    _opaque: [u8; 0],
}

unsafe extern "C" {
    pub fn wrc_capture_open(
        fd: c_int,
        node: u32,
        max_fps: u32,
        formats: *const Format,
        count: usize,
        error: *mut c_char,
        error_size: usize,
    ) -> *mut Capture;
    pub fn wrc_capture_take(capture: *mut Capture, frame: *mut Frame) -> c_int;

    pub fn wrc_video_open(error: *mut c_char, error_size: usize) -> *mut Video;
    pub fn wrc_video_formats(video: *mut Video, formats: *mut Format, max: usize) -> usize;
    pub fn wrc_video_start(
        video: *mut Video,
        codec: c_int,
        width: *mut u32,
        height: *mut u32,
        fps: u32,
        kbps: u32,
        error: *mut c_char,
        error_size: usize,
    ) -> bool;
    pub fn wrc_video_encode(
        video: *mut Video,
        frame: *const Frame,
        pts: i64,
        keyframe: bool,
        error: *mut c_char,
        error_size: usize,
    ) -> bool;
    pub fn wrc_video_packet(video: *mut Video, packet: *mut Packet) -> bool;
    pub fn wrc_video_name(video: *mut Video) -> *const c_char;

    pub fn wrc_pulse_new() -> *mut Pulse;
    pub fn wrc_pulse_add(pulse: *mut Pulse, name: *const c_char, rate: u32) -> c_int;
    pub fn wrc_pulse_poll(pulse: *mut Pulse);
    pub fn wrc_pulse_read(
        pulse: *mut Pulse,
        index: c_int,
        samples: *mut *const f32,
        frames: *mut usize,
        age_us: *mut i64,
    ) -> bool;
    pub fn wrc_pulse_list() -> bool;

    pub fn wrc_aac_open(rate: u32, bitrate: u32) -> *mut Aac;
    pub fn wrc_aac_encode(aac: *mut Aac, samples: *const f32, pts: i64) -> bool;
    pub fn wrc_aac_packet(aac: *mut Aac, packet: *mut Packet) -> bool;
}

/// Call `body` with a message buffer; what it wrote there is the error when it
/// returns `None`.
pub fn with_error<T>(body: impl FnOnce(*mut c_char, usize) -> Option<T>) -> Result<T, String> {
    let mut message = [0u8; 256];
    body(message.as_mut_ptr().cast(), message.len()).ok_or_else(|| {
        CStr::from_bytes_until_nul(&message)
            .map(|text| text.to_string_lossy().into_owned())
            .unwrap_or_default()
    })
}
