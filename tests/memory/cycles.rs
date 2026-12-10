//! Windows and outputs coming and going: limen keeps nothing of them.

use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use crate::harness::Compositor;

/// The outputs plugged in, one per cycle, in turn: scales, a rotation, a
/// flip (each kind seen once in the warm-up).
const SPECS: [&str; 4] = [
    "800x600@1.5+1280+0",
    "1280x720@2+1280+0:transform=90",
    "1024x768@1.25+1280+0",
    "1600x900+1280+0:transform=flipped",
];

/// The windows of a cycle: a plain one, a glass one (a blur capture of the
/// output behind it), a translucent one with a subsurface and a popup.
const WINDOWS: [&[&str]; 3] = [
    &["--window", "mem-plain=3366aa", "--pattern", "stripes"],
    &[
        "--window",
        "mem-glass=00000000",
        "--material",
        "inset=4;radius=12;blur=8;opacity=0.9;frost=0.3",
    ],
    &[
        "--window",
        "mem-sub=80cc6633",
        "--subsurface",
        "aa3366",
        "--popup",
        "33aa66",
    ],
];
const APP_IDS: [&str; 3] = ["mem-plain", "mem-glass", "mem-sub"];

/// Cycles before the baseline: every kind of output and window seen, the
/// renderer's caches and the driver's shader variants made.
const WARMUP: usize = 20;

/// What each cycle may keep for good: the name of its output's global,
/// held by a tombstone global in the registry so that it is never given to
/// another output (`protocol::output`, by design; about 110 bytes).
const KEPT_PER_CYCLE: usize = 128;

/// What the bytes Rust holds may vary by besides (`docs/memory.md`: 22 to
/// 25 KB over 200 cycles in all with the fixes, 116 KB before them).
const RUST_SLACK: usize = 16 << 10;

/// One entry of the Wayland registry's table of globals
/// (`wayland_backend`'s `Vec<Option<Global>>`: 40 bytes). The table holds
/// limen's globals, a tombstone for every output unplugged so far (one
/// entry kept for good per cycle, by design) and the outputs whose removal
/// is still waiting out [`limen::protocol::output::REMOVE_AFTER`] (about
/// forty at this test's pace, fewer on a slower host). It grows by
/// doubling, and a doubling adds the whole old table at once: from 256 to
/// 512 entries, 10 KB, which falls near the end of the 200 measured cycles
/// (the traced run's largest new block: 20480 bytes, from
/// `Registry::create_global`), before or after the last reading depending
/// on how many removals are waiting, that is on how fast the host runs the
/// cycles. Such a step lands in one half of the cycles; what is kept per
/// cycle grows both (the check by halves below).
const REGISTRY_SLOT: usize = 40;
/// At least as many entries as the table can have before the measured
/// cycles begin, the removals waiting at the fastest pace included: where
/// the doubling counted is found from.
const GLOBALS_AT_START: usize = 96;

/// The registry's table doubling once, past the entries it has after
/// `total` cycles.
fn registry_step(total: usize) -> usize {
    REGISTRY_SLOT * (GLOBALS_AT_START + WARMUP + total).next_power_of_two() / 2
}

/// How far malloc's blocks in use (Rust's and the C libraries': the
/// Vulkan driver, libwayland) may be above the baseline, but for one step
/// ([`MALLOC_STEP`]).
const MALLOC_BOUND: usize = 4 << 20;

/// A step of malloc's blocks in use that comes once and stays, in one half
/// of the cycles only (the Vulkan driver's, with Rust's bytes flat: +4.6 MB
/// between cycles 60 and 80 of 200, then flat to the end, on a loaded
/// machine). A leak grows both halves.
const MALLOC_STEP: usize = 6 << 20;

