# Performance notes

What has been measured, what shipped because of it, what is still open and
what was tried and dropped, so nobody repeats an experiment. Last updated
2026-11-30 (after v1.0.20) on the 9800X3D / RX 9070 machine, Mesa 26.2, with
3440x1440 60 fps AV1 recordings at 20 Mbps.

Keep AGENTS.md's rule in mind: if the first measurement shows a small win,
stop there.

## Where it stands

Linux, window on a 1920x1080 headless sway output, warm shader cache:

| State | RSS | VRAM | CPU (one core) |
|---|---|---|---|
| Tray only (started minimized) | 60-70 MB | none | 0% |
| Window open, nothing loaded | 120-150 MB | 70 MiB | 0% |
| Playing a recording | 225-250 MB | 390-470 MiB | 4-6% |
| Closed to the tray after playing | 220-230 MB | as while playing | 0% |

The higher idle figure is a host build, the lower one the Flatpak.

Elsewhere:

- Parser plus `ActivityEngine` on 600 MB of a real retail log (86 minutes of
  play): 1.6 s of CPU in total, 0.03% of a core during play.
- `storage::load_meter` on a 14 to 17 MB sidecar: 25 to 30 ms off the GTK
  thread, +15 MB retained while the recording is selected.
- `SpellDb::parse` on the first meter view: 14 ms, +8 MB index, plus about
  13 MB of the spell bundle paged in.
- Loading nine recordings in a row: anonymous memory settles at 100-105 MB.
  There is no leak per load.

## Shipped

- **Replay buffer sized from the lead-in**: the buffer holds the lead-in plus
  10 s instead of 120-180 s, and only the part the pre-roll needs is saved.
- **Finalize without the FFmpeg trim**: the measured replay is concatenated in
  front of the regular recording.
- **Spell names borrowed from the resource bundle** instead of copied.
- **A recording loads only when picked**, so opening the window costs no
  decoder.
- **Log folders polled once a second** while WoW is not running.
- **OpenGL renderer on Linux** (after v1.0.20). Clapper hands GTK its frames
  as OpenGL textures. GTK's default Vulkan renderer cannot draw those: it
  downloads every frame and uploads it again on the main thread. Playing
  cost 22-55% of a core with Vulkan and costs 4-6% with OpenGL. OpenGL adds
  20-35 MB to an idle window and nothing while playing, because Clapper
  creates an OpenGL context either way. `GSK_RENDERER=vulkan` brings the old
  renderer back. If OpenGL is unavailable GTK falls back by itself.
  An earlier version of this file rejected OpenGL for doubling memory
  (195 MB); that was a first run with an empty shader cache, see next item.
- **Heap trimmed after the window is shown or hidden** (after v1.0.20). The
  first start after a driver or runtime update compiles every shader, and
  glibc kept about 60 MB of the freed memory for the rest of the session:
  214 MB idle without the trim, 156 MB with it; 291 MB against 229 MB in the
  tray after playing. With a warm cache it changes nothing.

## Open

### 1. The player keeps its decoder and video memory after unloading

Unloading a recording stops Clapper's pipeline but keeps it; closing to the
tray with one loaded only pauses it. Video memory usually stays at the playing level
(390-415 MiB; once it fell to 220 MiB after a few redraws) and RSS stays
70-100 MB above an idle window. That is held while the game runs, which is
when it matters.

Tried: dropping the whole backend on unload (unparent the `ClapperGtk.Video`,
disconnect every player signal on the GTK thread, drop the objects).

- Without the explicit disconnects it crashed: GStreamer drops the last
  player reference on a streaming thread and the closures hold GTK-thread
  state ("Value dropped on a different thread").
- With them there is no crash, but the player is not finalized: threads stay
  at 55-57 and video memory at about 410 MiB until the next recording is
  loaded, when the old one finally goes (two DRM clients become one).

So something still holds the old Video or Player after release. Next step:
weak-ref notifies on both objects to see whether and on which thread they are
finalized, then look at Clapper's sink/paintable pair and at GTK holding the
unparented widget until the next frame. Also tried and useless here:
`window.unrealize()` on hide (RSS unchanged, only 9-36 MiB of video memory
freed) and clearing Clapper's queue on stop.

Not tried: destroying the window on close-to-tray and building it again on
open. That would also return the idle window's memory, but selection, scroll
position, filters and the player position would have to be saved and
restored.

### 2. Finalize writes every recording twice, through the document portal

