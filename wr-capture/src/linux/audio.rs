// SPDX-License-Identifier: GPL-3.0-or-later

//! PulseAudio sources and FFmpeg's AAC encoder around the shared mixer.

use std::ffi::CString;
use std::sync::Arc;
use std::sync::mpsc::Sender;

use super::{ffi, now_100ns};
use crate::mixer::{self, RATE};
use crate::packet::Packet;
use crate::session::{Message, Shared};
use crate::{AudioSource, Options};

const AAC_FRAME: usize = 1_024;
const AAC_BITRATE: u32 = 160_000;

pub fn run(options: &Options, _shared: &Shared, sender: Sender<Message>) -> Result<(), String> {
    let pulse = unsafe { ffi::wrc_pulse_new() };
    for source in &options.audio {
        let name = match source {
            AudioSource::DefaultInput => "@DEFAULT_SOURCE@",
            AudioSource::Device(name) => name,
            // Screen sharing does not tell which process draws the picture.
            AudioSource::DefaultOutput | AudioSource::App => "@DEFAULT_MONITOR@",
        };
        let name = CString::new(name).map_err(|error| error.to_string())?;
        if unsafe { ffi::wrc_pulse_add(pulse, name.as_ptr(), RATE as u32) } < 0 {
            return Err("too many audio sources".into());
        }
    }
    let mut encoder = Encoder::open()?;
    mixer::run(
        options.audio.len(),
        sender,
        |tracks| {
            unsafe { ffi::wrc_pulse_poll(pulse) };
            for (index, track) in tracks.iter_mut().enumerate() {
                let (mut samples, mut frames, mut age) = (std::ptr::null(), 0, 0);
                while unsafe {
                    ffi::wrc_pulse_read(pulse, index as i32, &mut samples, &mut frames, &mut age)
                } {
                    let samples = unsafe { std::slice::from_raw_parts(samples, frames * 2) };
                    track.push(samples, mixer::samples(now_100ns() - age * 10));
                }
            }
        },
        |mix, pts, _duration, packets| encoder.encode(mix, mixer::samples(pts), packets),
    )
}

pub fn list_devices() {
    if !unsafe { ffi::wrc_pulse_list() } {
        eprintln!("cannot reach the sound server");
        std::process::exit(1);
    }
}

/// Collects the mix into the encoder's fixed frame size.
struct Encoder {
    aac: *mut ffi::Aac,
    waiting: Vec<f32>,
    /// Sample index of `waiting[0]`.
    start: i64,
}

impl Encoder {
    fn open() -> Result<Self, String> {
        let aac = unsafe { ffi::wrc_aac_open(RATE as u32, AAC_BITRATE) };
        if aac.is_null() {
            return Err("the AAC encoder is missing".into());
        }
        Ok(Self {
            aac,
            waiting: Vec::new(),
            start: 0,
        })
    }

    fn encode(&mut self, mix: &[f32], at: i64, packets: &mut Vec<Packet>) -> Result<(), String> {
        let end = self.start + self.waiting.len() as i64 / 2;
        // The mixer skipped ahead after a stall.
        if (at - end).abs() > RATE / 100 {
            self.waiting.clear();
        }
        if self.waiting.is_empty() {
            self.start = at;
        }
        self.waiting.extend_from_slice(mix);
        let mut used = 0;
        for frame in self.waiting.chunks_exact(AAC_FRAME * 2) {
            if !unsafe { ffi::wrc_aac_encode(self.aac, frame.as_ptr(), self.start) } {
                return Err("the AAC encoder failed".into());
            }
            self.start += AAC_FRAME as i64;
            used += frame.len();
            let mut packet = ffi::Packet::default();
            while unsafe { ffi::wrc_aac_packet(self.aac, &mut packet) } {
                packets.push(Packet {
                    video: false,
                    key: true,
                    pts: packet.pts * 10_000_000 / RATE,
                    data: Arc::new(unsafe { packet.to_vec() }),
                });
            }
        }
        self.waiting.drain(..used);
        Ok(())
    }
}
