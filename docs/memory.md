# limen's memory in long use

What limen's process holds over a long session, how to see it, what was
found and fixed (after a soak run saw it grow), and what is left.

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

- the bytes Rust holds within 16 KB plus 128 bytes a cycle, plus one
  doubling of the registry's table (below, "A step of the registry's
  table"), of the baseline, and in one half of the cycles at least within
  8 KB plus 128 bytes a cycle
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
| before the fixes (main 2661d90 + the test), 4 runs | +115.3 to +116.1 KB | +151 to +320 KB | flat | **fails** (bound 41 KB) |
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

**A step of the registry's table** (2026-12-09). In the verification of
0.3.0-rc.4 the test failed once on the bytes Rust holds (+43158 over 200
cycles, bound 41984), and passed alone. 2000 cycles in one run (161 s)
show no slope beyond the tombstones': between steps the bytes held grow by
50 to 60 bytes a cycle, and they step up by +20 KB, +40 KB and +83 KB at
about the 490th, the 970th and the 1980th cycle, each the size of the
Wayland registry's table of globals (`wayland_backend`'s
`Vec<Option<Global>>`, 40 bytes an entry) as it doubles from 512, 1024 and
2048 entries. The table gains an entry for good each cycle (the unplugged
output's name, under its tombstone) and holds the outputs whose removal is
waiting out `REMOVE_AFTER` besides, so where it passes 256 entries, a
10 KB step, depends on how fast the host runs the cycles: near the end of
the 200 cycles, before the last reading or after it. A traced run of 200
cycles had it (its largest block kept: 20480 bytes, from
`Registry::create_global`); a run without it reads +22 to +26 KB, one with
it and the event loop's tables grown with it (calloop's sources and timer
wheel, which follow the most removals waiting at once) about 43 KB.

The test now counts that step once at its size (`REGISTRY_SLOT`,
`registry_step`), and takes a third reading at rest half way: what is kept
per cycle grows both halves, a step of capacity only one, so the bytes held
must grow by no more than 8 KB plus 128 bytes a cycle in at least one of
the halves (a run: +12342 then +12262 bytes). The bound on the whole is
16 KB, 128 bytes a cycle and one doubling of the table.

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
| main (2661d90 + the `memory` state) | 161 → 761 | 112 → 709 | 67 → 210 | – | 3 → 27 | 55 → 559 |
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
desktop's in daily use).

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

## GPU memory

### How to look

