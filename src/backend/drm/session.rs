//! When an output may draw and commit: the session (VT switches), the
//! connector, power (DPMS) and the page flip in flight.
//!
//! A pure state machine, so that the order of events that real hardware
//! produces (a flip event arriving after the session was paused, a hotplug
//! while switched away, ...) can be tested without hardware.
//!
//! - Session paused (VT switched away): limen is no longer DRM master. No
//!   commits; a flip in flight is forgotten (its event may still come and is
//!   ignored). Everything needs a modeset on resume, since another
//!   compositor may have changed any state.
//! - Session resumed: a full modeset with the next frame, which is asked for
//!   at once.
//! - Connector gone: no frames; back (or another one): modeset and a frame.
//! - Power off: one commit turns the CRTC off; power on is a modeset.
//! - Commit failures: the next frame retries with a modeset, after a wait
//!   (`pump::retry_delay`, the backend's retry timer calls
//!   [`OutputMachine::retry_due`]); for as long as commits fail. After
//!   [`MAX_FAILURES`] in a row the backend also turns the pipe off, so the
//!   screen does not keep a stale picture. Something that
//!   changes the situation (resume, hotplug, power) tries at once.

/// Consecutive failed commits after which the pipe is turned off while
/// the retries go on.
pub const MAX_FAILURES: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputMachine {
    pub session_active: bool,
    pub connected: bool,
    pub power_on: bool,
    /// The next commit must be a full modeset.
    pub needs_modeset: bool,
    pub flip_pending: bool,
    /// A frame has been asked for and not committed yet.
    pub frame_wanted: bool,
    /// A power-off commit is due.
    pub power_off_due: bool,
    pub failures: u32,
    /// A commit failed: the next waits for the retry timer.
    pub backoff: bool,
}

impl OutputMachine {
    pub fn new(session_active: bool, connected: bool) -> Self {
        Self {
            session_active,
            connected,
            power_on: true,
            needs_modeset: true,
            flip_pending: false,
            frame_wanted: true,
            power_off_due: false,
            failures: 0,
            backoff: false,
        }
    }

    /// Whether commits failed so often that the pipe should be off.
    pub fn failing(&self) -> bool {
        self.failures >= MAX_FAILURES
    }

    /// Whether a frame should be drawn and committed now.
    pub fn should_render(&self) -> bool {
        self.session_active
            && self.connected
            && self.power_on
            && !self.flip_pending
            && self.frame_wanted
            && !self.backoff
    }

    /// The wait after a failed commit is over: the next frame may try.
    pub fn retry_due(&mut self) {
        self.backoff = false;
    }

    /// Whether a power-off commit should be made now.
    pub fn should_power_off(&self) -> bool {
        self.session_active && self.power_off_due && !self.flip_pending
    }

    pub fn request_frame(&mut self) {
        self.frame_wanted = true;
    }

    /// A frame is being made: the request is taken. (Whatever asks for a
    /// frame while it is made asks for the next one.)
    pub fn begin_frame(&mut self) {
        self.frame_wanted = false;
    }

    /// A frame was committed (a flip, or a modeset with a flip event).
    pub fn committed(&mut self) {
        self.flip_pending = true;
        self.needs_modeset = false;
        self.failures = 0;
        self.backoff = false;
    }

    /// A commit (or the rebuild before it) failed: the frame is tried
    /// again, a modeset, once the retry timer says so.
    pub fn commit_failed(&mut self) {
        self.failures += 1;
        self.needs_modeset = true;
        self.frame_wanted = true;
        self.backoff = true;
        if self.failures == MAX_FAILURES {
            tracing::error!(
                "{} commits failed in a row; the pipe is turned off and commits are tried \
                 again, less and less often",
                self.failures
            );
        }
    }

    /// A page-flip event. Returns false if none was expected (ignored).
    pub fn flip_done(&mut self) -> bool {
        std::mem::replace(&mut self.flip_pending, false)
    }

    pub fn pause(&mut self) {
        self.session_active = false;
        self.flip_pending = false;
        self.needs_modeset = true;
    }

    /// The session is active again. An activation without a pause before
    /// it changes nothing: a flip in flight is still in flight.
    pub fn resume(&mut self) {
        if self.session_active {
            return;
        }
        self.session_active = true;
        self.needs_modeset = true;
        self.flip_pending = false;
        self.failures = 0;
        self.backoff = false;
        self.frame_wanted = true;
        // A power-off still applies; the modeset waits for power on.
    }

    pub fn set_connected(&mut self, connected: bool) {
        self.connected = connected;
        self.needs_modeset = true;
        self.failures = 0;
        self.backoff = false;
        if connected {
            self.frame_wanted = true;
        } else {
            // A flip on a vanished connector may never complete.
            self.flip_pending = false;
        }
    }

    /// The connector stays, its mode changes.
    pub fn remodeset(&mut self) {
        self.needs_modeset = true;
        self.frame_wanted = true;
        self.failures = 0;
        self.backoff = false;
    }

    pub fn set_power(&mut self, on: bool) {
        if on == self.power_on {
            return;
        }
        self.power_on = on;
        self.failures = 0;
        self.backoff = false;
        if on {
            self.power_off_due = false;
            self.needs_modeset = true;
            self.frame_wanted = true;
        } else {
            self.power_off_due = true;
        }
    }

