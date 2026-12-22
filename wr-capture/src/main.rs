// SPDX-License-Identifier: GPL-3.0-or-later

//! `wr-capture`: the recorder process driven by Warcraft Rustcorder.
//!
//! It captures the game (Windows) or the screen picked in the desktop's
//! screen-share dialog (Linux), encodes on the GPU, mixes audio into AAC, and
//! keeps the last seconds in RAM. Requests arrive as JSON lines on stdin and
//! replies leave on stdout; logs go to stderr. Closing stdin finishes any open
//! file and exits. `win/` and `linux/` hold what differs per system, the rest
//! is shared.

#[cfg(target_os = "linux")]
#[path = "linux/mod.rs"]
mod platform;
#[cfg(windows)]
#[path = "win/mod.rs"]
mod platform;

mod mixer;
mod mp4;
mod packet;
mod router;
mod session;

use std::path::PathBuf;

use packet::VideoCodec;

#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// The first visible top-level window of any of these executables, e.g.
    /// `Wow.exe` and `WowClassic.exe`.
    Exe(Vec<String>),
    PrimaryMonitor,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioSource {
    /// Audio of the captured window's process tree only.
    App,
    /// Everything on the default output device.
    DefaultOutput,
    DefaultInput,
    /// One endpoint by its id; outputs are captured as loopback.
    Device(String),
}

#[derive(Clone, Debug)]
pub struct Options {
    pub target: Target,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: VideoCodec,
    pub replay_seconds: u32,
    /// Where recordings are written.
    pub dir: PathBuf,
    pub audio: Vec<AudioSource>,
    pub cursor: bool,
    /// Output size; defaults to the primary monitor or the shared screen.
    pub size: Option<(u32, u32)>,
    /// Remembers what the user picked in the screen-share dialog.
    pub token_file: Option<PathBuf>,
}

const USAGE: &str = "usage: wr-capture -o <output dir> [-w Wow.exe|WowClassic.exe...|monitor] \
[-f fps] [-q kbps] [-k h264|hevc|av1] [-r seconds] [-a app|default_output|default_input|device:<id> ...] \
[-cursor yes|no] [-s WxH] [-token <file>] | --version | --list-audio-devices";

fn parse(args: &[String]) -> Result<Options, String> {
    let mut options = Options {
        target: Target::Exe(vec!["Wow.exe".into()]),
        fps: 60,
        bitrate_kbps: 20_000,
        codec: VideoCodec::H264,
        replay_seconds: 60,
        dir: PathBuf::new(),
        audio: Vec::new(),
        cursor: true,
        size: None,
        token_file: None,
    };
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let number = || {
            value
                .parse::<u32>()
                .map_err(|_| format!("{flag}: not a number: {value}"))
        };
        match flag.as_str() {
            "-w" if value == "monitor" => options.target = Target::PrimaryMonitor,
            "-w" => options.target = Target::Exe(value.split('|').map(String::from).collect()),
            "-f" => options.fps = number()?.clamp(1, 240),
            "-q" => options.bitrate_kbps = number()?.max(500),
            "-k" => {
                options.codec = match value.as_str() {
                    "h264" => VideoCodec::H264,
                    "hevc" => VideoCodec::Hevc,
                    "av1" => VideoCodec::Av1,
                    _ => return Err(format!("-k: unsupported codec {value}")),
                }
            }
            "-r" => options.replay_seconds = number()?.clamp(1, 1_200),
            "-o" => options.dir = value.into(),
            "-token" => options.token_file = Some(value.into()),
            "-a" => {
                for source in value.split('|') {
                    options.audio.push(match source {
                        "app" => AudioSource::App,
                        "default_output" => AudioSource::DefaultOutput,
                        "default_input" => AudioSource::DefaultInput,
                        _ if source.starts_with("device:") => {
                            AudioSource::Device(source["device:".len()..].to_string())
                        }
                        _ => return Err(format!("-a: unknown source {source}")),
                    });
                }
            }
            "-cursor" => options.cursor = value == "yes",
            "-s" => {
                let (width, height) = value.split_once('x').ok_or("-s: expected WxH")?;
                let width = width.parse::<u32>().map_err(|_| "-s: bad width")?;
                let height = height.parse::<u32>().map_err(|_| "-s: bad height")?;
                options.size = Some((width.max(64) & !1, height.max(64) & !1));
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if options.dir.as_os_str().is_empty() {
        return Err("-o is required".into());
    }
    Ok(options)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("{}", env!("CARGO_PKG_VERSION"));
            return;
        }
        // `output|<id>|<name>` and `input|<id>|<name>` per active endpoint;
        // the defaults and app audio are implied.
        Some("--list-audio-devices") => {
            platform::list_audio_devices();
            return;
        }
        _ => {}
    }
    let options = match parse(&args) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            std::process::exit(2);
        }
    };
    std::process::exit(session::run(options));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split(' ').map(String::from).collect()
    }

    #[test]
    fn parses_gsr_style_flags() {
        let options = parse(&args("-w monitor -f 30 -q 8000 -k hevc -r 90 -o R -a app|default_input|device:{0.0.1.00000000}.{abc} -cursor no -s 1921x1080")).unwrap();
        assert_eq!(options.target, Target::PrimaryMonitor);
        assert_eq!(
            (options.fps, options.bitrate_kbps, options.replay_seconds),
            (30, 8000, 90)
        );
        assert_eq!(options.codec, VideoCodec::Hevc);
        assert_eq!(
            options.audio,
            [
                AudioSource::App,
                AudioSource::DefaultInput,
                AudioSource::Device("{0.0.1.00000000}.{abc}".into())
            ]
        );
        assert!(!options.cursor);
        assert_eq!(options.size, Some((1920, 1080)));
        assert_eq!(
            parse(&args("-w Wow.exe|WowClassic.exe -o R"))
                .unwrap()
                .target,
            Target::Exe(vec!["Wow.exe".into(), "WowClassic.exe".into()])
        );
        assert!(parse(&args("-f 60")).is_err());
        assert!(parse(&args("-o R -k vp9")).is_err());
    }
}
