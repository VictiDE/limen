#!/bin/sh
# tools/effects-on-gpu.sh [OUTDIR]
#
# A look's effects (docs/animation-shaders.md, "A look's effects") on a real
# graphics card: what the project's tests cannot prove on a software
# renderer (lavapipe). Run it from limen's folder in a session on the
# machine with the card, with nothing else heavy running.
#
# It runs the effect tests on the card (not lavapipe), saves their pictures
# and the GPU times the watchdog measured, then lists what to look at by
# eye in a session with a look that has effects. Nothing is changed on the
# system; everything goes to OUTDIR (default ./effects-on-gpu-DATE).
#
#   CARGO_BUILD_JOBS  passed to cargo as it is
set -u

out=${1:-effects-on-gpu-$(date +%Y%m%d-%H%M%S)}
mkdir -p "$out" || exit 2
[ -f Cargo.toml ] && grep -q '^name = "limen"' Cargo.toml || { echo "run this from limen's folder" >&2; exit 2; }

if [ -n "${VK_ICD_FILENAMES:-}" ] && printf '%s' "$VK_ICD_FILENAMES" | grep -q lvp; then
    echo "VK_ICD_FILENAMES points at lavapipe: unset it to run on the card" >&2
    exit 2
fi
command -v vulkaninfo >/dev/null && vulkaninfo --summary > "$out/vulkaninfo.txt" 2>&1

echo "== the effect tests on the card"
# The budget test's 4 ms is lavapipe's: on a card the heavy post-process may
# stay under it, which the test reports instead of failing.
cargo test --release --test scenarios -- look_effects effects:: --test-threads=1 --nocapture \
    > "$out/tests.txt" 2>&1
status=$?
grep -E "^test |test result" "$out/tests.txt"
cp target/scenarios/look-fx-*.png target/scenarios/effects-*.png "$out/" 2>/dev/null

cat > "$out/CHECKLIST.txt" <<'EOF2'
What to look at by eye, in a session with a look that has effects (a look
with [effects] for open, close, minimize, restore, workspace and move, for
example one using the shipped builtin: effects), at the monitor's own
resolution and refresh rate:

1. The budget: the status file next to limen's socket
   ($XDG_RUNTIME_DIR/<socket>.shaders, one line per hook) says no effect
   was switched off while windows open, close, minimise and drag for a
   minute, and nothing stutters.
2. A first compile with a cold shader cache (remove the driver's cache,
   start a session): the first window opens at once, as limen's own; the
   look's effect from the next one on. No frame is missed.
3. wobbly and genie at 120 Hz or more: smooth, no tearing, no gaps
   between the grid's cells, nothing drawn past the monitor's edge.
4. A browser or a game (a dmabuf client) closing through dissolve-close:
   its last picture, not a black or empty one.
5. A full-screen video, opened and closed with effects on: direct
   scan-out comes back once the effect ends (with a debug socket,
   `limen debug NAME state`: the output's scan-out).
6. A device lost while a pipeline is made (tests/device_loss covers the
   person's shaders on lavapipe): switch looks quickly while the card is
   reset; limen goes on and the effect comes back on the new device.
7. Two monitors with different refresh rates: a workspace switch on one
   leaves the other still.
EOF2
echo "== results and the checklist in $out"
exit $status
