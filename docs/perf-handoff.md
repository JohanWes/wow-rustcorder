# Performance notes

What has been measured, what shipped because of it, what is still open and
what was tried and dropped, so nobody repeats an experiment. Last updated
2026-12-21 (after v1.0.25) on the 9800X3D / RX 9070 machine, Mesa 26.2, with
3440x1440 60 fps AV1 recordings at 20 Mbps.

Keep AGENTS.md's rule in mind: if the first measurement shows a small win,
stop there.

## Where it stands

Linux, window on a 1920x1080 headless sway output, warm shader cache:

| State | RSS | VRAM | CPU (one core) |
|---|---|---|---|
| Tray only (started minimized) | 60-70 MB | none | 0% |
| Window open, nothing loaded | 120-150 MB | 70 MiB | 0% |
| Playing a recording | 210-250 MB | 360-470 MiB | 4-6% |
| Closed to the tray after playing | 190-230 MB | as while playing | 0% |
| The same, after the restart (10 s later, Linux) | 111-115 MB | 12 MiB | 0% |

The higher idle figure is a host build, the lower one the Flatpak.

Elsewhere:

- Parser plus `ActivityEngine` on 600 MB of a real retail log (86 minutes of
  play): 1.6 s of CPU in total, 0.03% of a core during play.
- `storage::load_meter` on a 14 to 17 MB sidecar: 25 to 30 ms off the GTK
  thread, +15 MB retained until another recording is picked. Only read once the
  meter is shown.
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
- **Spell icons packed into JPEG sheets** instead of 12,825 PNGs: the spell
  bundle compresses to 5.9 MB instead of 10.2 MB, in every download.
- **The meter is read when it is shown**, not on every pick: a hidden meter
  costs no sidecar read and none of its memory.
- **The list is emptied before its columns change**: leaving a category of
  220 rows takes 23 ms to paint instead of 56 ms.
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
- **The app restarts itself in the tray** (Linux) 10 s after its window is
  closed, if a recording was played and nothing is being recorded or saved:
  open item 1 below shows that only the end of the process returns the
  player's memory. With WoW running the replay buffer starts over, so the
  wait is short: the window is often closed because the next pull is coming.
  The new process continues the combat logs where the old one stopped. With
  a recording open and paused, real recorders and 49 recordings in the
  library: 237 to 141 MB of RAM, 330 to 13 MiB of video memory, no recorder
  process for 0.25 s, and a pull started in that gap was recorded from 0.3 s
  after its start. The new
  process builds its window ahead of time, so opening it takes 43-47 ms to the
  first frame, against 8-29 ms for the old hidden window and about 100 ms
  without that step (which would leave 62 MB and no video memory). The
  recording is back, paused at its position, about 150 ms later. Search text,
  filters and the meter's place are lost.
- **GStreamer's plugins scanned in the background on Windows** when the app
  starts after an install or update. The scan used to run on the GTK thread
  when the first recording was opened and froze the window: 52 s for v1.0.25 on
  its first run in the test VM (virus scanner on), 3 s once Windows had seen
  the files. The first recording now opens in about 1 s.

## Open

### 1. The player keeps memory after unloading

The restart in the tray (see Shipped) works around this on Linux. It still
holds with the window open and on Windows.

Unloading a recording stops Clapper's pipeline but keeps it; closing to the
tray with one loaded only pauses it. Host build, same session:

| State | RSS (anonymous) | VRAM |
|---|---|---|
| Window open, nothing loaded | 148 MB (38) | 73 MiB |
| Playing | 220 MB (88) | 364-419 MiB |
| Unloaded, window open | 215-219 MB (82-86) | 218-382 MiB |
| Then closed to the tray | 194-197 MB (62) | unchanged |

The last row is 47 MB of RSS (24 MB anonymous) and 145-310 MiB of video
memory above an idle window; an idle window hidden to the tray was not
measured, and the app as shipped only pauses, so its tray state keeps the
playing level. That is roughly what a fix that keeps the window can return.
Destroying the window could return its 73 MiB too. Libraries and one-time
GStreamer, VA and Mesa state stay loaded whatever is freed, so the 60-70 MB
of a tray-only start is out of reach.

What is known:

- The decoder's surfaces are not it. A `GST_DEBUG=bufferpool:5` trace shows
  the VA pool (11 surfaces, 87 MiB) finalized at stop.
- The pool of RGBA textures the video is converted into (`glbufferpool1`,
  2 x 19 MiB) is not finalized at stop.
- All remaining video memory is billed to one DRM client, which GTK's
  renderer and Clapper's OpenGL context share, so the split between them is
  not visible in `fdinfo`.
- The level after unloading differs on every run, mostly in steps of about
  26 MiB, the size of one RGBA frame with mipmaps. GTK's renderer makes
  such copies when it draws the video much smaller than the recording, as
  on the 1920x1080 test output and in the default 1440x900 window. In one
  run each, `GSK_GPU_DISABLE=mipmap` played at 262 MiB (230 MiB after
  unloading) and `GSK_CACHE_TIMEOUT=1` left 217 MiB after unloading, 170
  after a few redraws and 160 in the tray. GTK only seems to clean its
  cache when it draws, which a hidden window never does. Even so 90-160 MiB
  above idle stayed.
- Not measured: how much of the rest is Mesa keeping freed buffers for
  reuse, and whether a window that needs no mipmaps plays lower.
