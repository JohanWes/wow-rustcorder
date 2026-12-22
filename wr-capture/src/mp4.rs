// SPDX-License-Identifier: GPL-3.0-or-later

//! MP4 writer for one video track and an optional AAC track, laid out so the
//! file survives a crash and still ends up as an ordinary MP4.
//!
//! While recording, the file is a fragmented MP4: a `moov` without samples,
//! then one `moof` + `mdat` per GOP. `finish` appends a normal `moov` with the
//! full sample tables and turns the placeholder in front of the first `moov`
//! into an `mdat` header that spans everything up to the new one. Nothing is
//! rewritten, and a file that never got that far plays as fragmented MP4.
//!
//! The encoders emit no B-frames, so decode and presentation times are equal.

use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use crate::packet::{Packet, VideoCodec};

const VIDEO_SCALE: u32 = 90_000;
const AUDIO_SCALE: u32 = 48_000;
const MOVIE_SCALE: u32 = 1_000;
const AAC_FRAME: u32 = 1_024;
const VIDEO: usize = 0;
const AUDIO: usize = 1;
/// A fragment normally ends at the next keyframe; this bounds it otherwise.
const MAX_FRAGMENT: i64 = 4 * 10_000_000;
const SYNC_SAMPLE: u32 = 0x0200_0000;
const DELTA_SAMPLE: u32 = 0x0101_0000;

const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;

pub struct Mp4Writer<W: Write + Seek> {
    out: W,
    /// Bytes written so far.
    at: u64,
    codec: VideoCodec,
    size: (u32, u32),
    /// Packet time of the file's first keyframe; everything is relative to it.
    base: Option<i64>,
    fragment_start: i64,
    fragments: u32,
    /// The video sample entry's codec configuration box.
    config: Vec<u8>,
    tracks: Vec<Track>,
    /// Where the placeholder for the final `mdat` header sits.
    placeholder: u64,
}

#[derive(Default)]
struct Track {
    /// Packets of the open fragment with their start in track ticks.
    waiting: Vec<(Packet, i64)>,
    /// Start of the first sample in track ticks.
    first: Option<i64>,
    /// End of the last written sample in track ticks.
    end: i64,
    sizes: Vec<u32>,
    /// Run-length coded sample durations: (samples, ticks).
    durations: Vec<(u32, u32)>,
    /// One-based numbers of the keyframes.
    keys: Vec<u32>,
    /// (file offset, samples) per chunk; a chunk is one fragment.
    chunks: Vec<(u64, u32)>,
}

struct Sample {
    data: Vec<u8>,
    duration: u32,
    key: bool,
}

impl Mp4Writer<BufWriter<File>> {
    pub fn create(
        path: &Path,
        codec: VideoCodec,
        size: (u32, u32),
        audio: bool,
    ) -> io::Result<Self> {
        let out = BufWriter::with_capacity(1 << 20, File::create(path)?);
        Ok(Self::new(out, codec, size, audio))
    }
}

impl<W: Write + Seek> Mp4Writer<W> {
    pub fn new(out: W, codec: VideoCodec, size: (u32, u32), audio: bool) -> Self {
        let tracks = if audio { 2 } else { 1 };
        Self {
            out,
            at: 0,
            codec,
            size,
            base: None,
            fragment_start: 0,
            fragments: 0,
            config: Vec::new(),
            tracks: (0..tracks).map(|_| Track::default()).collect(),
            placeholder: 0,
        }
    }

    /// Add one packet. The file starts at the first video keyframe; earlier
    /// packets are dropped, so every file decodes from its first frame.
    pub fn write(&mut self, packet: &Packet) -> io::Result<()> {
        let base = match self.base {
            Some(base) => base,
            None if packet.is_keyframe() => {
                self.start(&packet.data)?;
                self.fragment_start = packet.pts;
                *self.base.insert(packet.pts)
            }
            None => return Ok(()),
        };
        let track = if packet.video { VIDEO } else { AUDIO };
        if packet.pts < base || track >= self.tracks.len() {
            return Ok(());
        }
        let ticks = ticks(packet.pts - base, scale(track));
        if packet.video
            && !self.tracks[VIDEO].waiting.is_empty()
            && (packet.key || packet.pts - self.fragment_start >= MAX_FRAGMENT)
        {
            self.flush(Some(ticks))?;
            self.fragment_start = packet.pts;
        }
        self.tracks[track].waiting.push((packet.clone(), ticks));
        Ok(())
    }

