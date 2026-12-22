// SPDX-License-Identifier: GPL-3.0-or-later

//! Thread layout: the video thread captures and encodes at a fixed frame
//! rate, the audio thread mixes and encodes, a reader thread turns stdin lines
//! into requests, and the main thread owns the router and writes replies.

use std::io::{BufRead, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::Options;
use crate::packet::Packet;
use crate::platform::{self, now_100ns};
use crate::router::Router;

pub enum Message {
    /// Video is set up; frames of this size follow.
    Ready((u32, u32)),
    Packet(Packet),
    Request(Value),
    /// stdin closed: the app wants us gone.
    Quit,
    /// A thread failed for good.
    Fatal(Failure),
}

/// Why the process ends: its exit code and the message for the log.
pub struct Failure {
    pub code: i32,
    pub message: String,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { code: 1, message }
    }
}

/// State the main thread shares with the capture threads.
#[derive(Default)]
pub struct Shared {
    /// The router wants the next video frame to be a keyframe.
    pub keyframe: AtomicBool,
    /// Process id of the captured window, 0 while there is none; app-only
    /// audio follows it.
    #[cfg(windows)]
    pub target_pid: AtomicU32,
    pub frames: FrameStats,
}

/// A platform's capture source and encoder.
pub trait Video {
    fn size(&self) -> (u32, u32);

    /// Take the newest frame; false if none came since the last one.
    fn poll(&mut self) -> Result<bool, String>;

    /// Encode the last frame taken, again if it already was.
    fn encode(
        &mut self,
        pts: i64,
        duration: i64,
        keyframe: bool,
        packets: &mut Vec<Packet>,
    ) -> Result<(), String>;
}

pub fn run(options: Options) -> i32 {
    if let Err(message) = platform::init() {
        eprintln!("{message}");
        return 1;
    }
    if let Err(error) = std::fs::create_dir_all(&options.dir) {
        eprintln!("cannot create {}: {error}", options.dir.display());
        return 1;
    }
    now_100ns();
    let shared = Arc::new(Shared::default());
    let (sender, receiver) = mpsc::channel();

    spawn(sender.clone(), {
        let (options, shared) = (options.clone(), shared.clone());
        move |sender| {
            let mut video = platform::open_video(&options, &shared)?;
            let _ = sender.send(Message::Ready(video.size()));
            pace(&mut video, options.fps, &shared, sender)?;
            Ok(())
        }
    });
    std::thread::spawn({
        let sender = sender.clone();
        move || read_requests(sender)
    });

    let mut router = None;
    // A start that came before the video was set up.
    let mut early_start = None;
    let code = loop {
        match receiver.recv() {
            Ok(Message::Ready(size)) => {
                if !options.audio.is_empty() {
                    let (options, shared) = (options.clone(), shared.clone());
                    spawn(sender.clone(), move |sender| {
                        platform::run_audio(&options, &shared, sender)
                            .map_err(|message| format!("audio: {message}").into())
                    });
                }
                std::thread::spawn({
                    let shared = shared.clone();
                    move || platform::log_stats(&shared)
                });
                let router = router.insert(Router::new(
                    options.codec,
                    size,
                    !options.audio.is_empty(),
                    options.replay_seconds,
                    options.dir.clone(),
                ));
                if let Some(request) = early_start.take() {
                    reply(&router.request(&request, now_100ns(), unix_ms()));
                }
            }
            Ok(Message::Packet(packet)) => {
                if let Some(router) = &mut router {
                    router.push(packet);
                }
            }
            Ok(Message::Request(request)) => match &mut router {
                Some(router) => reply(&router.request(&request, now_100ns(), unix_ms())),
                None if request["name"] == "start-recording" => early_start = Some(request),
                None => {
                    early_start = None;
                    reply(&json!({
                        "id": request["id"], "result": "error", "data": "capture has not started"
                    }));
                }
            },
            Ok(Message::Quit) | Err(_) => break 0,
            Ok(Message::Fatal(failure)) => {
                eprintln!("{}", failure.message);
                break failure.code;
            }
        }
        if let Some(router) = &mut router
            && std::mem::take(&mut router.want_keyframe)
        {
            shared.keyframe.store(true, Ordering::Relaxed);
        }
    };
    if let Some(router) = &mut router {
        router.finish();
    }
    code
}