- Clapper's sink keeps the last frame's texture, and through it one buffer,
  until the next recording's first frame (`gstclapperimporter.c`: a snapshot
  replaces `buffer` but never clears `texture`). A patched plugin that
  drops both at stop gave 167, 193 and 324 MiB against 218-382 without:
  nothing visible in that spread, and the buffer only returns to the pool
  above anyway.
- Unloading and every experiment here left the anonymous memory where it
  was. Only hiding the window lowers it, to 62 MB.

Tried and useless:

- Dropping the backend on unload (unparent the `ClapperGtk.Video`,
  disconnect every player signal on the GTK thread, drop the objects).
  Without the disconnects it crashed at release: GStreamer drops the last
  player reference on a streaming thread and the closures hold GTK-thread
  state. With them the player is still not finalized until the next
  recording loads; what holds it was not found.
- Destroying the window on close-to-tray and dropping the `Shell`: the
  video memory fell from 410 to 327 MiB, RSS stayed at 220 MB and the
  player kept running paused. Destroying a window breaks cycles through
  widget signals only. The ones that survive go through other objects:
  `clapper::Player`'s signal handlers hold `Rc<player::Inner>`, which owns
  the backend (`player.rs` `connect_backend`); the timeline's and meter's
  seek callbacks hold it too, and the meter holds itself through its
  action group; the library's filter, filter model and selection handlers
  hold the library, whose `on_select` callback holds the player;
  `make_sink` in `window.rs` holds the window, itself, and is registered
  on the application's actions; the style manager's dark-mode handler
  holds the window.
- Setting the detached video sink bin to `NULL` after stop,
  `window.unrealize()` on hide (9-36 MiB), clearing Clapper's queue on stop.

Left to try, in rising cost:

1. Weak-ref notifies on `ClapperGtk.Video` and `Clapper.Player` in the
   drop-the-backend prototype, to find what holds the player until the next
   load and whether the texture pool goes with it.
2. Stop instead of pause on close-to-tray, draw one more frame so GTK
   cleans its cache, and restore the recording paused at its position on
   open. Measure first: stopping alone left RSS where it was and video
   memory anywhere up to 382 MiB.
3. Break the cycles listed above so the window can be destroyed on
   close-to-tray and built again on open. Selection, scroll position,
   filters and the player position would have to be saved and restored.

### 2. Finalize writes every recording twice, through the document portal

Solved by the built-in recorder (see below), which writes one finished MP4.
With gpu-screen-recorder it still holds: it writes the recording and the
concat rewrites it, both through `xdg-document-portal`'s FUSE mount when the
folder is a portal grant.
A 4.2 GB copy takes 0.8-1.1 s on the host path and 2.1-2.2 s through FUSE,
with 1.7 s of portal CPU.

- Staging in the app's own data directory would move the live writes off
  FUSE but not reduce them.

Test with the time from "activity ends" to "recording appears" on a 4 GB
capture.

## Built-in recorder against gpu-screen-recorder

`wr-capture` on Linux, 2026-12-22, same private KWin session, portal capture
of a 3440x1440 test pattern at 60 fps, AV1 at 20 Mbps, one audio source:

| | gpu-screen-recorder | wr-capture |
|---|---|---|
| CPU (one core), 5 s buffer | 2.9% | 2.7-2.8% |
| Memory, PSS / RSS, 5 s buffer | 84 / 137 MB | 66 / 110 MB |
| Memory, PSS / RSS, 15 s buffer | 109 / 162 MB | 93 / 137 MB |
| VRAM / GTT, 15 s buffer | 105 / 70 MiB | 95 / 55 MiB |
| Finishing a 30 s recording | 102 ms, written twice | 1 ms, written once |

In WoW Forever on the real desktop (3440x1440, HDR, vsync at 175 Hz, standing
still, AV1, 15 s buffer), four phases of 20 s each, five without a recorder:

| | none | gpu-screen-recorder | wr-capture |
|---|---|---|---|
| Frame rate | 175 | 175 | 175 |
| 1% low, FPS | 141 ± 3 | 136 ± 4 | 139 ± 6 |
| Graphics card power | 142 ± 2 W | 183 ± 1 W | 165 ± 1 W |
| Recorder CPU (one core) | | 1.7% | 1.5% |
| KWin CPU (one core) | 5.6% | 7.6% | 7.1% |

A 50 minute dungeon run in the Flatpak (five boss recordings, 15 s buffer, no
frame dropped): wr-capture used 2.4% of a core, and its memory rose from 100
to 114 MB PSS over half an hour and stayed there. It is not a leak per
recording: 40 in a row added 7.6 MB in the first ten and 1.2 MB in the other
thirty.

The game stayed at the display's limit, so this shows no cost in frame rate
there, not what recording costs a game that is limited by the GPU. Setting the
`vsync` CVar from an addon did not lift the limit.

On Windows (test VM with the CPU's Radeon 610M, 1920x1080 at 60 fps, HEVC at 20
Mbps) it used 2.2% of a core, 126 MB of RAM and 83 MB of video memory. H.264
and HEVC recordings from AMD's hardware encoders decode cleanly, play, seek
and clip. AV1 on Windows, NVIDIA and Intel have not been tried with the
recorder's own MP4 writer.

- The encoder's load reads higher (73% against 37%) because the GPU runs it at
  half the clock for the same work.
- FFmpeg's `fast` AAC coder and mixing every 20 ms instead of 10 took the audio
  thread from 1.4% to 0.9% of a core.
- KWin scales the shared picture to the size a client prefers, so the capture
  has to ask for more than the screen has to get it unscaled.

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