    /// Write the last fragment and turn the file into an ordinary MP4.
    pub fn finish(mut self) -> io::Result<()> {
        if self.base.is_none() {
            return self.out.flush();
        }
        self.flush(None)?;
        let end = self.at;
        let moov = self.moov(true);
        self.put(&moov)?;
        self.out.flush()?;
        // The size field 1 announces the 64-bit size behind the type.
        let mut header = 1u32.to_be_bytes().to_vec();
        header.extend(b"mdat");
        header.extend((end - self.placeholder).to_be_bytes());
        self.out.seek(SeekFrom::Start(self.placeholder))?;
        self.out.write_all(&header)?;
        self.out.flush()
    }

    fn put(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.at += bytes.len() as u64;
        Ok(())
    }

    fn start(&mut self, keyframe: &[u8]) -> io::Result<()> {
        self.config = match self.codec {
            VideoCodec::H264 => atom(b"avcC", &avc_config(keyframe)),
            VideoCodec::Hevc => atom(b"hvcC", &hevc_config(keyframe)),
            VideoCodec::Av1 => atom(b"av1C", &av1_config(keyframe)),
        };
        let mut brands = b"isom\0\0\x02\0isomiso6mp41".to_vec();
        if self.codec == VideoCodec::Av1 {
            brands.extend(b"av01");
        }
        self.put(&atom(b"ftyp", &brands))?;
        self.placeholder = self.at;
        self.put(&atom(b"free", &[0; 8]))?;
        let moov = self.moov(false);
        self.put(&moov)
    }

    /// Write the waiting packets as one fragment. `next_video` is where the
    /// next video frame starts; `None` at the end of the file.
    fn flush(&mut self, next_video: Option<i64>) -> io::Result<()> {
        let codec = self.codec;
        let mut parts = Vec::new();
        for (index, track) in self.tracks.iter_mut().enumerate() {
            // An audio packet's duration is only known once the next one
            // arrived, so the newest one waits for the next fragment.
            let next = match (index, next_video) {
                (_, None) => None,
                (VIDEO, next) => next,
                _ => match track.waiting.last() {
                    Some(&(_, start)) => Some(start),
                    None => continue,
                },
            };
            let keep = usize::from(index == AUDIO && next.is_some());
            let count = track.waiting.len() - keep;
            let start = match track.waiting.first() {
                Some(&(_, start)) if count > 0 => start,
                _ => continue,
            };
            let starts: Vec<i64> = track.waiting.iter().map(|&(_, start)| start).collect();
            let samples: Vec<Sample> = track
                .waiting
                .drain(..count)
                .enumerate()
                .map(|(at, (packet, start))| {
                    let end = starts.get(at + 1).copied().or(next);
                    let duration = end.map_or_else(
                        || track.durations.last().map_or(AAC_FRAME, |last| last.1),
                        |end| (end - start).max(0) as u32,
                    );
                    Sample {
                        data: payload(&packet, codec),
                        duration,
                        key: packet.key,
                    }
                })
                .collect();
            parts.push((index, start, samples));
        }
        if parts.is_empty() {
            return Ok(());
        }
        self.fragments += 1;
        let header = moof(self.fragments, &parts);
        let bytes: usize = parts
            .iter()
            .flat_map(|(_, _, samples)| samples)
            .map(|sample| sample.data.len())
            .sum();
        self.put(&header)?;
        self.put(&(bytes as u32 + 8).to_be_bytes())?;
        self.put(b"mdat")?;
        for (index, start, samples) in parts {
            let offset = self.at;
            for sample in &samples {
                self.put(&sample.data)?;
            }
            self.tracks[index].record(start, offset, &samples);
        }
        // What is complete has to survive the process being killed.
        self.out.flush()
    }