fn cycles() -> usize {
    std::env::var("LIMEN_MEMORY_CYCLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200)
}

/// What limen holds, read between cycles.
#[derive(Debug, Clone, PartialEq)]
struct Held {
    rust: usize,
    scratch: usize,
    malloc: usize,
    /// The renderer's GPU objects: texture views, buffers, bind groups,
    /// samplers, pipelines, and the bytes of textures and buffers.
    gpu: [u64; 7],
    clients: usize,
    objects: usize,
    fds: usize,
    outputs: Vec<(&'static str, String)>,
}

impl Held {
    fn take(c: &Compositor) -> Self {
        let objects = c.state.renderer.gpu.objects_json();
        let n = |k: &str| objects[k].as_u64().unwrap_or(0);
        let clients = limen::protocol::limits::client_objects(&c.state.display_handle);
        Self {
            // The shm upload scratch apart: it follows the largest recent
            // upload by design (`render::import::UploadScratch`).
            rust: limen::heap::rust_live().expect("the counting allocator is installed")
                - c.state.renderer.upload_scratch_bytes(),
            scratch: c.state.renderer.upload_scratch_bytes(),
            malloc: limen::heap::malloc_counts().map_or(0, |m| m.live())
                - c.state.renderer.upload_scratch_bytes(),
            gpu: [
                n("texture_views"),
                n("buffers"),
                n("bind_groups"),
                n("samplers"),
                n("render_pipelines"),
                n("texture_bytes"),
                n("buffer_bytes"),
            ],
            clients: clients.len(),
            objects: clients.iter().map(|c| c.objects).sum(),
            fds: std::fs::read_dir("/proc/self/fd").map_or(0, |d| d.count()),
            outputs: c.state.output_residue(),
        }
    }
}

fn spawn(c: &Compositor, args: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_stub-client"))
        .args(args)
        .env("XDG_RUNTIME_DIR", c.runtime_dir())
        .env("WAYLAND_DISPLAY", &c.state.socket_name)
        .env_remove("WAYLAND_SOCKET")
        .stdout(Stdio::null())
        .spawn()
        .expect("starting stub-client")
}

/// Runs the compositor until the frames are current and a little longer
/// (wgpu destroys what was dropped once the GPU is done with it, at a
/// later poll; output globals are removed after a while).
fn quiet(c: &mut Compositor, for_: Duration) {
    c.settle();
    let until = Instant::now() + for_;
    while Instant::now() < until {
        c.dispatch(Duration::from_millis(5));
    }
}

/// Brings limen to rest before a reading: the frame current, every
/// submission to the GPU finished and cleaned up (the driver lets go of what
/// a submission holds, its command buffers and the rasterizer's bins, and
/// wgpu resets its encoder's pool, only once it is done), then malloc's free
/// pages given back. Says whether work was still in flight when the quiet
/// time ended: under load lavapipe runs seconds behind (frames 6.5 to 7 s
/// late at a load of 15 to 27 in a soak run), and a reading taken then
/// counted what the last frames held (+4.8 MB once,
/// in a full parallel run). A failure with nothing in flight
/// is memory kept, not memory on its way.
fn at_rest(c: &mut Compositor) -> bool {
    c.settle();
    let device = c.state.renderer.gpu.device.clone();
    let in_flight = !device
        .poll(wgpu::PollType::Poll)
        .is_ok_and(|status| status.is_queue_empty());
    limen::render::device::wait_for_gpu(&device, None, Duration::from_secs(60))
        .expect("the GPU finishing its work");
    // What finished is cleaned up at the next poll, and the frame loop goes
    // on from there.
    c.state.renderer.gpu.poll();
    c.dispatch(Duration::from_millis(5));
    c.settle();
    limen::heap::trim();
    in_flight
}

/// One cycle: an output plugged in, three windows opened and shown,
/// closed (their clients gone), the output unplugged.
fn cycle(c: &mut Compositor, n: usize) {
    let name = format!("MEM-{n}");
    let spec = format!("{}:name={name}", SPECS[n % SPECS.len()]);
    c.state
        .headless_add_output(spec.parse().unwrap())
        .expect("plugging in an output");
    let children: Vec<Child> = WINDOWS.iter().map(|args| spawn(c, args)).collect();
    c.wait_for_windows(&APP_IDS);
    for child in &children {
        // SAFETY: a signal to a child of this process, not yet reaped.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    }
    for mut child in children {
        child.wait().expect("waiting for stub-client");
    }
    c.run_until("the windows to go", |c| {
        c.state.scene.toplevels().next().is_none()
            && limen::protocol::limits::client_objects(&c.state.display_handle).is_empty()
    });
    c.state
        .headless_remove_output(&name)
        .expect("unplugging the output");
    c.settle();
}

#[test]
fn windows_and_outputs_coming_and_going_leave_nothing_behind() {
    limen::heap::CountingAlloc::installed();
    let mut c = Compositor::start_fallback("memory-cycles");
    quiet(&mut c, Duration::from_millis(300));
    for n in 0..WARMUP {
        cycle(&mut c, n);
    }
    // The retired output globals go (`protocol::output::REMOVE_AFTER`).
    let settle_for = limen::protocol::output::REMOVE_AFTER + Duration::from_secs(1);
    quiet(&mut c, settle_for);
    let busy_at_base = at_rest(&mut c);
    let base = Held::take(&c);
    crate::trace::arm();
    let total = cycles();
    let half = total / 2;
    let mut mid = None;
    let started = Instant::now();
    for n in WARMUP..WARMUP + total {
        cycle(&mut c, n);
        if n - WARMUP + 1 == half && !crate::trace::wanted() {
            // A reading at rest half way: what grows in both halves is
            // kept per cycle, a step of a table's capacity is in one.
            quiet(&mut c, settle_for);
            at_rest(&mut c);
            mid = Some(Held::take(&c));
        }
        if (n - WARMUP + 1).is_multiple_of(20) {
            let at = Held::take(&c);
            eprintln!(
                "after {} cycles: Rust {:+} bytes, malloc in use {:+}",
                n - WARMUP + 1,
                at.rust as i64 - base.rust as i64,
                at.malloc as i64 - base.malloc as i64
            );
        }
    }
    quiet(&mut c, settle_for);
    let busy_at_end = at_rest(&mut c);
    let now = Held::take(&c);
    crate::trace::report();
    eprintln!(
        "{total} cycles in {:.0?}: Rust {} -> {} bytes, malloc in use {} -> {} (upload scratch \
         {} -> {} apart), GPU {:?} -> {:?}, fds {} -> {}",
        started.elapsed(),
        base.rust,
        now.rust,
        base.malloc,
        now.malloc,
        base.scratch,
        now.scratch,
        base.gpu,
        now.gpu,
        base.fds,
        now.fds
    );
    eprintln!(
        "read at rest; the GPU still had work in flight after the quiet time: {} at the \
         baseline, {} at the end",
        if busy_at_base { "yes" } else { "no" },
        if busy_at_end { "yes" } else { "no" }
    );
    if crate::trace::wanted() {
        // The tracer's own bookkeeping is counted too: no bound holds.
        eprintln!("traced: the bounds are not checked");
        return;
    }

    // Per cycle: the growth of each half. A leak grows both halves; the
    // registry's table doubling (by design, `REGISTRY_SLOT`), one only.
    let mid = mid.expect("a reading half way");
    let grew = |a: &Held, b: &Held| b.rust as i64 - a.rust as i64;
    let (first, second) = (grew(&base, &mid), grew(&mid, &now));
    let steady = (RUST_SLACK / 2 + KEPT_PER_CYCLE * half) as i64;
    eprintln!(
        "Rust per half: {first:+} then {second:+} bytes (each half within {steady}, but for one step)"
    );
    assert!(
        first.min(second) <= steady,
        "the bytes Rust holds grew in both halves of the cycles, by {first} then {second} (bound {steady} each): kept per cycle"
    );
    let rust_bound = RUST_SLACK + KEPT_PER_CYCLE * total + registry_step(total);
    assert!(
        now.rust <= base.rust + rust_bound,
        "the bytes Rust holds grew by {} over {total} cycles (bound {rust_bound}: one doubling of the \
         registry's table counted): {} -> {}",
        now.rust as i64 - base.rust as i64,
        base.rust,
        now.rust
    );
    let malloc_grew = |a: &Held, b: &Held| b.malloc as i64 - a.malloc as i64;
    let (first, second) = (malloc_grew(&base, &mid), malloc_grew(&mid, &now));
    eprintln!("malloc in use per half: {first:+} then {second:+} bytes");
    assert!(
        first.min(second) <= (MALLOC_BOUND / 2) as i64,
        "malloc's blocks in use grew in both halves of the cycles, by {first} then {second} \
         (bound {} each): kept per cycle",
        MALLOC_BOUND / 2
    );
    assert!(
        now.malloc <= base.malloc + MALLOC_BOUND + MALLOC_STEP,
        "malloc's blocks in use grew by {} over {total} cycles (bound {MALLOC_BOUND} and one step of \
         {MALLOC_STEP}): {} -> {}",
        now.malloc as i64 - base.malloc as i64,
        base.malloc,
        now.malloc
    );
    assert!(
        now.gpu.iter().zip(base.gpu).all(|(n, b)| *n <= b),
        "the renderer's GPU objects grew over {total} cycles: {:?} -> {:?}",
        base.gpu,
        now.gpu
    );
    assert_eq!(
        (now.clients, now.objects),
        (base.clients, base.objects),
        "clients and their objects"
    );
    assert_eq!(now.fds, base.fds, "descriptors");
    assert_eq!(now.outputs, base.outputs, "what the outputs left");
}
