// SPDX-License-Identifier: GPL-3.0-or-later

//! Mixes the audio sources on the shared capture clock.
//!
//! Each source's samples are placed by their capture time. Every 20 ms the
//! mixer takes everything up to 100 ms ago from all sources, filling gaps with
//! silence, so a source that is silent, absent (no game running, no
//! microphone) or briefly late never stalls the others, and audio timestamps
//! follow the same clock as video.

use std::collections::VecDeque;
use std::sync::mpsc::Sender;
use std::time::Duration;

use crate::packet::Packet;
use crate::platform::now_100ns;
use crate::session::Message;

pub const RATE: i64 = 48_000;
const INTERVAL: Duration = Duration::from_millis(20);
/// How far the mixer trails real time, so late packets still land.
const LATENCY: i64 = RATE / 10;
/// Timestamp jitter treated as contiguous rather than a gap.
const JITTER: i64 = RATE / 100;
/// How far a source may run ahead of the shared clock before it is pulled
/// back: device clocks drift from it by tens of ppm, which adds up over a
/// raid night.
const AHEAD: i64 = RATE / 20;

/// Mix `sources` tracks until the main thread is gone. `read` moves waiting
/// samples into the tracks; `encode` takes interleaved stereo samples with
/// their time and duration in 100 ns.
pub fn run(
    sources: usize,
    sender: Sender<Message>,
    mut read: impl FnMut(&mut [Track]),
    mut encode: impl FnMut(&[f32], i64, i64, &mut Vec<Packet>) -> Result<(), String>,
) -> Result<(), String> {
    let mut tracks: Vec<Track> = (0..sources).map(|_| Track::default()).collect();
    let mut mixed_until = samples(now_100ns()) - LATENCY;
    let mut mix = Vec::new();
    let mut packets = Vec::new();
    loop {
        std::thread::sleep(INTERVAL);
        read(&mut tracks);
        let target = samples(now_100ns()) - LATENCY;
        if target - mixed_until > RATE {
            // Stalled for over a second: skip ahead rather than catch up.
            mixed_until = target - RATE / 10;
        }
        let frames = target - mixed_until;
        if frames <= 0 {
            continue;
        }
        mix.clear();
        mix.resize(frames as usize * 2, 0f32);
        for track in &mut tracks {
            track.mix_into(mixed_until, &mut mix);
        }
        for value in &mut mix {
            *value = value.clamp(-1.0, 1.0);
        }
        let pts = mixed_until * 10_000_000 / RATE;
        encode(&mix, pts, frames * 10_000_000 / RATE, &mut packets)?;
        for packet in packets.drain(..) {
            if sender.send(Message::Packet(packet)).is_err() {
                return Ok(());
            }
        }
        mixed_until = target;
    }
}

/// A time on the capture clock as a sample index.
pub fn samples(time: i64) -> i64 {
    time * RATE / 10_000_000
}

/// One source's samples waiting to be mixed.
#[derive(Default)]
pub struct Track {
    /// Sample index of `samples[0]` on the shared clock.
    start: i64,
    samples: VecDeque<[f32; 2]>,
}

impl Track {
    /// Append interleaved stereo frames captured at sample index `at`.
    pub fn push(&mut self, frames: &[f32], at: i64) {
        let end = self.start + self.samples.len() as i64;
        if self.samples.is_empty() {
            self.start = at;
        } else if at > end + JITTER {
            let gap = (at - end).min(RATE) as usize;
            self.samples.extend(std::iter::repeat_n([0.0; 2], gap));
        } else if at < end - AHEAD {
            let back = ((end - at) as usize).min(self.samples.len());
            self.samples.truncate(self.samples.len() - back);
        }
        self.samples
            .extend(frames.chunks_exact(2).map(|pair| [pair[0], pair[1]]));
        // A clock running ahead must not grow the buffer without bound.
        let excess = self.samples.len().saturating_sub(RATE as usize * 2);
        self.samples.drain(..excess);
        self.start += excess as i64;
    }

    /// Add this source's samples for `[from, from + mix.len() / 2)` to `mix`.
    fn mix_into(&mut self, from: i64, mix: &mut [f32]) {
        let stale = (from - self.start).clamp(0, self.samples.len() as i64) as usize;
        self.samples.drain(..stale);
        self.start += stale as i64;
        let offset = (self.start - from).max(0) as usize;
        for index in offset..mix.len() / 2 {
            let Some([left, right]) = self.samples.pop_front() else {
                break;
            };
            mix[index * 2] += left;
            mix[index * 2 + 1] += right;
            self.start += 1;
        }
    }
}