    /// The movie header: with full sample tables, or announcing fragments.
    fn moov(&self, finished: bool) -> Vec<u8> {
        let duration = self
            .tracks
            .iter()
            .enumerate()
            .map(|(index, track)| rescale(track.end, scale(index)))
            .max()
            .unwrap_or(0);
        let duration = if finished { duration } else { 0 };
        let mut mvhd = vec![0; 8];
        mvhd.extend(MOVIE_SCALE.to_be_bytes());
        mvhd.extend((duration as u32).to_be_bytes());
        mvhd.extend([0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        mvhd.extend(MATRIX);
        mvhd.extend([0; 24]);
        mvhd.extend((self.tracks.len() as u32 + 1).to_be_bytes());
        let mut body = full(b"mvhd", 0, 0, &mvhd);
        for index in 0..self.tracks.len() {
            body.extend(self.trak(index, finished));
        }
        if !finished {
            let trex: Vec<u8> = (1..=self.tracks.len() as u32)
                .flat_map(|id| {
                    let fields = [id, 1, 0, 0, 0].map(u32::to_be_bytes).concat();
                    full(b"trex", 0, 0, &fields)
                })
                .collect();
            body.extend(atom(b"mvex", &trex));
        }
        atom(b"moov", &body)
    }

    fn trak(&self, index: usize, finished: bool) -> Vec<u8> {
        let track = &self.tracks[index];
        let video = index == VIDEO;
        let first = track.first.unwrap_or(0);
        let (total, media) = if finished {
            (rescale(track.end, scale(index)), (track.end - first) as u64)
        } else {
            (0, 0)
        };

        let mut tkhd = vec![0; 8];
        tkhd.extend((index as u32 + 1).to_be_bytes());
        tkhd.extend([0; 4]);
        tkhd.extend((total as u32).to_be_bytes());
        tkhd.extend([0; 12]);
        // Volume: full for audio, none for video.
        tkhd.extend(if video { [0, 0, 0, 0] } else { [1, 0, 0, 0] });
        tkhd.extend(MATRIX);
        let (width, height) = if video { self.size } else { (0, 0) };
        tkhd.extend((width << 16).to_be_bytes());
        tkhd.extend((height << 16).to_be_bytes());
        let mut body = full(b"tkhd", 0, 3, &tkhd);

        // Audio starts a few ms after the first video frame.
        let delay = rescale(first, scale(index)) as u32;
        if finished && delay > 0 {
            let mut elst = 2u32.to_be_bytes().to_vec();
            elst.extend(delay.to_be_bytes());
            elst.extend((-1i32).to_be_bytes());
            elst.extend([0, 1, 0, 0]);
            elst.extend((total as u32 - delay).to_be_bytes());
            elst.extend([0, 0, 0, 0, 0, 1, 0, 0]);
            body.extend(atom(b"edts", &full(b"elst", 0, 0, &elst)));
        }

        let mut mdhd = vec![0; 16];
        mdhd.extend(scale(index).to_be_bytes());
        mdhd.extend(media.to_be_bytes());
        mdhd.extend([0x55, 0xC4, 0, 0]);
        let mut hdlr = vec![0; 4];
        hdlr.extend(if video { b"vide" } else { b"soun" });
        hdlr.extend([0; 12]);
        hdlr.extend(if video { b"Video\0" } else { b"Audio\0" });

        let mut minf = if video {
            full(b"vmhd", 0, 1, &[0; 8])
        } else {
            full(b"smhd", 0, 0, &[0; 4])
        };
        let dref = [&1u32.to_be_bytes()[..], &full(b"url ", 0, 1, &[])].concat();
        minf.extend(atom(b"dinf", &full(b"dref", 0, 0, &dref)));
        let entry = if video {
            video_entry(self.codec, self.size, &self.config)
        } else {
            audio_entry()
        };
        let stsd = [&1u32.to_be_bytes()[..], &entry].concat();
        let mut stbl = full(b"stsd", 0, 0, &stsd);
        stbl.extend(track.tables(video, finished));
        minf.extend(atom(b"stbl", &stbl));

        let mut mdia = full(b"mdhd", 1, 0, &mdhd);
        mdia.extend(full(b"hdlr", 0, 0, &hdlr));
        mdia.extend(atom(b"minf", &minf));
        body.extend(atom(b"mdia", &mdia));
        atom(b"trak", &body)
    }
}

impl Track {
    /// Remember a written fragment for the final sample tables.
    fn record(&mut self, start: i64, offset: u64, samples: &[Sample]) {
        // A pause between fragments belongs to the sample before it.
        if self.first.is_none() {
            self.first = Some(start);
            self.end = start;
        }
        self.chunks.push((offset, samples.len() as u32));
        for sample in samples {
            self.sizes.push(sample.data.len() as u32);
            if sample.key {
                self.keys.push(self.sizes.len() as u32);
            }
            match self.durations.last_mut() {
                Some((count, ticks)) if *ticks == sample.duration => *count += 1,
                _ => self.durations.push((1, sample.duration)),
            }
            self.end += i64::from(sample.duration);
        }
    }

    fn tables(&self, video: bool, finished: bool) -> Vec<u8> {
        if !finished {
            return [
                full(b"stts", 0, 0, &[0; 4]),
                full(b"stsc", 0, 0, &[0; 4]),
                full(b"stsz", 0, 0, &[0; 8]),
                full(b"stco", 0, 0, &[0; 4]),
            ]
            .concat();
        }
        let list = |count: usize, entries: &mut dyn Iterator<Item = u32>| {
            let mut out = (count as u32).to_be_bytes().to_vec();
            entries.for_each(|entry| out.extend(entry.to_be_bytes()));
            out
        };
        // Only chunks whose sample count differs from the one before.
        let mut runs: Vec<[u32; 3]> = Vec::new();
        for (index, &(_, samples)) in self.chunks.iter().enumerate() {
            if runs.last().is_none_or(|run| run[1] != samples) {
                runs.push([index as u32 + 1, samples, 1]);
            }
        }
        let mut durations = self
            .durations
            .iter()
            .flat_map(|&(count, ticks)| [count, ticks]);
        let mut out = full(b"stts", 0, 0, &list(self.durations.len(), &mut durations));
        if video {
            let keys = list(self.keys.len(), &mut self.keys.iter().copied());
            out.extend(full(b"stss", 0, 0, &keys));
        }
        out.extend(full(
            b"stsc",
            0,
            0,
            &list(runs.len(), &mut runs.iter().flatten().copied()),
        ));
        let mut sizes = vec![0; 4];
        sizes.extend(list(self.sizes.len(), &mut self.sizes.iter().copied()));
        out.extend(full(b"stsz", 0, 0, &sizes));
        let mut offsets = (self.chunks.len() as u32).to_be_bytes().to_vec();
        for (offset, _) in &self.chunks {
            offsets.extend(offset.to_be_bytes());
        }
        out.extend(full(b"co64", 0, 0, &offsets));
        out
    }
}

const MATRIX: [u8; 36] = [
    0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0x40, 0, 0, 0,
];

fn scale(track: usize) -> u32 {
    if track == VIDEO {
        VIDEO_SCALE
    } else {
        AUDIO_SCALE
    }
}

/// 100 ns units to track ticks, rounded.
fn ticks(time: i64, scale: u32) -> i64 {
    (time * i64::from(scale) + 5_000_000) / 10_000_000
}

fn rescale(ticks: i64, scale: u32) -> u64 {
    (ticks * i64::from(MOVIE_SCALE) / i64::from(scale)).max(0) as u64
}

fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend((body.len() as u32 + 8).to_be_bytes());
    out.extend(kind);
    out.extend(body);
    out
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut content = ((u32::from(version) << 24) | flags).to_be_bytes().to_vec();
    content.extend(body);
    atom(kind, &content)
}

fn moof(sequence: u32, parts: &[(usize, i64, Vec<Sample>)]) -> Vec<u8> {
    let build = |data_start: u32| {
        let mut body = full(b"mfhd", 0, 0, &sequence.to_be_bytes());
        let mut offset = data_start;
        for (index, start, samples) in parts {
            // Offsets count from the start of this moof.
            let mut traf = full(b"tfhd", 0, 0x02_0000, &(*index as u32 + 1).to_be_bytes());
            traf.extend(full(b"tfdt", 1, 0, &start.to_be_bytes()));
            let mut trun = (samples.len() as u32).to_be_bytes().to_vec();
            trun.extend(offset.to_be_bytes());
            for sample in samples {
                let flags = if sample.key {
                    SYNC_SAMPLE
                } else {
                    DELTA_SAMPLE
                };
                trun.extend(sample.duration.to_be_bytes());
                trun.extend((sample.data.len() as u32).to_be_bytes());
                trun.extend(flags.to_be_bytes());
                offset += sample.data.len() as u32;
            }
            traf.extend(full(b"trun", 0, 0x701, &trun));
            body.extend(atom(b"traf", &traf));
        }
        atom(b"moof", &body)
    };
    let length = build(0).len() as u32;
    build(length + 8)
}

fn video_entry(codec: VideoCodec, (width, height): (u32, u32), config: &[u8]) -> Vec<u8> {
    let mut entry = vec![0, 0, 0, 0, 0, 0, 0, 1];
    entry.extend([0; 16]);
    entry.extend((width as u16).to_be_bytes());
    entry.extend((height as u16).to_be_bytes());
    // 72 dpi twice, one frame per sample, no name, 24-bit colour.
    entry.extend([0, 0x48, 0, 0, 0, 0x48, 0, 0, 0, 0, 0, 0, 0, 1]);
    entry.extend([0; 32]);
    entry.extend([0, 24, 0xFF, 0xFF]);
    entry.extend(config);
    // BT.709 primaries, transfer and matrix, limited range.
    entry.extend(atom(b"colr", b"nclx\0\x01\0\x01\0\x01\0"));
    let kind = match codec {
        VideoCodec::H264 => b"avc1",
        VideoCodec::Hevc => b"hvc1",
        VideoCodec::Av1 => b"av01",
    };
    atom(kind, &entry)
}

fn audio_entry() -> Vec<u8> {
    let mut entry = vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
    entry.extend([0, 2, 0, 16, 0, 0, 0, 0]);
    entry.extend((AUDIO_SCALE << 16).to_be_bytes());
    let descriptor = |tag: u8, body: &[u8]| [&[tag, body.len() as u8], body].concat();
    // AudioSpecificConfig: AAC-LC, 48 kHz, stereo.
    let config = descriptor(0x05, &[0x11, 0x90]);
    // MPEG-4 audio stream; buffer size and bitrates stay unknown.
    let decoder = descriptor(0x04, &[&[0x40, 0x15][..], &[0; 11], &config].concat());
    let esds = descriptor(
        0x03,
        &[&[0, 2, 0][..], &decoder, &descriptor(0x06, &[2])].concat(),
    );
    entry.extend(full(b"esds", 0, 0, &esds));
    atom(b"mp4a", &entry)
}

/// A packet as MP4 stores it: AAC without ADTS headers, AV1 without temporal
/// delimiters, H.264 and HEVC with sizes instead of start codes and without
/// the parameter sets the sample entry already holds.
fn payload(packet: &Packet, codec: VideoCodec) -> Vec<u8> {
    let data = &packet.data[..];
    if !packet.video {
        return strip_adts(data).to_vec();
    }
    if codec == VideoCodec::Av1 {
        return obus(data)
            .filter(|(kind, _)| *kind != OBU_TEMPORAL_DELIMITER)
            .flat_map(|(_, obu)| obu.iter().copied())
            .collect();
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    for nal in nals(data) {
        let skip = match codec {
            // SPS, PPS, access unit delimiter.
            VideoCodec::H264 => matches!(nal[0] & 0x1F, 7..=9),
            // VPS, SPS, PPS, access unit delimiter.
            _ => matches!((nal[0] >> 1) & 0x3F, 32..=35),
        };
        if !skip {
            out.extend((nal.len() as u32).to_be_bytes());
            out.extend(nal);
        }
    }
    out
}

/// The NAL units of an Annex-B access unit, without start codes.
fn nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let next = |from: usize| {
        data[from..]
            .windows(3)
            .position(|window| window == [0, 0, 1])
            .map(|at| from + at)
    };
    let mut start = next(0).map(|at| at + 3);
    std::iter::from_fn(move || {
        let from = start?;
        let end = next(from);
        start = end.map(|at| at + 3);
        let mut nal = &data[from..end.unwrap_or(data.len())];
        // The zero of a four-byte start code, and trailing zeros.
        while let [rest @ .., 0] = nal {
            nal = rest;
        }
        Some(nal)
    })
    .filter(|nal| !nal.is_empty())
}

fn avc_config(keyframe: &[u8]) -> Vec<u8> {
    let find = |kind| nals(keyframe).find(|nal| nal[0] & 0x1F == kind);
    let sps = find(7).unwrap_or(&[0x67, 100, 0, 42]);
    let pps = find(8).unwrap_or(&[]);
    let mut out = vec![1];
    out.extend(sps.get(1..4).unwrap_or(&[100, 0, 42]));
    out.extend([0xFF, 0xE1]);
    out.extend((sps.len() as u16).to_be_bytes());
    out.extend(sps);
    out.push(1);
    out.extend((pps.len() as u16).to_be_bytes());
    out.extend(pps);
    if matches!(sps.get(1), Some(100 | 110 | 122 | 144)) {
        // 4:2:0, 8 bits, no SPS extensions.
        out.extend([0xFD, 0xF8, 0xF8, 0]);
    }
    out
}

fn hevc_config(keyframe: &[u8]) -> Vec<u8> {
    let find = |kind| nals(keyframe).find(move |nal| (nal[0] >> 1) & 0x3F == kind);
    // The SPS without its two header bytes and emulation prevention: one byte
    // of layer info, then the profile, tier and level.
    let mut sps = Vec::new();
    for &byte in find(33).unwrap_or(&[]).iter().skip(2).take(24) {
        if byte == 3 && sps.ends_with(&[0, 0]) {
            continue;
        }
        sps.push(byte);
    }
    sps.resize(13.max(sps.len()), 0);
    let mut out = vec![1];
    out.extend(&sps[1..13]);
    // No segmentation or parallelism hints; 4:2:0, 8 bits.
    out.extend([0xF0, 0, 0xFC, 0xFD, 0xF8, 0xF8, 0, 0]);
    // One temporal layer, its nesting flag, four-byte sizes.
    out.push(0x0B | ((sps[0] & 1) << 2));
    out.push(3);
    for kind in [32, 33, 34] {
        let nal = find(kind).unwrap_or(&[]);
        out.extend([0x80 | kind, 0, 1]);
        out.extend((nal.len() as u16).to_be_bytes());
        out.extend(nal);
    }
    out
}

fn av1_config(keyframe: &[u8]) -> Vec<u8> {
    let header = obus(keyframe)
        .find(|(kind, _)| *kind == OBU_SEQUENCE_HEADER)
        .map_or(&[][..], |(_, obu)| obu);
    let (profile, level, tier) =
        av1_level(&header[header.len() - payload_len(header)..]).unwrap_or((0, 13, 0));
    // 8-bit 4:2:0, which is all the encoders here are fed.
    let mut out = vec![0x81, (profile << 5) | level, (tier << 7) | 0x0C, 0];
    out.extend(header);
    out
}

/// Profile, level and tier from a sequence header OBU's payload.
fn av1_level(payload: &[u8]) -> Option<(u8, u8, u8)> {
    let mut at = 0;
    let mut bits = |count: usize| {
        let mut value = 0u32;
        for _ in 0..count {
            let byte = payload.get(at / 8)?;
            value = (value << 1) | u32::from(byte >> (7 - at % 8) & 1);
            at += 1;
        }
        Some(value)
    };
    let profile = bits(3)? as u8;
    bits(1)?; // still_picture
    if bits(1)? == 1 {
        // reduced_still_picture_header
        return Some((profile, bits(5)? as u8, 0));
    }
    if bits(1)? == 1 {
        // timing_info: two 32-bit fields, then an optional uvlc.
        bits(32)?;
        bits(32)?;
        if bits(1)? == 1 {
            let mut zeros = 0;
            while bits(1)? == 0 {
                zeros += 1;
            }
            bits(zeros)?;
        }
        if bits(1)? == 1 {
            // decoder_model_info
            bits(5 + 32 + 5 + 5)?;
        }
    }
    bits(1)?; // initial_display_delay_present
    bits(5 + 12)?; // operating_points_cnt_minus_1, operating_point_idc[0]
    let level = bits(5)? as u8;
    let tier = if level > 7 { bits(1)? as u8 } else { 0 };
    Some((profile, level, tier))
}

/// The OBUs of an AV1 temporal unit as (type, whole OBU bytes).
fn obus(data: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let header = *rest.first()?;
        let mut at = 1 + usize::from(header & 0x04 != 0);
        let size = if header & 0x02 != 0 {
            let mut size = 0usize;
            for shift in 0..8 {
                let byte = *rest.get(at)?;
                at += 1;
                size |= usize::from(byte & 0x7F) << (7 * shift);
                if byte & 0x80 == 0 {
                    break;
                }
            }
            size
        } else {
            rest.len().checked_sub(at)?
        };
        let end = (at + size).min(rest.len());
        let (obu, tail) = rest.split_at(end);
        rest = tail;
        Some(((header >> 3) & 0x0F, obu))
    })
}

