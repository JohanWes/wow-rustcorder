#!/usr/bin/env bash
# Run the real app on a headless compositor and drive it with a virtual
# pointer, away from the desktop, the real config and the real library.
# Usage and requirements: tests/README.md.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
state=$(realpath -m "${WR_QA_DIR:-$HOME/.cache/wr-qa}")
app_id=io.github.JohanWes.WarcraftRustcorder
config="$state/config/$app_id/config.json"
width=1920
height=1080
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"

die() {
  printf '%s\n' "$*" >&2
  exit 1
}

usage() {
  cat >&2 <<EOF
usage: $0 start BINARY          headless sway + the app on a throwaway config
       $0 library DIR           fill the throwaway library from DIR
       $0 click|rclick|dclick|move X Y
       $0 drag X1 Y1 X2 Y2
       $0 scroll X Y AMOUNT
       $0 shot FILE.png
       $0 stats [SECONDS]       memory now, CPU over whole SECONDS (default 5)
       $0 stop
EOF
  exit 2
}

# A pid file can outlive its process and the number can be reused, so the
# file also holds the process's start time.
started() {
  awk '{sub(/.*\) /, ""); print $20}' "/proc/$1/stat" 2>/dev/null
}

# A process that already died leaves no start time and so never counts as
# alive.
remember() {
  local start
  start=$(started "$2") || true
  echo "$2 $start" >"$state/$1.pid"
}

# Prints the pid of `app` or `sway` if the one started from here still runs.
alive() {
  local pid start
  [[ -f "$state/$1.pid" ]] && read -r pid start <"$state/$1.pid" &&
    [[ -n "$start" && "$(started "$pid")" == "$start" ]] && echo "$pid"
}

app_pid() {
  alive app || die "the app is not running: $0 start BINARY"
}

qa_display() {
  alive sway >/dev/null || die "the compositor is not running: $0 start BINARY"
  cat "$state/wayland-display"
}

# A capture token keeps the recorder in standby, so no screen-share dialog
# opens on the desktop. It would still ask for one once WoW starts.
write_config() {
  local version flavor flavors=""
  version=$(awk -F'"' '/^version = / {print $2; exit}' "$repo/native/Cargo.toml")
  for flavor in retail_ptr classic classic_ptr era; do
    flavors+=", \"$flavor\": {\"enabled\": false, \"log_dir\": {\"path\": \"\", \"authorization\": \"unset\"}}"
  done
  mkdir -p "$(dirname "$config")" "$state/wow/Logs" "$state/library"
  cat >"$config" <<EOF
{
  "flavors": {
    "retail": {"enabled": true, "log_dir": {"path": "$state/wow/Logs", "authorization": "authorized"}}$flavors
  },
  "storage": {
    "recording_dir": {"path": "$state/library", "authorization": "authorized"},
    "limit": {"kind": "unlimited"}
  },
  "capture": {"capture_target_token": "qa-placeholder"},
  "last_seen_version": "$version"
}
EOF
}

start_sway() {
  alive sway >/dev/null && return
  cat >"$state/sway.conf" <<EOF
output HEADLESS-1 resolution ${width}x${height} scale 1
default_border none
focus_follows_mouse no
exec sh -c 'echo \$WAYLAND_DISPLAY > "$state/wayland-display"'
EOF
  rm -f "$state/wayland-display"
  env -u WAYLAND_DISPLAY -u DISPLAY WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 \
    SWAYSOCK="$state/sway.sock" \
    setsid sway -c "$state/sway.conf" </dev/null >"$state/sway.log" 2>&1 &
  remember sway $!
  for _ in $(seq 50); do
    [[ -s "$state/wayland-display" ]] && return
    sleep 0.1
  done
  die "sway did not start: $state/sway.log"
}

