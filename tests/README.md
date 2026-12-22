# Native tests

Run the Rust tests from the repository root:

```sh
cargo test --manifest-path native/Cargo.toml --all-targets
```

- `native/bin/`: fakes for `gpu-screen-recorder`, `wr-capture` and `ffmpeg`,
  used by the recorder, media-job, and vertical-slice tests.
- `native/fixtures/legacy/sidecars/`: sidecars written by the old Electron
  app, kept for the legacy import and tag/protect patch tests.

# Driving the real app on Linux

`scripts/qa/qa.sh` runs a development build on a headless sway session with a
throwaway config and library in `~/.cache/wr-qa`, so nothing appears on the
desktop except the tray icon, and the real config and recordings are never
touched. Needs `sway`, `grim`, `wlr-protocols`, `wayland-scanner`, a C
compiler and `pactl`.

```sh
cargo build --manifest-path native/Cargo.toml --release --features development
scripts/qa/qa.sh library ~/Videos/"Warcraft Recorder"   # optional: real recordings
scripts/qa/qa.sh start native/target/release/warcraft-rustcorder
scripts/qa/qa.sh click 140 360        # a sidebar category at 1920x1080
scripts/qa/qa.sh shot /tmp/library.png
scripts/qa/qa.sh stats 10             # RSS, VRAM, CPU over 10 s
scripts/qa/qa.sh stop
```

Take a screenshot to find coordinates. Environment variables given to `start`
reach the app (`GSK_RENDERER=vulkan scripts/qa/qa.sh start ...`). The
generated `config.json` is kept between runs and can be edited, for example to
set a storage limit. Don't start World of Warcraft while it runs: the recorder
would ask the desktop for a screen to capture.