/// Length of an OBU's payload, after its header and size field.
fn payload_len(obu: &[u8]) -> usize {
    let Some(&header) = obu.first() else {
        return 0;
    };
    let mut at = 1 + usize::from(header & 0x04 != 0);
    if header & 0x02 != 0 {
        while obu.get(at).is_some_and(|byte| byte & 0x80 != 0) {
            at += 1;
        }
        at += 1;
    }
    obu.len().saturating_sub(at)
}

/// Whether an access unit carries an SPS (H.264), VPS (HEVC) or sequence
/// header OBU (AV1).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn has_parameter_sets(data: &[u8], codec: VideoCodec) -> bool {
    match codec {
        VideoCodec::Av1 => obus(data).any(|(kind, _)| kind == OBU_SEQUENCE_HEADER),
        // Parameter sets lead the access unit.
        VideoCodec::H264 => nals(&data[..data.len().min(512)]).any(|nal| nal[0] & 0x1F == 7),
        VideoCodec::Hevc => {
            nals(&data[..data.len().min(512)]).any(|nal| (nal[0] >> 1) & 0x3F == 32)
        }
    }
}

/// ADTS frames lose their 7- or 9-byte header; the track config replaces it.
fn strip_adts(data: &[u8]) -> &[u8] {
    if data.len() > 9 && data[0] == 0xFF && data[1] & 0xF0 == 0xF0 {
        let header = if data[1] & 0x01 != 0 { 7 } else { 9 };
        &data[header..]
    } else {
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::Arc;

    fn packet(video: bool, key: bool, pts: i64, data: &[u8]) -> Packet {
        Packet {
            video,
            key,
            pts,
            data: Arc::new(data.to_vec()),
        }
    }

    /// The boxes directly inside `data` as (type, body).
    fn boxes(mut data: &[u8]) -> Vec<(String, &[u8])> {
        let mut out = Vec::new();
        while data.len() >= 8 {
            let mut size = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
            let mut header = 8;
            if size == 1 {
                size = u64::from_be_bytes(data[8..16].try_into().unwrap()) as usize;
                header = 16;
            }
            let kind = String::from_utf8_lossy(&data[4..8]).into_owned();
            out.push((kind, &data[header..size]));
            data = &data[size..];
        }
        assert!(data.is_empty(), "boxes cover the file");
        out
    }

    fn kinds(data: &[u8]) -> Vec<String> {
        boxes(data).into_iter().map(|(kind, _)| kind).collect()
    }

    #[test]
    fn a_finished_file_is_plain_and_an_unfinished_one_is_fragmented() {
        let sps = [0, 0, 0, 1, 0x67, 100, 0, 51, 9, 0, 0, 1, 0x68, 7];
        let key = [&sps[..], &[0, 0, 1, 0x65, 1, 2, 3]].concat();
        let mut file = Cursor::new(Vec::new());
        let mut writer = Mp4Writer::new(&mut file, VideoCodec::H264, (64, 64), true);
        for index in 0..5 {
            let start = index * 10_000_000 / 10;
            let data = if index % 2 == 0 {
                &key[..]
            } else {
                &[0, 0, 1, 0x41, 9]
            };
            writer
                .write(&packet(true, index % 2 == 0, start, data))
                .unwrap();
            writer
                .write(&packet(false, true, start + 5_000, &[0x21, 7]))
                .unwrap();
        }
        let crashed = writer.out.get_ref().clone();
        writer.finish().unwrap();
        let bytes = file.into_inner();

        let fragments = ["ftyp", "free", "moov", "moof", "mdat", "moof", "mdat"];
        assert_eq!(kinds(&crashed), fragments);
        assert_eq!(kinds(&bytes), ["ftyp", "mdat", "moov"]);
        // Each chunk offset points at the samples of its fragment: a size, then
        // the NAL without the parameter sets.
        let at = bytes
            .windows(4)
            .position(|window| window == b"co64")
            .unwrap()
            + 8;
        let first = u64::from_be_bytes(bytes[at + 4..at + 12].try_into().unwrap()) as usize;
        assert_eq!(bytes[at..at + 4], [0, 0, 0, 3]);
        assert_eq!(bytes[first..first + 8], [0, 0, 0, 4, 0x65, 1, 2, 3]);
    }

    #[test]
    fn av1_level_is_read_from_the_sequence_header() {
        // Profile 0, one operating point, level index 13 (5.1), main tier.
        let payload = [0, 0, 0, 0b0110_1000];
        assert_eq!(av1_level(&payload), Some((0, 13, 0)));
        let unit = [&[0x12, 0, 0x0A, 4][..], &payload].concat();
        assert_eq!(av1_config(&unit)[..4], [0x81, 13, 0x0C, 0]);
    }
}
