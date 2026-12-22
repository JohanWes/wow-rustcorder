// SPDX-License-Identifier: GPL-3.0-or-later

//! The replay buffer and the recording, driven by the app's requests.
//!
//! Encoded packets stay in RAM for `keep` plus one GOP. A recording starts
//! with the buffered packets from the keyframe at or before the requested
//! lead-in and goes on with the live ones, so one file holds both.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;

use serde_json::{Value, json};

use crate::mp4::Mp4Writer;
use crate::packet::{Packet, VideoCodec};

const MS: i64 = 10_000;
/// Twice the GOP length the encoder is asked for.
const MAX_GOP: i64 = 4 * 10_000_000;

struct Recording {
    /// `None` once a write failed; what is on disk still plays.
    writer: Option<Mp4Writer<BufWriter<File>>>,
    path: PathBuf,
}

pub struct Router {
    codec: VideoCodec,
    size: (u32, u32),
    audio: bool,
    keep: i64,
    dir: PathBuf,
    ring: VecDeque<Packet>,
    /// Times of the video keyframes still in `ring`, oldest first.
    keys: VecDeque<i64>,
    recording: Option<Recording>,
    /// Set when a keyframe is wanted soon; the video thread clears it.
    pub want_keyframe: bool,
}

impl Router {
    pub fn new(
        codec: VideoCodec,
        size: (u32, u32),
        audio: bool,
        keep_seconds: u32,
        dir: PathBuf,
    ) -> Self {
        Self {
            codec,
            size,
            audio,
            keep: i64::from(keep_seconds) * 1_000 * MS,
            dir,
            ring: VecDeque::new(),
            keys: VecDeque::new(),
            recording: None,
            want_keyframe: false,
        }
    }

    /// Answer one request line. `now` is the capture clock, `unix_ms` names
    /// the file.
    pub fn request(&mut self, request: &Value, now: i64, unix_ms: i64) -> Value {
        let result = match request["name"].as_str().unwrap_or("") {
            "start-recording" => {
                let lead_in = request["data"]["lead_in_ms"].as_i64().unwrap_or(0).max(0);
                self.start(now, lead_in * MS, unix_ms)
                    .map(|lead_in| (lead_in / MS).to_string())
            }
            "stop-recording" => self.stop(),
            _ => Err("unknown request".to_string()),
        };
        let (result, data) = match result {
            Ok(data) => ("ok", data),
            Err(message) => ("error", message),
        };
        json!({ "id": request["id"].as_i64().unwrap_or(0), "result": result, "data": data })
    }

    /// Route one encoded packet.
    pub fn push(&mut self, packet: Packet) {
        if let Some(recording) = &mut self.recording {
            recording.write(&packet);
        }
        self.remember(packet);
    }

    /// Complete whatever is open; called on exit.
    pub fn finish(&mut self) {
        if self.recording.is_some()
            && let Err(message) = self.stop()
        {
            eprintln!("{message}");
        }
    }

    /// Open a recording and return how much of it lies before `now`. Without
    /// a buffered keyframe the file starts at the next one.
    fn start(&mut self, now: i64, lead_in: i64, unix_ms: i64) -> Result<i64, String> {
        if self.recording.is_some() {
            return Err("a recording is already running".into());
        }
        let path = self.dir.join(format!("Video_{unix_ms}.mp4"));
        let writer = Mp4Writer::create(&path, self.codec, self.size, self.audio)
            .map_err(|error| format!("cannot create the recording: {error}"))?;
        let mut recording = Recording {
            writer: Some(writer),
            path,
        };
        let from = self
            .keys
            .iter()
            .rev()
            .find(|&&key| key <= now - lead_in)
            .or(self.keys.front())
            .copied();
        match from {
            Some(from) => self
                .ring
                .iter()
                .skip_while(|packet| !(packet.is_keyframe() && packet.pts == from))
                .for_each(|packet| recording.write(packet)),
            None => self.want_keyframe = true,
        }
        self.recording = Some(recording);
        Ok(from.map_or(0, |from| (now - from).max(0)))
    }

    fn stop(&mut self) -> Result<String, String> {
        let recording = self.recording.take().ok_or("no recording is running")?;
        if let Some(writer) = recording.writer
            && let Err(error) = writer.finish()
        {
            eprintln!("cannot complete the recording: {error}");
        }
        Ok(recording.path.display().to_string())
    }