`limen debug NAME gpu-memory table` (or `gpu-memory` for JSON) lists every
texture and buffer limen has in wgpu's allocator, item by item
(`render::accounting`): its kind (`output`: working images, glass ladders,
backend targets; `material`: the material pass's buffers; `effects`:
animation layers; `surface`: shm surfaces' copies; `cursor`; `capture`;
`scanout`; `renderer`; `verify`: the damage check's reference; `debug`;
`wgpu`: wgpu's own, unlabelled), its owner (an output, `window 3
wl_surface@45`, a capture session), what it is, its format, size and mips.
Each is labelled `limen|KIND|OWNER|WHAT|FORMAT|WxH|MIPS` when made, and the
report reads gpu-allocator's own report back: nothing is tracked while
limen runs, and the items add up to the allocator's `allocated` by
construction (the table's last line checks it, against wgpu's own counters
too). Then the allocator's blocks (each block's size, use and largest free
range: what it reserved, and how fragmented), what limen allocated outside
the allocator (DRM scan-out images, three per output) and, counted apart,
the clients' dmabufs it reads (theirs, not limen's). Not counted anywhere:
the driver's own memory (contexts, pipelines, command buffers) and the
nested backend's swapchain.

A session without a debug socket: `kill -USR2 PID` writes the same as
`SOCKET.gpu-memory.txt` and `.json` next to limen's Wayland socket (mode
0600). `limen --features` lists `gpu-memory-report` where that works; an
older limen dies of SIGUSR2.

On lavapipe the device memory is also `memfd:allocation` in
`/proc/PID/smaps`, which matches the report's total (reserved). On a card,
`nvidia-smi` gives the process's total, which adds the driver's own.

### What was measured, and done

Measured on lavapipe (2026-12-06), release builds, with victi-shell's
real scenes driven by its e2e harness (`Session` of `tests/e2e/run.py`,
headless, a private runtime directory): two 1920x1080 outputs, the bar's
glass islands, the dock, the desktop widgets, six stub windows (one full
screen), the window animation shaders on (open, close, resize), the
overview, the launcher and the notification centre (a drop sheet) opened
once, the lock face (victi-lock with `test-auth`) once, then at rest, dark
(`power off`), woken and after `memory trim`. "Held" is what the
allocator reserved (limen's GPU memory); "allocated" what its items take.
**A card's numbers differ**: on a card the clients' surfaces are their own
dmabufs (the 75 to 99 MiB of `surface` here are shm copies only lavapipe's
clients need), DRM adds three scan-out images per output (8 MiB each at
1080p, outside the allocator), and the driver's own memory is not counted.

| point | before: held (allocated) MiB | after: held (allocated) MiB | output images, before → after |
|---|---|---|---|
| start | 448 (242) | 312 (242) | 208 → 208 |
| six windows, one full screen | 448 (287) | 328 (287) | 208 → 208 |
| overview open | 448 (303) | 360 (303) | 208 → 208 |
| launcher open | 448 (289) | 328 (289) | 208 → 208 |
| drop sheet open | 448 (291) | 328 (291) | 208 → 208 |
| locked | 448 (308) | 284 (223) | 208 → 123 |
| at rest | 448 (284) | 268 (199) | 208 → 123 |
| dark | 448 (284) | 136 (92) | 208 → 16 |
| after `memory trim` | 448 (284) | 170 (125) | 208 → 50 |

limen woke once in 10 s at rest in both (the debug socket's own request).

What took it, before (at rest): per output the working image (17 MiB:
`Rgba16Float`, 2048x1080 with the 128 pixels composed across the seam to
the other output), the glass ladder (78 MiB: base 17, scratch 17, chains A
and B 23 each, 7 mips at 2048x1088), and the headless backend's target (8);
the clients' shm copies; and 164 MiB of the allocator's 128 MiB blocks
holding nothing.

The reductions, each its own commit:

1. **Allocator blocks of 16, then 32 MiB** (`render::device::MEMORY_HINTS`;
   wgpu's default takes 128 MiB device blocks, growing to 256, and 64 MiB
   host blocks, and keeps the first of each): held − allocated went from
   164 to 69 MiB at rest, 448 → 312 MiB at the start. Allocations larger
   than a block get their own, of their size. Blocks of 4 MiB were tried
   first and held less (211 MiB at rest, 12 of them free), but wgpu stages
   every shm upload in a host allocation of its own, and one larger than a
   host block is a `vkAllocateMemory` (on lavapipe a memfd mapped and
   zeroed) each time: a full 1440p shm frame cost 14 to 18 ms of CPU
   instead of 3.6 to 5, and the shell's e2e glide check failed twice under
   load; with these blocks 3.9 to 6.5 ms (the perf bench's `video-1440`
   painted in full). Risk: an upload larger than 16 MiB (a whole 4K shm
   frame) still gets its own staging allocation; more blocks mean more
   `vkAllocateMemory` calls; not measured on a card. Smaller blocks would
   need limen to stage shm uploads itself (a staging belt kept between
   frames), not done.
2. **The ladder without its full-resolution levels** unless a blur under
   2.83 px reads them (`render::passes::backdrop::Pyramid::fine`): 78 → 37
   MiB per 1080p output, the same picture bit for bit (the materials
   suite's pixel tests, `tests/perf/vram.rs`). A pyramid keeps the levels
   600 frames after the last capture that read them, and no later than the
   first frame 10 s after it (`FINE_GRACE_TIME`): an output at rest draws a
   frame a minute or so, and counted in frames alone, levels the lock
   face's glass read once stayed for hours (208 MiB of
   output images at rest instead of 123). Found here: a
   client's material shader (version 5: the desktop widgets' ring) reads
   every σ below its blur, so the output that shows one keeps the fine
   levels while it does (the "before lock" rows; after the lock's
   `forget` the ring was under a window).
3. **Dark outputs keep no images** (`OutputRenderState::release`): working
   image, ladder, animation layers; 268 → 136 MiB. Their next frame is
   drawn in full anyway. The DRM scan-out images stay.
4. **An output with no glass for 120 frames lets go of its ladder** (a
   full-screen window over every glass surface, high contrast); not
   reached in the walk above (both outputs kept glass on screen); 37 MiB
   per 1080p output where it is (`tests/perf/vram.rs`).
5. **Trim when short of memory** and on `memory trim`
   (`OutputRenderState::trim`): every ladder and animation layer; 268 →
   170 MiB.

Looked at and left (not limen's memory, or no gain):

- **Damage history**: rectangles only, no image copies.
- **One pyramid per output**, already shared by every glass and capture on
  it; captures with several areas reuse it.
- **Animation layers** (two working-size images) exist only while an
  animation runs; never at rest.
- **MSAA**: none (sample count 1 everywhere).
- **Cursor and icon images**: under 0.1 MiB.
- **Material shader pipelines**: no memory in the allocator (driver
  memory).
- **Clients' dmabufs**: theirs; listed apart (count and size).
- **Cheaper formats**: the working image and ladder are `Rgba16Float`
  because the glass is composed in linear light; `Rg11b10Ufloat` would
  halve them but has no alpha and 6- and 5-bit mantissas, which band in
  dark gradients under glass. Not changed: the picture would change, so
  it would need a `[render]` setting, and its default would stay the
  exact one.

What is left, largest first: the working image and the ladder's base,
17 MiB each per 1080p output (the base is the full output, though most
captures read a strip: sizing it to the captures' areas would save most
of it, at the cost of a pyramid made again when they grow); the ladder's
scratch (8.5); DRM's three scan-out images (24).

### On the card

A real session (0.2.4-1, before all of this; RTX 4060, two 1080p
outputs), `nvidia-smi` per process: limen 516 MiB, the shell's two scaena
hosts 222 and 100, metator 100; 938 in all. What limen's 516 most likely
are (from the code, not measured on the card): wgpu's 128 MiB first block
and its growth to 256 (the two outputs' working images and 78 MiB ladders
are 190 MiB allocated), the 64 MiB host block, DRM's six scan-out images
(50 MiB), and the driver's own per-process memory. With this branch the
same scene should hold about 110 MiB allocated (150 with a client
material shader on an output, which keeps that output's finest ladder
levels; none with `[render] material_shaders = false`), some tens of MiB
of free block space, the scan-out images and the driver's own: roughly 200
to 250 MiB instead of 516. To see it on the card: `kill -USR2 $(pidof limen)` with a
build of this branch, the table in `$XDG_RUNTIME_DIR/<socket>.gpu-memory.txt`,
and `nvidia-smi --query-compute-apps=pid,process_name,used_memory
--format=csv` beside it (the report counts the scan-out images too; the
difference is the driver's own memory).

### Bounded

`tests/perf/vram.rs`: the standard scene (two 1920x1080 outputs, each with
a wallpaper, a glass bar and windows) stays within what it took when the
bound was set plus 5 %; the ladder without its finest levels draws the same
picture byte for byte, and gets them for a fine blur and lets go of them
600 frames or 10 s after, whichever comes first; dark outputs, outputs without glass for 120 frames and
`memory trim` keep no ladder.

### Effects over windows

What effects over windows take (`docs/window-effects.md`), measured by
`tests/perf/window_fx.rs` on lavapipe (2026-12-06): one 1280x720 output,
a striped full-screen window and six translucent windows, after three
frames; "output images" are the working image, the glass ladder and the
animation layers (`Kind::Output` and `Kind::Effects`).

| six windows | output images MiB | allocated MiB |
|---|---|---|
| no effect | 7.0 | 23.4 |
| blur (σ 12), rounded corners, shadow | 22.8 | 39.2 |
| and an animated window shader | 36.9 | 47.1 |

Corners, shadows, dim and colour take nothing (the shadow quads bind the
renderer's 4-byte `blank texel`). Blur makes the output's glass ladder
without its finest levels (15.8 MiB here, 2.25 working images; about 37
MiB at 1080p), shared with every other glass of the output, as a bar's
glass would. A window shader keeps the output's two animation layers (two
working images: 14.1 MiB here, 34 at 1080p) while a window using it is on
the output. The test bounds each at those sizes.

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
# its GPU memory, item by item
limen debug NAME gpu-memory table
kill -USR2 PID   # writes SOCKET.gpu-memory.txt and .json
# the GPU memory bounds (lavapipe)
VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json cargo test --test perf vram -- --nocapture
```