    /// The power-off commit was made (or failed; it is not retried).
    pub fn powered_off(&mut self) {
        self.power_off_due = false;
        self.needs_modeset = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Draws and commits a frame, as the backend does.
    fn frame(m: &mut OutputMachine) {
        assert!(m.should_render());
        m.begin_frame();
        m.committed();
    }

    fn running() -> OutputMachine {
        let mut m = OutputMachine::new(true, true);
        assert!(m.needs_modeset);
        frame(&mut m);
        assert!(!m.needs_modeset);
        assert!(m.flip_done());
        m
    }

    #[test]
    fn frames_wait_for_the_flip() {
        let mut m = running();
        assert!(!m.should_render(), "nothing asked for");
        m.request_frame();
        frame(&mut m);
        m.request_frame();
        assert!(!m.should_render(), "a flip is pending");
        assert!(m.flip_done());
        assert!(m.should_render());
        // An unchanged frame: nothing committed, the request is taken.
        m.begin_frame();
        assert!(!m.should_render());
        // A request made while a frame is drawn stays for the next one.
        m.request_frame();
        m.begin_frame();
        m.request_frame();
        m.committed();
        m.flip_done();
        assert!(m.should_render());
    }

    #[test]
    fn vt_switch_away_and_back() {
        let mut m = running();
        m.request_frame();
        frame(&mut m);
        m.pause();
        m.request_frame();
        assert!(!m.should_render(), "not master while paused");
        // The flip of the last frame completes after the pause: ignored.
        assert!(!m.flip_done());
        m.resume();
        assert!(m.needs_modeset, "another compositor had the screen");
        frame(&mut m);
        assert!(!m.needs_modeset);
    }

    #[test]
    fn a_second_activation_keeps_the_flip_in_flight() {
        // libseat says "active" again without a pause in between.
        let mut m = running();
        m.request_frame();
        frame(&mut m);
        m.resume();
        assert!(m.flip_pending, "its event is still to come");
        assert!(!m.needs_modeset, "nobody else had the screen");
        m.request_frame();
        assert!(!m.should_render(), "no commit while that flip is in flight");
        assert!(m.flip_done());
        assert!(m.should_render());
    }

    #[test]
    fn repeated_vt_switches_with_a_flip_in_flight() {
        let mut m = running();
        for round in 0..5 {
            m.request_frame();
            frame(&mut m);
            m.pause();
            m.pause();
            m.request_frame();
            assert!(!m.should_render(), "round {round}: not master");
            // The flip of the frame before the pause: forgotten.
            assert!(!m.flip_done());
            m.resume();
            assert!(m.needs_modeset, "round {round}");
            frame(&mut m);
            assert!(!m.needs_modeset);
            assert!(m.flip_done());
        }
    }

    #[test]
    fn connectors_that_changed_while_switched_away() {
        // Unplugged while away; udev says so before the resume.
        let mut m = running();
        m.pause();
        m.set_connected(false);
        m.resume();
        m.request_frame();
        assert!(!m.should_render());
        // ...or after it: the resume's frame is drawn (a modeset that may
        // fail), then the connector goes.
        let mut m = running();
        m.pause();
        m.resume();
        assert!(m.should_render());
        m.begin_frame();
        m.commit_failed();
        m.set_connected(false);
        assert!(!m.should_render());
        assert_eq!(m.failures, 0, "a new connector starts afresh");
        // Back in: a modeset with the next frame.
        m.set_connected(true);
        assert!(m.should_render() && m.needs_modeset);
        // A different monitor on the same connector after the resume.
        let mut m = running();
        m.pause();
        m.resume();
        m.remodeset();
        assert!(m.should_render() && m.needs_modeset);
    }

    #[test]
    fn starts_paused_until_the_session_is_active() {
        let mut m = OutputMachine::new(false, true);
        assert!(!m.should_render());
        m.resume();
        assert!(m.should_render());
    }

    #[test]
    fn hotplug() {
        let mut m = running();
        m.request_frame();
        frame(&mut m);
        m.set_connected(false);
        assert!(!m.flip_pending, "its flip may never come");
        m.request_frame();
        assert!(!m.should_render());
        m.set_connected(true);
        assert!(m.should_render());
        assert!(m.needs_modeset);
        // Unplugged while switched away, plugged back after resume.
        let mut m = running();
        m.pause();
        m.set_connected(false);
        m.resume();
        assert!(!m.should_render());
        m.set_connected(true);
        assert!(m.should_render());
        // Same connector, other mode.
        let mut m = running();
        m.remodeset();
        assert!(m.should_render() && m.needs_modeset);
    }

    #[test]
    fn power_off_and_on() {
        let mut m = running();
        m.set_power(false);
        assert!(m.should_power_off());
        m.request_frame();
        assert!(!m.should_render());
        m.powered_off();
        assert!(!m.should_power_off());
        m.set_power(false);
        assert!(!m.should_power_off(), "already off");
        m.set_power(true);
        assert!(m.should_render() && m.needs_modeset);

        // Power off while a flip is pending: after the flip.
        let mut m = running();
        m.request_frame();
        frame(&mut m);
        m.set_power(false);
        assert!(!m.should_power_off());
        m.flip_done();
        assert!(m.should_power_off());
        // ...and not while paused.
        m.pause();
        assert!(!m.should_power_off());
        m.resume();
        assert!(m.should_power_off());
        assert!(!m.should_render());
    }

    #[test]
    fn failed_commits_wait_for_their_retry_and_never_give_up() {
        let mut m = running();
        m.request_frame();
        for n in 1..=MAX_FAILURES * 3 {
            assert!(m.should_render());
            m.commit_failed();
            assert!(m.needs_modeset);
            assert!(!m.should_render(), "the retry timer comes first");
            assert_eq!(m.failing(), n >= MAX_FAILURES);
            m.retry_due();
        }
        assert!(m.should_render(), "still trying");
        // A VT switch round trip tries at once.
        m.commit_failed();
        m.pause();
        m.resume();
        assert!(m.should_render());
        m.commit_failed();
        m.retry_due();
        frame(&mut m);
        assert_eq!(m.failures, 0);
        assert!(!m.failing());
    }
}