    /// Keep the packet, then drop whole GOPs once the next one alone covers
    /// the buffer length.
    fn remember(&mut self, packet: Packet) {
        let newest = packet.pts;
        if packet.is_keyframe() {
            self.keys.push_back(packet.pts);
        }
        // Trimming needs keyframes; ask for one if the encoder ignored the
        // 2 s GOP setting, or the ring would grow without bound.
        if packet.video && self.keys.back().is_none_or(|key| newest - key > MAX_GOP) {
            self.want_keyframe = true;
        }
        self.ring.push_back(packet);
        while self.keys.len() >= 2 && self.keys[1] <= newest - self.keep {
            self.keys.pop_front();
            while self
                .ring
                .front()
                .is_some_and(|front| !(front.is_keyframe() && front.pts == self.keys[0]))
            {
                self.ring.pop_front();
            }
        }
    }
}

impl Recording {
    fn write(&mut self, packet: &Packet) {
        if let Some(writer) = &mut self.writer
            && let Err(error) = writer.write(packet)
        {
            eprintln!("write to {} failed: {error}", self.path.display());
            self.writer = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SECOND: i64 = 10_000_000;

    fn router(name: &str, keep: u32) -> Router {
        let dir = std::env::temp_dir().join(format!("wr-capture-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Router::new(VideoCodec::Av1, (64, 64), false, keep, dir)
    }

    /// One frame per 100 ms, a keyframe every second.
    fn frame(index: i64) -> Packet {
        Packet {
            video: true,
            key: index % 10 == 0,
            pts: index * SECOND / 10,
            data: Arc::new(vec![0x32, 1, index as u8]),
        }
    }

    fn start(router: &mut Router, now: i64, lead_in_ms: i64) -> Value {
        let data = json!({ "lead_in_ms": lead_in_ms });
        router.request(
            &json!({ "id": 1, "name": "start-recording", "data": data }),
            now,
            7,
        )
    }

    fn stop(router: &mut Router) -> Value {
        router.request(&json!({ "id": 2, "name": "stop-recording" }), 0, 7)
    }

    #[test]
    fn buffer_keeps_whole_gops_covering_its_length() {
        let mut router = router("ring", 3);
        (0..100).for_each(|index| router.push(frame(index)));
        // Newest is 9.9 s; 3 s back is 6.9 s, so the GOP from 6 s stays.
        assert_eq!(router.ring.front().unwrap().pts, 6 * SECOND);
        assert_eq!(router.keys, [6, 7, 8, 9].map(|key| key * SECOND));
    }

    #[test]
    fn one_file_holds_the_lead_in_and_the_live_packets() {
        let mut router = router("single", 30);
        (0..55).for_each(|index| router.push(frame(index)));
        // 2 s before 5.5 s is 3.5 s: the file starts at the 3 s keyframe.
        let reply = start(&mut router, 55 * SECOND / 10, 2_000);
        assert_eq!(
            (&reply["result"], &reply["data"]),
            (&json!("ok"), &json!("2500"))
        );
        assert_eq!(start(&mut router, 0, 0)["result"], "error");
        (55..80).for_each(|index| router.push(frame(index)));
        let reply = stop(&mut router);
        assert_eq!(reply["result"], "ok");
        assert_eq!(stop(&mut router)["result"], "error");

        let bytes = std::fs::read(reply["data"].as_str().unwrap()).unwrap();
        let frames: Vec<u8> = bytes
            .windows(3)
            .filter(|window| window[..2] == [0x32, 1])
            .map(|window| window[2])
            .collect();
        assert_eq!(frames, (30..80).collect::<Vec<u8>>());
    }

    #[test]
    fn a_start_before_any_video_waits_for_the_first_keyframe() {
        let mut router = router("empty", 30);
        assert_eq!(start(&mut router, SECOND, 5_000)["data"], "0");
        assert!(router.want_keyframe);
        router.push(frame(9));
        router.push(frame(10));
        let path = stop(&mut router)["data"].as_str().unwrap().to_string();
        assert!(std::fs::metadata(path).unwrap().len() > 500);
    }
}