start() {
  local binary display
  binary=$(realpath "${1:?BINARY}")
  # The release app ID would hand the launch to the app already running on
  # the desktop instead of starting this one.
  grep -aFq "$app_id.Devel" "$binary" ||
    die "$binary is not a development build: cargo build --features development"
  alive app >/dev/null && die "the app is already running: $0 stop"
  [[ -f "$config" ]] || write_config
  start_sway
  # Playback must not come out of the speakers.
  if [[ "$(pactl list short sinks)" != *wr-qa* ]]; then
    pactl load-module module-null-sink sink_name=wr-qa >"$state/sink.id"
  fi
  display=$(qa_display)
  env -u DISPLAY WAYLAND_DISPLAY="$display" GDK_BACKEND=wayland \
    XDG_CONFIG_HOME="$state/config" PULSE_SINK=wr-qa \
    setsid "$binary" </dev/null >"$state/app.log" 2>&1 &
  remember app $!
  echo "pid $! on $display, state in $state"
}

# Videos are hard links; sidecars are copies, so tagging here never touches
# the originals.
library() {
  local source="${1:?DIR}"
  [[ -f "$config" ]] || write_config
  cp -a --remove-destination "$source"/*.json "$state/library/"
  cp -aln "$source"/. "$state/library/"
}

pointer() {
  local protocol=/usr/share/wlr-protocols/unstable/wlr-virtual-pointer-unstable-v1.xml
  if [[ ! "$state/vptr" -nt "$here/vptr.c" ]]; then
    wayland-scanner client-header "$protocol" "$state/vptr-protocol.h"
    wayland-scanner private-code "$protocol" "$state/vptr-protocol.c"
    cc -O1 -I"$state" -o "$state/vptr" "$here/vptr.c" "$state/vptr-protocol.c" -lwayland-client
  fi
  WAYLAND_DISPLAY="$(qa_display)" "$state/vptr" "$width" "$height" "$@"
}

stats() {
  local pid seconds="${1:-5}" before after file
  pid=$(app_pid)
  ticks() { awk '{sub(/.*\) /, ""); print $12 + $13}' "/proc/$pid/stat"; }
  before=$(ticks)
  sleep "$seconds"
  after=$(ticks)
  awk '/^(VmRSS|RssAnon|RssFile):/ {printf "%s %d MB  ", $1, $2 / 1024}
       /^Threads:/ {printf "threads %d  ", $2}' "/proc/$pid/status"
  # One entry per DRM client: several descriptors can share a client.
  # Descriptors come and go, so a file that vanished is skipped.
  for file in "/proc/$pid"/fdinfo/*; do
    cat "$file" 2>/dev/null || true
  done | awk '/^pos:/ {device = ""; client = ""}
       /^drm-pdev:/ {device = $2}
       /^drm-client-id:/ {client = $2}
       /^drm-memory-vram:/ {
         vram[device " " client] = $3 == "MiB" ? $2 * 1024 : $3 == "KiB" ? $2 : $2 / 1024
       }
       END {for (key in vram) total += vram[key]; printf "VRAM %d MiB  ", total / 1024}'
  echo "CPU $(((after - before) * 100 / $(getconf CLK_TCK) / seconds))% of a core over ${seconds}s"
}

stop() {
  local name pid
  for name in app sway; do
    if pid=$(alive "$name"); then
      kill "$pid" 2>/dev/null || true
      for _ in $(seq 100); do
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.1
      done
      kill -9 "$pid" 2>/dev/null || true
    fi
    rm -f "$state/$name.pid"
  done
  rm -f "$state/wayland-display"
  if [[ -f "$state/sink.id" ]]; then
    pactl unload-module "$(cat "$state/sink.id")" || true
    rm "$state/sink.id"
  fi
}

mkdir -p "$state"
case "${1:-}" in
  start) start "${2:-}" ;;
  library) library "${2:-}" ;;
  move) pointer m "$2" "$3" ;;
  click) pointer m "$2" "$3" s 60 d s 40 u ;;
  rclick) pointer m "$2" "$3" s 60 D s 40 U ;;
  dclick) pointer m "$2" "$3" s 60 d s 40 u s 80 d s 40 u ;;
  drag) pointer m "$2" "$3" s 60 d s 60 m $((($2 + $4) / 2)) $((($3 + $5) / 2)) s 60 m "$4" "$5" s 60 u ;;
  scroll) pointer m "$2" "$3" s 60 w "$4" ;;
  shot) WAYLAND_DISPLAY="$(qa_display)" grim "${2:?FILE.png}" ;;
  stats) stats "${2:-5}" ;;
  stop) stop ;;
  *) usage ;;
esac