fn reply(line: &Value) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

/// Encode one frame per tick, so the stream never stalls and timestamps stay
/// exact.
fn pace(
    video: &mut impl Video,
    fps: u32,
    shared: &Shared,
    sender: Sender<Message>,
) -> Result<(), String> {
    let fps = i64::from(fps);
    let start = now_100ns();
    let mut index: i64 = 0;
    let mut packets = Vec::new();
    let mut fresh = false;
    loop {
        let mut due = start + index * 10_000_000 / fps;
        let now = now_100ns();
        if due > now {
            std::thread::sleep(Duration::from_nanos((due - now) as u64 * 100));
        } else if now - due > 20_000_000 / fps {
            // Fell more than two frames behind: drop the missed ticks.
            let caught_up = (now - start) * fps / 10_000_000;
            shared.frames.dropped(caught_up - index);
            index = caught_up;
            due = start + index * 10_000_000 / fps;
        }
        // A game drawing at the recording's rate can deliver right around the
        // tick; without waiting for the late ones every other frame would be
        // repeated and the next one lost.
        let patience = if fresh { due + 2_500_000 / fps } else { due };
        fresh = video.poll()?;
        while !fresh && now_100ns() < patience {
            std::thread::sleep(Duration::from_millis(1));
            fresh = video.poll()?;
        }
        let work = Instant::now();
        let keyframe = shared.keyframe.swap(false, Ordering::Relaxed);
        video.encode(due, 10_000_000 / fps, keyframe, &mut packets)?;
        shared.frames.encoded(fresh, work.elapsed());
        for packet in packets.drain(..) {
            if sender.send(Message::Packet(packet)).is_err() {
                return Ok(());
            }
        }
        index += 1;
    }
}

/// Run a capture thread; its error ends the process.
fn spawn(
    sender: Sender<Message>,
    body: impl FnOnce(Sender<Message>) -> Result<(), Failure> + Send + 'static,
) {
    std::thread::spawn(move || {
        platform::init_thread();
        if let Err(failure) = body(sender.clone()) {
            let _ = sender.send(Message::Fatal(failure));
        }
    });
}

fn read_requests(sender: Sender<Message>) {
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        match serde_json::from_str::<Value>(&line) {
            Ok(request) => {
                if sender.send(Message::Request(request)).is_err() {
                    return;
                }
            }
            Err(error) => eprintln!("ignored a malformed request: {error}"),
        }
    }
    let _ = sender.send(Message::Quit);
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// Encode-loop counters since the last `stats` line.
#[derive(Default)]
pub struct FrameStats {
    /// Ticks that had a new frame from the game.
    fresh: AtomicU32,
    /// Ticks that repeated the previous frame (or black): the game drew
    /// slower than the recording rate, or capture stalled.
    repeated: AtomicU32,
    /// Ticks skipped because the loop fell behind.
    dropped: AtomicU32,
    work_us: AtomicU64,
    worst_us: AtomicU64,
}

impl FrameStats {
    fn encoded(&self, fresh: bool, work: Duration) {
        let counter = if fresh { &self.fresh } else { &self.repeated };
        counter.fetch_add(1, Ordering::Relaxed);
        let us = work.as_micros() as u64;
        self.work_us.fetch_add(us, Ordering::Relaxed);
        self.worst_us.fetch_max(us, Ordering::Relaxed);
    }

    fn dropped(&self, ticks: i64) {
        self.dropped.fetch_add(ticks as u32, Ordering::Relaxed);
    }

    pub fn line(&self) -> String {
        let fresh = self.fresh.swap(0, Ordering::Relaxed);
        let repeated = self.repeated.swap(0, Ordering::Relaxed);
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        let work_us = self.work_us.swap(0, Ordering::Relaxed);
        let worst_us = self.worst_us.swap(0, Ordering::Relaxed);
        let average = work_us as f64 / f64::from((fresh + repeated).max(1)) / 1000.0;
        format!(
            "fresh={fresh} repeated={repeated} dropped={dropped} work_ms_avg={average:.2} work_ms_max={:.2}",
            worst_us as f64 / 1000.0
        )
    }
}
