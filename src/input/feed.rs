//! A pointer that moves at a mouse's report rate, for tests and
//! measurements (`test-feed-motion` on the debug socket, test hooks only).
//!
//! It stands where libinput's device fd stands in the DRM backend: a thread
//! of its own produces relative motions at the rate asked for, each made
//! known to the event loop the way a device's report is (the fd becomes
//! readable), and the loop takes everything queued since its last look in
//! one dispatch, one event after the other through [`Limen::inject`], then
//! runs `after_dispatch` once. A loop that keeps up gets one event per
//! dispatch (an 8000 Hz mouse: 8000 dispatches a second); one that falls
//! behind gets several, as libinput's `dispatch()` returns several. `batch`
//! makes the thread queue that many at once, for a loop that is slow on
//! purpose.
//!
//! The path is a circle of `radius` logical pixels, one turn a second,
//! starting where the pointer is: the motions are the differences between
//! consecutive points (accelerated and raw alike), and their sums are kept
//! so a test can compare what clients received with what was fed.

use std::time::{Duration, Instant};

use calloop::channel::{Channel, Event as ChannelEvent, Sender, channel};

use super::InputEvent;
use crate::Limen;

/// One relative motion of the feed.
#[derive(Debug, Clone, Copy)]
struct Motion {
    dx: f64,
    dy: f64,
}

/// What a feed did so far (`test-feed-motion status`).
#[derive(Debug, Default, Clone, Copy)]
pub struct FeedState {
    pub running: bool,
    /// Motions injected so far.
    pub fed: u64,
    /// Dispatches that brought motions.
    pub dispatches: u64,
    /// Their sum.
    pub sum: [f64; 2],
}

/// What a running feed needs: its stop flag.
#[derive(Debug, Default)]
pub struct Feed {
    pub state: FeedState,
    stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    source: Option<calloop::RegistrationToken>,
    /// Motions came in this dispatch.
    in_dispatch: bool,
}

impl Limen {
    /// Starts feeding `rate` motions a second for `seconds` along a circle
    /// of `radius`, `batch` queued at a time; a feed already running is
    /// stopped first.
    pub fn feed_motion(
        &mut self,
        rate: f64,
        seconds: f64,
        radius: f64,
        batch: u32,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(rate > 0.0 && rate <= 100_000.0, "the rate is out of range");
        anyhow::ensure!(
            seconds > 0.0 && seconds <= 600.0,
            "the duration is out of range"
        );
        self.feed_stop();
        if let Some(token) = self.input.feed.source.take() {
            self.loop_handle.remove(token);
        }
        let (sender, source): (Sender<Motion>, Channel<Motion>) = channel();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        // The counts go on from the feeds before (a reader compares two
        // readings).
        self.input.feed.state.running = true;
        self.input.feed.stop = Some(stop.clone());
        // Each message is one event; the channel's source takes all that
        // are queued in one dispatch, as libinput's does.
        let token = self
            .loop_handle
            .insert_source(source, |event, _, state| {
                crate::wakes::woke("test-feed");
                match event {
                    ChannelEvent::Msg(m) => {
                        if !state.input.feed.state.running {
                            return;
                        }
                        state.input.feed.state.fed += 1;
                        state.input.feed.in_dispatch = true;
                        state.input.feed.state.sum[0] += m.dx;
                        state.input.feed.state.sum[1] += m.dy;
                        state.inject(InputEvent::PointerRelative {
                            dx: m.dx,
                            dy: m.dy,
                            dx_unaccel: m.dx,
                            dy_unaccel: m.dy,
                        });
                    }
                    ChannelEvent::Closed => state.input.feed.state.running = false,
                }
            })
            .map_err(|e| anyhow::anyhow!("inserting the feed: {e}"))?;
        self.input.feed.source = Some(token);
        let batch = batch.max(1);
        std::thread::Builder::new()
            .name("limen-test-feed".into())
            .spawn(move || feed_thread(sender, stop, rate, seconds, radius, batch))?;
        Ok(())
    }

    /// Stops a running feed (what it queued is still taken).
    pub fn feed_stop(&mut self) {
        if let Some(stop) = self.input.feed.stop.take() {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Counts the dispatches that brought feed motions (after each).
    pub(crate) fn feed_after_dispatch(&mut self) {
        if std::mem::take(&mut self.input.feed.in_dispatch) {
            self.input.feed.state.dispatches += 1;
        }
    }
}

fn feed_thread(
    sender: Sender<Motion>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    rate: f64,
    seconds: f64,
    radius: f64,
    batch: u32,
) {
    let start = Instant::now();
    let total = (rate * seconds).round() as u64;
    let point = |i: u64| {
        let turn = std::f64::consts::TAU * i as f64 / rate;
        [radius * turn.cos(), radius * turn.sin()]
    };
    let mut last = point(0);
    let mut sent = 0u64;
    while sent < total && !stop.load(std::sync::atomic::Ordering::Relaxed) {
        let next = (sent + u64::from(batch)).min(total);
        let due = start + Duration::from_secs_f64(next as f64 / rate);
        let now = Instant::now();
        if due > now {
            std::thread::sleep(due - now);
        }
        // Everything due by now (a late wake-up queues the missed ones).
        let due_now = ((start.elapsed().as_secs_f64() * rate) as u64).clamp(next, total);
        while sent < due_now {
            sent += 1;
            let p = point(sent);
            let m = Motion {
                dx: p[0] - last[0],
                dy: p[1] - last[1],
            };
            last = p;
            if sender.send(m).is_err() {
                return;
            }
        }
    }
}
