# limen's memory in long use

What limen's process holds over a long session, how to see it, what was
found and fixed (after a soak run and
T8 in the notes), and what is left.

## How to look

- **The debug state's `memory`** (and the debug request `memory [trim]`):
  malloc's counts (`in_use`, `free` in its arenas, `mapped` on their own,
  `arenas_bytes`, `arenas`; glibc's `mallinfo2` and `malloc_info`), the bytes
  Rust holds (`rust_live`: limen's own code and its Rust crates, smithay and
  wgpu, counted by `heap::CountingAlloc`, the binary's allocator; the
  difference to `in_use` is the C libraries', above all the Vulkan driver),
  and the shm upload buffer among them (`upload_scratch`). `memory trim`
  polls the GPU device and gives malloc's free pages back first.
  `gpu.objects` has limen's GPU objects and the device allocator's bytes.
- **`/proc/PID/smaps`** by kind: `[heap]` (malloc's main arena), anonymous
  `rw-p` (the other threads' arenas, blocks mapped on their own), anonymous
  `r-xp`/`r--p` (code made at run time: llvmpipe's compiled shaders on
  lavapipe), `memfd:allocation` (lavapipe's device memory, the GPU memory
  of a software device).
- **`tests/memory`**: the regression test below; with
  `LIMEN_MEMORY_TRACE=1` it says where what Rust still holds after the
  cycles was allocated, grouped by backtrace.

## The regression test

`tests/memory` (`windows_and_outputs_coming_and_going_leave_nothing_behind`,
a binary of its own so that nothing else allocates meanwhile): a headless
compositor in the test process on lavapipe; each cycle plugs in an output
(four kinds in turn: fractional scales, rotated, flipped), opens three
stub windows on it (a plain one, a glass one with blur, a translucent one
with a subsurface and a popup), waits until they are drawn, ends their
clients and unplugs the output. After 20 warm-up cycles, 200 more
(`LIMEN_MEMORY_CYCLES`) must leave:

- the bytes Rust holds within 16 KB plus 128 bytes a cycle of the baseline
  (the 128 bytes: the name of each unplugged output's global is kept by a
  tombstone global so that it is never given to another output, by
  design, `protocol::output`; the upload scratch is not counted, it follows
  the largest recent upload by design);
- malloc's blocks in use (Rust's and the C libraries') within 4 MB;
- the renderer's GPU objects (texture views, buffers, bind groups,
  samplers, pipelines, texture and buffer bytes) at most at the baseline;
- the clients and their objects, the process's descriptors and every
  per-output entry (`output_residue`) as they were.

Measured (lavapipe, debug build, 200 cycles, 21 to 28 s each):

| | Rust bytes held | malloc in use (scratch apart) | GPU objects, fds, objects, output residue | test |
|---|---|---|---|---|
| before the fixes (main dc4bdc9 + the test), 4 runs | +115.3 to +116.1 KB | +151 to +320 KB | flat | **fails** (bound 41 KB) |
| after, 4 runs | +22.0 to +26.0 KB | +55 to +192 KB | flat | passes |

**Read at rest** (2026-12-01). With the parts tested together the
test failed once in a full parallel run (malloc's blocks in use +4.8 MB,
bound 4 MB) and passed alone. The readings were taken after a quiet time
(the output globals' removal and a second, 6 s) but nothing made sure the
GPU had finished: on lavapipe under load the last frames' work may still be
running seconds later (a soak run saw frames 6.5 to 7 s late at a load
of 15 to 27), and what a submission holds in the driver (its command
buffers, the rasterizer's bins for outputs up to 1920 × 1080 at scale 2) is
let go of only once it is done. Both readings are now taken at rest
(`cycles::at_rest`: the frame current, every submission finished and
cleaned up, `poll(Wait)`, then the trim), and the test says whether work
was still in flight when the quiet time ended, so a failure with nothing in
flight is memory kept. Nine runs to find out, each with the reading
sampled every half second for 4 to 12 s afterwards: inside a full parallel
run of limen's tests (+52 to +192 KB), the same under twelve busy loops at a
load of 17 to 24 (+180 to +218 KB), and with lavapipe on one thread under
sixteen at a load of 25 (+43 to +316 KB, 80 s a run): never near the bound,
and no reading moved by more than 3 KB afterwards, so none of them caught
work in flight and none showed memory kept under load. The +4.8 MB was not
reproduced; the bound stays 4 MB.

## What was found

Three things of limen's own grew without end; each is fixed.

1. **Every output kept every surface that ever entered it.** smithay's
   `Output` remembers the surfaces it sent `wl_surface.enter` for (to send
   `leave` later) and drops dead ones only in `Output::cleanup`, which
   smithay leaves to the compositor ("call it before every flush"); limen
   never called it. So each output kept an entry for every window,
   subsurface and popup it ever showed, for its whole life (the first
   output: the session's). Fixed: `Limen::after_dispatch` sweeps every
   output.
2. **The cursor plane's state of every output that ever was.**
   `PlaneCursors` keeps a state per output name; `forget_output` existed
   but was never called, so every plugged output (a monitor, a dock, a
   projector, each output change of a walk) left an entry. Fixed: called
   when the output leaves, and listed in `output_residue` so that the
   output tests (`tests/robust/outputs.rs`, `tests/memory`) see it.
3. **The shm upload scratch kept its largest size for the session.** shm
   pixels are copied through one buffer on their way to the GPU, kept
   between uploads; it grew to the largest upload ever (a 4K window: 33 MB)
   and stayed. Now (`render::import::UploadScratch`) a scratch above 4 MB is
   given back once 120 imports in a row (two seconds of a client drawing at
   60 Hz) used under a quarter of it. In the walk after the fix limen's Rust
   bytes went from 8.3 MB (5.9 of them the scratch) to 2.7 MB (0.5).

Not a leak, by design: each unplugged output's global name stays taken by
a tombstone global (about 110 bytes per plug), so that a program that
keys outputs by global name (victi-lock) never mistakes a new output for
an old one.

## What the walks show

`victi-soak run --minutes 30 --seed 942` (the whole session headless on
lavapipe, the build host loaded), limen sampled beside it every 20 s
(smaps by kind, the debug state's `memory`):

| run | limen RSS+swap MB, start → end | PSS+swap MB | malloc in use MB | of it Rust MB | free in arenas MB | run-time code mappings |
|---|---|---|---|---|---|---|
| main (dc4bdc9 + the `memory` state) | 161 → 761 | 112 → 709 | 67 → 210 | – | 3 → 27 | 55 → 559 |
| main + the Rust count | 162 → 706 | 102 → 621 | 65 → 228 | 4.6 → 16.2 | 3 → 27 | 48 → 550 |
| with the fixes | 141 → 820 | 85 → 756 | 206 (9th minute) → 261 | 8.3 → 2.7 | 16 → 46 | 319 (9th minute) → 647 |

(The third run's sampler started in its ninth minute; the start columns
of RSS and PSS are the soak's own samples. The walks are random beyond
their seed: what the session answers, and so how far each one gets in 30
minutes, varies; the three are alike, not equal.)

So in a walk **limen's own heap is flat** (a few MB, the upload scratch
most of it) and the growth is **the Vulkan driver's: lavapipe**. A
20-minute walk with limen under jemalloc's heap profiler
(`LD_PRELOAD=libjemalloc.so.2`, `MALLOC_CONF=prof:true`, the growth between
its first and last dump) put 166 of the 175 MB it grew by inside
`libvulkan_lvp.so` (Mesa 26.3.1, stripped; no debug information was to be
had for this build):

- 86.5 MB allocated by lavapipe while wgpu resets a command encoder's pool
  after a submission (`Queue::submit` → `Device::maintain` →
  `CommandEncoder::reset_all` → `vkResetCommandPool`): 61.6 MB from frames,
  16.4 MB from screen captures, 8.4 MB from screenshots;
- 71.4 MB on lavapipe's own threads (its queue thread, where llvmpipe
  compiles shader variants as it meets new state, and its rasterizer
  threads); the run-time code mappings growing with it (one `r-xp` and
  one `r--p` per compiled function) are those variants;
- what limen's Rust allocated and kept: about 4 MB (the upload scratch,
  then larger than now).

The isolating loops do not grow it (`tests/memory`: malloc in use within
0.3 MB over 200 cycles; a loop of the same kind through the binary
before the fixes, an output, one to five stub windows, a power cycle or a
screenshot each time: its private anonymous memory 50.6 → 53.6 MB from
the 60th to the 300th cycle, after 29 → 50.6 MB in the first 60), so it is
something of mixed use over time: more state combinations, captures, many outputs at mixed
scales. It is the driver's memory, held for the process and never given
back; on the RTX 4060 the driver is NVIDIA's and none of this applies as
such — limen's behaviour there was **not measured** (the card is a
owner's).

**malloc's bounds were not applied to limen.** Unlike the scene host
(`scaena/victi/memory.md`, "A host that starts and stops scenes"), what
grows is memory in use, not memory freed and kept: free memory in the
arenas stayed at 3 to 46 MB of 70 to 307 MB in every walk (at most 15 %).
limen has 12 arenas on lavapipe (its rasterizer threads), few on a card.
Bounding them could give back at most that free part; a walk with
`MALLOC_ARENA_MAX=2` was not run.

The device memory (`memfd:allocation`, lavapipe's GPU memory) rose in
steps to 320 and 448 MB in the walks and came down when the allocator
freed its blocks (found in a soak run): wgpu's allocator's high-water mark on a
software device.

## The card out of memory at a modeset

See `docs/gpu-errors.md`, "The card out of memory": scan-out buffers the
card refuses for memory are tried again after limen lets go of what it can
make again, and an output left without buffers is tried again by itself
with back-off. Tested in isolation; **not proven on hardware**.

## Method, to run again

```sh
# the regression test (lavapipe)
VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json cargo test --test memory -- --nocapture
# what Rust still holds after it, by backtrace (slow; no bound is checked)
LIMEN_MEMORY_TRACE=1 LIMEN_MEMORY_CYCLES=40 cargo test --test memory -- --nocapture
# a running limen's heap
limen debug NAME memory
limen debug NAME memory trim
```
