//! Scan-out buffers of one output: which one is free, which one is being
//! drawn, which one waits for its page flip and which one is on screen.
//!
//! A buffer's *age* is how many frames ago its contents were drawn (1: the
//! previous frame, 0: unknown contents). With all-or-nothing damage it is
//! not used yet; partial repaint will use it to know what to redraw.

/// Where a buffer is in its round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    /// Free to draw into.
    Free,
    /// Handed out for the frame being drawn.
    Drawing,
    /// Committed; its page flip has not completed.
    Queued,
    /// Scanned out now.
    OnScreen,
    /// Was on the screen, or queued for it, when what the screen shows
    /// became unknown (a pause; a flip the watchdog stopped waiting for):
    /// not drawn into until a later flip shows another buffer.
    Held,
}

#[derive(Debug)]
struct Slot<T> {
    buffer: T,
    state: SlotState,
    /// The frame number its contents were drawn for; 0 = never or unknown.
    drawn_frame: u64,
}

/// A ring of buffers.
#[derive(Debug)]
pub struct Swapchain<T> {
    slots: Vec<Slot<T>>,
    /// Number of the last frame drawn (handed out by `acquire`).
    frame: u64,
}

impl<T> Swapchain<T> {
    pub fn new(buffers: Vec<T>) -> Self {
        Self {
            slots: buffers
                .into_iter()
                .map(|buffer| Slot {
                    buffer,
                    state: SlotState::Free,
                    drawn_frame: 0,
                })
                .collect(),
            frame: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn buffer(&self, slot: usize) -> &T {
        &self.slots[slot].buffer
    }

    pub fn buffers(&self) -> impl Iterator<Item = &T> {
        self.slots.iter().map(|s| &s.buffer)
    }

    pub fn into_buffers(self) -> Vec<T> {
        self.slots.into_iter().map(|s| s.buffer).collect()
    }

    pub fn state(&self, slot: usize) -> SlotState {
        self.slots[slot].state
    }

    /// The slot in `state`, if any (at most one is drawing, queued or on
    /// screen at a time).
    pub fn find(&self, state: SlotState) -> Option<usize> {
        self.slots.iter().position(|s| s.state == state)
    }

    /// Hands out a free buffer to draw the next frame into: the one drawn
    /// longest ago, so that ages stay small and predictable. `None` if none
    /// is free (every buffer is queued, on screen or drawing).
    pub fn acquire(&mut self) -> Option<usize> {
        if self.find(SlotState::Drawing).is_some() {
            return None;
        }
        let slot = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.state == SlotState::Free)
            .min_by_key(|(_, s)| s.drawn_frame)
            .map(|(i, _)| i)?;
        self.slots[slot].state = SlotState::Drawing;
        Some(slot)
    }

    /// The age of a buffer for the frame about to be drawn into it: 1 if it
    /// holds the previous frame, 2 the one before, ...; 0 if its contents
    /// are unknown.
    pub fn age(&self, slot: usize) -> u64 {
        match self.slots[slot].drawn_frame {
            0 => 0,
            drawn => self.frame + 1 - drawn,
        }
    }

    /// The frame was not drawn after all (nothing changed): the buffer goes
    /// back unchanged.
    pub fn release(&mut self, slot: usize) {
        if self.slots[slot].state == SlotState::Drawing {
            self.slots[slot].state = SlotState::Free;
        }
    }

    /// The buffer was drawn and committed: it waits for its flip.
    pub fn queue(&mut self, slot: usize) {
        debug_assert_eq!(self.slots[slot].state, SlotState::Drawing);
        self.frame += 1;
        self.slots[slot].drawn_frame = self.frame;
        self.slots[slot].state = SlotState::Queued;
    }

    /// The commit of the drawing buffer failed: it is free again, and its
    /// contents count as drawn (the GPU did draw them).
    pub fn commit_failed(&mut self, slot: usize) {
        if self.slots[slot].state == SlotState::Drawing {
            self.frame += 1;
            self.slots[slot].drawn_frame = self.frame;
            self.slots[slot].state = SlotState::Free;
        }
    }

    /// The queued buffer's flip completed: it is on screen, the one that
    /// was on screen (and any held one) is free. Returns false if no
    /// buffer was queued.
    pub fn flipped(&mut self) -> bool {
        let Some(queued) = self.find(SlotState::Queued) else {
            return false;
        };
        for slot in &mut self.slots {
            if matches!(slot.state, SlotState::OnScreen | SlotState::Held) {
                slot.state = SlotState::Free;
            }
        }
        self.slots[queued].state = SlotState::OnScreen;
        true
    }

    /// The flip watchdog stopped waiting for the queued buffer's flip: it
    /// counts as on screen, but the one that was on screen may still be
    /// scanned out, so it is held, not freed.
    pub fn flip_timed_out(&mut self) {
        let Some(queued) = self.find(SlotState::Queued) else {
            return;
        };
        for slot in &mut self.slots {
            if slot.state == SlotState::OnScreen {
                slot.state = SlotState::Held;
            }
        }
        self.slots[queued].state = SlotState::OnScreen;
    }

    /// A flip event that belongs to a commit before the queued one (it
    /// happened before that was made): what it showed is on screen, so the
    /// held buffers are free; the queued one still waits.
    pub fn earlier_flip(&mut self) {
        for slot in &mut self.slots {
            if slot.state == SlotState::Held {
                slot.state = SlotState::Free;
            }
        }
    }

    /// Another master takes the screen (a pause): what was on it or queued
    /// for it may still be scanned out after the resume until limen's
    /// first flip, so it is held; the rest is free.
    pub fn hold_shown(&mut self) {
        for slot in &mut self.slots {
            slot.state = match slot.state {
                SlotState::OnScreen | SlotState::Queued | SlotState::Held => SlotState::Held,
                SlotState::Free | SlotState::Drawing => SlotState::Free,
            };
        }
    }

    /// Forget what is on screen and what was queued (the CRTC was turned
    /// off, or another compositor had the screen): every buffer is free,
    /// contents are kept.
    pub fn reset_states(&mut self) {
        for slot in &mut self.slots {
            slot.state = SlotState::Free;
        }
    }

    /// Forget the contents too: every age becomes 0.
    pub fn reset_ages(&mut self) {
        for slot in &mut self.slots {
            slot.drawn_frame = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_through_three_buffers() {
        let mut chain = Swapchain::new(vec!['a', 'b', 'c']);
        let a = chain.acquire().unwrap();
        assert_eq!(chain.age(a), 0);
        // Only one buffer is drawn at a time.
        assert_eq!(chain.acquire(), None);
        chain.queue(a);
        chain.flipped();
        assert_eq!(chain.state(a), SlotState::OnScreen);

        let b = chain.acquire().unwrap();
        assert_ne!(a, b);
        assert_eq!(chain.age(b), 0);
        chain.queue(b);
        // a stays on screen until b's flip.
        assert_eq!(chain.state(a), SlotState::OnScreen);
        let c = chain.acquire().unwrap();
        assert_ne!(c, a);
        assert_ne!(c, b);
        chain.release(c);
        chain.flipped();
        assert_eq!(chain.state(a), SlotState::Free);
        assert_eq!(chain.state(b), SlotState::OnScreen);

        // c was never drawn, so it comes before a (drawn longest ago).
        let next = chain.acquire().unwrap();
        assert_eq!(next, c);
        chain.queue(next);
        chain.flipped();
        // Now a is the oldest: age 3 (drawn three frames before the next).
        let next = chain.acquire().unwrap();
        assert_eq!(next, a);
        assert_eq!(chain.age(a), 3);
        assert_eq!(*chain.buffer(a), 'a');
    }

    #[test]
    fn ages_with_two_buffers() {
        let mut chain = Swapchain::new(vec![0, 1]);
        for _ in 0..2 {
            let s = chain.acquire().unwrap();
            chain.queue(s);
            chain.flipped();
        }
        let s = chain.acquire().unwrap();
        // Double buffering: the free buffer holds the frame before last.
        assert_eq!(chain.age(s), 2);
    }

    #[test]
    fn nothing_free_while_all_are_busy() {
        let mut chain = Swapchain::new(vec![(), ()]);
        let a = chain.acquire().unwrap();
        chain.queue(a);
        chain.flipped();
        let b = chain.acquire().unwrap();
        chain.queue(b);
        // a on screen, b queued: nothing to draw into.
        assert_eq!(chain.acquire(), None);
        assert!(chain.flipped());
        assert!(chain.acquire().is_some());
    }

    #[test]
    fn a_flip_without_a_queued_buffer_is_ignored() {
        let mut chain = Swapchain::new(vec![(), ()]);
        assert!(!chain.flipped());
        let a = chain.acquire().unwrap();
        assert!(!chain.flipped());
        assert_eq!(chain.state(a), SlotState::Drawing);
    }

    #[test]
    fn what_may_still_be_on_screen_is_never_drawn_into() {
        let mut chain = Swapchain::new(vec![0, 1, 2]);
        let a = chain.acquire().unwrap();
        chain.queue(a);
        chain.flipped();
        let b = chain.acquire().unwrap();
        chain.queue(b);
        // A pause with b's flip in flight: a and b may be scanned out
        // when the session comes back.
        chain.hold_shown();
        assert_eq!(chain.state(a), SlotState::Held);
        assert_eq!(chain.state(b), SlotState::Held);
        let c = chain.acquire().unwrap();
        assert!(c != a && c != b);
        assert_eq!(chain.acquire(), None, "c is drawing, a and b held");
        chain.queue(c);
        assert_eq!(chain.acquire(), None);
        chain.flipped();
        assert_eq!(chain.state(c), SlotState::OnScreen);
        assert_eq!(chain.state(a), SlotState::Free);
        assert_eq!(chain.state(b), SlotState::Free);

        // The watchdog gives up on d's flip: c stays held, d counts as on
        // screen; the late event of d (before e was committed) frees c.
        let d = chain.acquire().unwrap();
        chain.queue(d);
        chain.flip_timed_out();
        assert_eq!(chain.state(c), SlotState::Held);
        assert_eq!(chain.state(d), SlotState::OnScreen);
        let e = chain.acquire().unwrap();
        assert!(e != c && e != d);
        chain.queue(e);
        chain.earlier_flip();
        assert_eq!(chain.state(c), SlotState::Free);
        assert_eq!(chain.state(e), SlotState::Queued, "still waits");
        chain.flipped();
        assert_eq!(chain.state(e), SlotState::OnScreen);
        assert_eq!(chain.state(d), SlotState::Free);
    }

    #[test]
    fn failed_commits_and_resets() {
        let mut chain = Swapchain::new(vec![(), (), ()]);
        let a = chain.acquire().unwrap();
        chain.commit_failed(a);
        assert_eq!(chain.state(a), SlotState::Free);
        let b = chain.acquire().unwrap();
        assert_ne!(a, b, "the drawn-but-failed buffer is now the newest");
        chain.queue(b);
        chain.reset_states();
        assert!((0..3).all(|i| chain.state(i) == SlotState::Free));
        let c = chain.acquire().unwrap();
        chain.release(c);
        chain.reset_ages();
        assert!((0..3).all(|i| chain.age(i) == 0));
    }
}