gpu-screen-recorder writes the recording and the concat rewrites it, both
through `xdg-document-portal`'s FUSE mount when the folder is a portal grant.
A 4.2 GB copy takes 0.8-1.1 s on the host path and 2.1-2.2 s through FUSE,
with 1.7 s of portal CPU.

- Staging in the app's own data directory would move the live writes off
  FUSE but not reduce them.
- The real win is not rewriting at all: check whether gpu-screen-recorder can
  start a regular recording seeded with the last N seconds of the replay
  buffer. Then the concat job and its temp files disappear.

Test with the time from "activity ends" to "recording appears" on a 4 GB
capture.

## Tried and dropped

- **Daemon and UI as separate processes**: large, and tray-only is already
  60-70 MB, two thirds of it shared library pages.
- **Compact meter samples in the sidecar**: a tuple encoding would shrink a
  19 MB sidecar about three times, but sidecars total 192 MB beside 53 GB of
  video, loading takes 25-30 ms off the GTK thread, and old sidecars would
  need a second reader.
- **`gtk4paintablesink` instead of Clapper's sink**: would give GTK dmabuf
  textures (no copy under Vulkan either, and graphics offload), but adds a
  Rust GStreamer plugin to the Flatpak and Windows builds.
- **`GSK_RENDERER=cairo`**: an empty window is about 30 MB smaller than with
  OpenGL (10 MB smaller than with Vulkan), and video is composited on the CPU.
- **Another allocator, more arena tuning**: the Flatpak already sets
  `MALLOC_ARENA_MAX=2`; an idle window's heap is 30-40 MB.
- **inotify instead of polling**: the coordinator polls every 50 ms while WoW
  runs and once a second otherwise; idle CPU does not register.
- **Faster parsing**: 0.03% of a core.
- **Spell index without a parse step**: would save the 14 ms and about 20 MB
  after the first meter view, for a generated format to maintain.
- **Skipping the storage-limit pass on tag and protect edits**: it costs two
  `stat` calls per recording.

## Measuring

`scripts/qa/qa.sh` (see `tests/README.md`) runs a development build on a
headless compositor with a throwaway config and a hard-linked copy of a real
library, clicks, and prints RSS, VRAM and CPU:

```bash
cargo build --manifest-path native/Cargo.toml --release --features development
scripts/qa/qa.sh library ~/Videos/"Warcraft Recorder"
scripts/qa/qa.sh start native/target/release/warcraft-rustcorder
scripts/qa/qa.sh click 140 360 && scripts/qa/qa.sh click 900 688   # pick a recording
scripts/qa/qa.sh stats 10
scripts/qa/qa.sh stop
```

- Compare like with like: a first run after a Mesa update, or with a new
  `XDG_CACHE_HOME`, compiles shaders and reads about 60 MB higher until the
  heap is trimmed.
- A Flatpak build runs on the same compositor (start it with `qa.sh start`
  and stop only the app), with the installed app closed, because the build
  has the release app ID:

  ```bash
  export WAYLAND_DISPLAY=$(cat ~/.cache/wr-qa/wayland-display)
  flatpak build --socket=wayland --device=dri --socket=pulseaudio \
    --socket=session-bus --filesystem=$HOME/.cache/wr-qa \
    --env=WAYLAND_DISPLAY=$WAYLAND_DISPLAY \
    --env=XDG_CONFIG_HOME=$HOME/.cache/wr-qa/config \
    --env=XDG_CACHE_HOME=$HOME/.cache/wr-qa/cache \
    --env=PULSE_SINK=wr-qa --env=MALLOC_ARENA_MAX=2 \
    build-dir warcraft-rustcorder
  ```

  `flatpak build` applies none of the manifest's finish-args, hence the
  explicit sockets and `MALLOC_ARENA_MAX`. Its home is temporary, hence the
  cache folder: without it every run compiles its shaders again. Some
  symbolic icons show as placeholders there; the installed app has them.
- Where the main thread spends its time: `eu-stack -p PID` a few dozen times.
  With `kernel.yama.ptrace_scope=1` the app has to allow it first, for
  example through an `LD_PRELOAD` shim that calls
  `prctl(PR_SET_PTRACER, PR_SET_PTRACER_ANY)`.
- Library-level timings: a small binary crate outside the repo that depends
  on `warcraft-rustcorder = { path = ".../native" }` and reads
  `VmHWM`/`VmRSS` around `Storage::scan`, `storage::load_meter` or
  `SpellDb::parse`.
