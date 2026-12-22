// SPDX-License-Identifier: GPL-3.0-or-later

//! The shared screen as a stream of encoded frames.

use std::ffi::CStr;
use std::os::fd::IntoRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::ffi;
use super::portal::{self, ScreenShare};
use crate::Options;
use crate::packet::{Packet, VideoCodec};
use crate::session::{Failure, Shared, Video};

/// How long the compositor may take to deliver the first frame.
const FIRST_FRAME: Duration = Duration::from_secs(10);

pub struct LinuxVideo {
    _share: ScreenShare,
    capture: *mut ffi::Capture,
    video: *mut ffi::Video,
    size: (u32, u32),
    /// The newest frame, until it is encoded.
    frame: Option<ffi::Frame>,
}

pub fn open(options: &Options, _shared: &Arc<Shared>) -> Result<LinuxVideo, Failure> {
    let share = portal::open(options.token_file.as_deref(), options.cursor)?;
    let video = ffi::with_error(|error, size| {
        let video = unsafe { ffi::wrc_video_open(error, size) };
        (!video.is_null()).then_some(video)
    })?;
    let mut formats = [ffi::Format::default(); 4];
    let count = unsafe { ffi::wrc_video_formats(video, formats.as_mut_ptr(), formats.len()) };
    // Up to twice the recording rate: a compositor that throttles to exactly
    // that rate skips frames whenever the two clocks drift.
    let max_fps = options.fps * 2;
    let remote = share
        .remote
        .try_clone()
        .map_err(|error| error.to_string())?;
    let capture = ffi::with_error(|error, size| {
        let formats = formats.as_ptr();
        let capture = unsafe {
            ffi::wrc_capture_open(
                remote.into_raw_fd(),
                share.node,
                max_fps,
                formats,
                count,
                error,
                size,
            )
        };
        (!capture.is_null()).then_some(capture)
    })?;

    let deadline = Instant::now() + FIRST_FRAME;
    let first = loop {
        if let Some(frame) = take(capture)? {
            break frame;
        }
        if Instant::now() > deadline {
            return Err("the shared screen delivers no frames".to_string().into());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let native = (first.crop_width as u32, first.crop_height as u32);
    let (mut width, mut height) = options.size.unwrap_or(native);
    let codec = match options.codec {
        VideoCodec::H264 => 0,
        VideoCodec::Hevc => 1,
        VideoCodec::Av1 => 2,
    };
    ffi::with_error(|error, size| {
        unsafe {
            ffi::wrc_video_start(
                video,
                codec,
                &mut width,
                &mut height,
                options.fps,
                options.bitrate_kbps,
                error,
                size,
            )
        }
        .then_some(())
    })?;
    let name = unsafe { CStr::from_ptr(ffi::wrc_video_name(video)) }.to_string_lossy();
    eprintln!(
        "encoding {width}x{height} at {} fps with {name}, modifier {:#x}, {} planes",
        options.fps, first.modifier, first.planes
    );
    // The app waits for this line before it calls the capture started.
    eprintln!("pipewire negotiation finished");
    Ok(LinuxVideo {
        _share: share,
        capture,
        video,
        size: (width, height),
        frame: Some(first),
    })
}

/// The newest captured frame, if there is one nobody took yet.
fn take(capture: *mut ffi::Capture) -> Result<Option<ffi::Frame>, String> {
    let mut frame = ffi::Frame::default();
    match unsafe { ffi::wrc_capture_take(capture, &mut frame) } {
        0 => Ok(None),
        1 => Ok(Some(frame)),
        _ => Err("the screen share ended".into()),
    }
}

impl Video for LinuxVideo {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn poll(&mut self) -> Result<bool, String> {
        // A newer frame invalidates the one before it.
        if let Some(frame) = take(self.capture)? {
            self.frame = Some(frame);
        }
        Ok(self.frame.is_some())
    }

    fn encode(
        &mut self,
        pts: i64,
        _duration: i64,
        keyframe: bool,
        packets: &mut Vec<Packet>,
    ) -> Result<(), String> {
        let frame = self.frame.take();
        let pointer = frame.as_ref().map_or(std::ptr::null(), |frame| frame);
        ffi::with_error(|error, size| {
            unsafe { ffi::wrc_video_encode(self.video, pointer, pts / 10, keyframe, error, size) }
                .then_some(())
        })?;
        let mut packet = ffi::Packet::default();
        while unsafe { ffi::wrc_video_packet(self.video, &mut packet) } {
            packets.push(Packet {
                video: true,
                key: packet.key,
                pts: packet.pts * 10,
                data: Arc::new(unsafe { packet.to_vec() }),
            });
        }
        Ok(())
    }
}
