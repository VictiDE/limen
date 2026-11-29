#!/bin/sh
# Shows limen as a window in the Wayland session this runs in: two windows
# (a colourful test picture and stripes over colour blocks) side by side and
# a glass panel along the bottom over both, placed by limen itself
# (--fallback-placement, no window manager).
#
#   try.sh [limen options...]      e.g. try.sh --nested-present shm
#
# Ctrl+Alt+G grabs the keyboard and pointer (the title says so) and
# releases them. Closing the window stops everything; so does Ctrl+C here.
# limen and stub-client are taken from next to this script, else from
# target/release of the checkout it is in. See docs/nested.md.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
bin=$here
[ -x "$bin/limen" ] || bin=$here/../target/release
[ -x "$bin/limen" ] || { echo "no limen next to $0 or in target/release" >&2; exit 1; }
[ -n "${WAYLAND_DISPLAY:-}" ] || { echo "run this inside a Wayland session" >&2; exit 1; }
: "${XDG_RUNTIME_DIR:?XDG_RUNTIME_DIR is not set}"

socket=limen-try-$$
"$bin/limen" --backend nested --socket "$socket" --fallback-placement "$@" &
limen=$!
clients=
trap 'kill $clients $limen 2>/dev/null || true' INT TERM
i=0
while [ ! -S "$XDG_RUNTIME_DIR/$socket" ]; do
    kill -0 "$limen" 2>/dev/null || { wait "$limen" || exit $?; exit 1; }
    i=$((i + 1))
    [ "$i" -lt 300 ] || { echo "limen did not start" >&2; kill "$limen"; exit 1; }
    sleep 0.1
done

WAYLAND_DISPLAY=$socket "$bin/stub-client" \
    --window wallpaper=000000 --pattern showcase \
    --window stripes=000000 --pattern stripes >/dev/null &
clients="$clients $!"
WAYLAND_DISPLAY=$socket "$bin/stub-client" \
    --layer panel=00000000 --layer-anchor bottom,left,right --layer-size 0x120 \
    --layer-exclusive 0 \
    --material 'inset=16;radius=28;blur=18;refraction=10,22;tint=ffffff,0.12;rim=0.6,1.5' \
    >/dev/null &
clients="$clients $!"

status=0
wait "$limen" || status=$?
kill $clients 2>/dev/null || true
exit "$status"
