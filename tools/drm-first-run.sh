#!/bin/sh
# tools/drm-first-run.sh [OUTDIR] [LIMEN ARGUMENTS...]
#
# The first run of limen on DRM (docs/drm.md, "First run"). Run it from a
# text console login: switch to a free VT (Ctrl+Alt+F3), log in, run this.
# Not from a terminal inside another compositor, not over ssh.
#
# It writes the probe report, starts `limen --backend drm` with two test
# windows (a test pattern, glass over it) for LIMEN_SECONDS seconds
# (default 30), after which limen stops by itself and the console comes
# back. Ctrl+Alt+Backspace stops it earlier; Ctrl+Alt+F2 (or the VT of the
# other session) switches away at any time. Everything goes to OUTDIR
# (default ~/limen-drm-run-DATE).
#
#   LIMEN_BIN      directory with limen and stub-client (default: this
#                  script's directory, then target/release next to it)
#   LIMEN_SECONDS  how long limen runs (default 30)
#   RUST_LOG       log filter (default info,limen=debug)
set -u

here=$(cd "$(dirname "$0")" && pwd)
bin=${LIMEN_BIN:-$here}
[ -x "$bin/limen" ] || bin="$here/../target/release"
[ -x "$bin/limen" ] || { echo "no limen binary in $bin; set LIMEN_BIN" >&2; exit 2; }

out=${1:-$HOME/limen-drm-run-$(date +%Y%m%d-%H%M%S)}
[ $# -gt 0 ] && shift
secs=${LIMEN_SECONDS:-30}
socket=limen-drm-test
mkdir -p "$out" || exit 2

case "$(tty)" in
/dev/tty[0-9]*) ;;
*)
    echo "not on a text console ($(tty)); switch to a free VT and log in there" >&2
    exit 2
    ;;
esac

{
    echo "date: $(date -Is)"
    echo "tty: $(tty)"
    echo "user: $(id)"
    echo "kernel: $(uname -a)"
    cat /proc/driver/nvidia/version 2>/dev/null
    echo "session: ${XDG_SESSION_ID:-?} $(loginctl show-session "${XDG_SESSION_ID:-}" -p Type -p Seat -p VTNr -p Active 2>/dev/null | tr '\n' ' ')"
    echo "args: $*"
} > "$out/environment.txt"

echo "probe..."
"$bin/limen" --drm-probe "$@" > "$out/probe.txt" 2> "$out/probe.log"
echo "probe exit status $?" >> "$out/probe.txt"

echo "limen on DRM for $secs s; Ctrl+Alt+Backspace stops it, Ctrl+Alt+F2 switches away"
sleep 2
RUST_LOG=${RUST_LOG:-info,limen=debug} timeout -k 5 -s TERM "$secs" \
    "$bin/limen" --backend drm --socket "$socket" --fallback-placement \
    --screenshot-on-exit "$out/last-frame.png" "$@" \
    > "$out/limen.stdout" 2> "$out/limen.log" &
limen=$!

# Clients once the socket is there.
i=0
while [ $i -lt 100 ] && [ ! -S "${XDG_RUNTIME_DIR:-/nonexistent}/$socket" ]; do
    sleep 0.1
    i=$((i + 1))
done
client=
if [ -S "${XDG_RUNTIME_DIR:-/nonexistent}/$socket" ]; then
    WAYLAND_DISPLAY=$socket "$bin/stub-client" \
        --window back=000000 --pattern showcase \
        --window glass=00000000 \
        --material 'rect=40,40,400,240;radius=24;blur=20;refraction=12,24;tint=ffffff,0.1;rim=0.5,1.5' \
        > "$out/client.log" 2>&1 &
    client=$!
fi

wait $limen
status=$?
[ -n "$client" ] && kill "$client" 2>/dev/null
echo "limen exit status $status (124: stopped by the timeout, as planned)" | tee "$out/result.txt"

journalctl -k -b --since "-10min" --no-pager > "$out/kernel.log" 2>&1 ||
    dmesg > "$out/kernel.log" 2>&1
grep -E "WARN|ERROR|modeset|TEST_ONLY|output configured|no page-flip|without fences|cannot" \
    "$out/limen.log" | head -40 > "$out/highlights.txt"

echo "logs in $out:"
ls -l "$out"
echo
cat "$out/highlights.txt"
