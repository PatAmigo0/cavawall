#!/usr/bin/env bash
# Run a throwaway cavawall beside the session's, and always take it down.
#
#   scripts/test-instance.sh <config.toml> [command...]
#
# The instance gets a runtime dir of its own - its own lock, control
# socket and log - so the real one is never touched, and its sound from
# scripts/fake-audio through a pipe, so nothing has to play. The command runs
# with these set:
#
#   PID     the test instance
#   CTL     cavawall aimed at it: $CTL status, $CTL reload
#   SILENT  touch it to silence the fake audio, rm it to make noise again
#
# With no command it runs until ctrl-c. The EXIT trap stops the instance and
# the fake audio however the command ends - an instance left behind is bars drawn on
# someone's screen. CAVAWALL_BIN picks the binary (target/release/cavawall);
# TEST_ENV adds environment, e.g. TEST_ENV=CAVAWALL_DEBUG=1; the log is
# $RT/log, printed on exit when TEST_LOG=1; TEST_AUDIO=live captures from
# PipeWire instead of the fake audio; TEST_WRAP runs the instance under a
# tool, e.g. TEST_WRAP="strace -fc -o /tmp/calls". The Hyprland plugin stays
# off unless TEST_PLUGIN=1: it serves one cavawall, and a test instance
# connecting to it would take it from the session's
set -u
here=$(cd "$(dirname "$0")" && pwd)
[ $# -ge 1 ] || { echo "usage: $0 <config.toml> [command...]" >&2; exit 2; }
want=${CAVAWALL_BIN:-$here/../target/release/cavawall}
bin=$(realpath -e -- "$want") || { echo "test-instance: no binary at $want" >&2; exit 1; }
cfg=$(realpath -e -- "$1") || { echo "test-instance: no config at $1" >&2; exit 1; }
# The subcommands $CTL runs, move and status among them, are cavawallctl's,
# found beside the binary: without it they fail and a test reads stale state
[ -x "$(dirname "$bin")/cavawallctl" ] || echo "test-instance: no cavawallctl beside $bin; \$CTL commands will fail" >&2
shift
RT=$(mktemp -d "${XDG_RUNTIME_DIR:-/tmp}/cavawall-test.XXXXXX")
chmod 700 "$RT"
mkfifo "$RT/pcm"
export SILENT=$RT/silent
export CTL="env XDG_RUNTIME_DIR=$RT $bin"
display=${WAYLAND_DISPLAY:-wayland-1}
case $display in /*) ;; *) display=${XDG_RUNTIME_DIR:-/run/user/$UID}/$display ;; esac

cleanup() {
    # The command's own children too: a trap that stops the instance but
    # leaves the command running has cleaned up nothing
    if [ -n "${CMD:-}" ]; then pkill -TERM -P "$CMD" 2>/dev/null; kill -TERM "$CMD" 2>/dev/null; fi
    [ -n "${PID:-}" ] && XDG_RUNTIME_DIR=$RT timeout 3 "$bin" stop >/dev/null 2>&1
    sleep 0.3
    for p in $(pgrep -f "^$bin --config $cfg$"); do kill -TERM "$p" 2>/dev/null; done
    sleep 0.3
    for p in $(pgrep -f "^$bin --config $cfg$"); do kill -KILL "$p" 2>/dev/null; done
    [ -n "${FAKE:-}" ] && kill -TERM "$FAKE" 2>/dev/null
    [ "${TEST_LOG:-0}" = 1 ] && cat "$RT/log"
    rm -rf "$RT"
}
trap cleanup EXIT INT TERM

pcm=CAVAWALL_PCM="$RT/pcm"
if [ "${TEST_AUDIO:-}" = live ]; then
    # The sound server's sockets are in the session's runtime dir, not this one
    run=${XDG_RUNTIME_DIR:-/run/user/$UID}
    pcm="PIPEWIRE_RUNTIME_DIR=$run PULSE_SERVER=unix:$run/pulse/native"
else
    FAKE_AUDIO_SILENT="$SILENT" "$here/fake-audio" "$RT/pcm" &
    FAKE=$!
fi
plugin=CAVAWALL_PLUGIN=0
[ "${TEST_PLUGIN:-0}" = 1 ] && plugin=CAVAWALL_PLUGIN=1
env XDG_RUNTIME_DIR="$RT" CAVAWALL_LOG_DIR="$RT/state" CAVAWALL_HYPR_RUNTIME="${XDG_RUNTIME_DIR:-}" WAYLAND_DISPLAY="$display" \
    $plugin $pcm ${TEST_ENV:-} setsid ${TEST_WRAP:-} "$bin" --config "$cfg" >"$RT/log" 2>&1 </dev/null &
sleep "${WARMUP:-2}"
PID=$(pgrep -f "^$bin --config $cfg$" | head -1)
export PID
if [ -z "$PID" ]; then
    echo "test-instance: did not start; log:" >&2
    cat "$RT/log" >&2
    exit 1
fi
# In the background and waited for: bash runs a trap only between commands,
# so a foreground command would hold off SIGTERM until it finished on its own
if [ $# -eq 0 ]; then
    echo "test-instance: pid $PID, ctrl-c to stop"
    sleep infinity &
else
    "$@" &
fi
CMD=$!
wait "$CMD"
