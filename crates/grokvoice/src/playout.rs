//! Where a session's received audio goes: [`PlayoutSink`] and its implementations over
//! `audiokit`'s playout buffer (directly, shared on one executor, shared between cores).

/// Where bot audio goes: the playout (jitter) buffer in front of the speaker.
///
/// `audiokit::playout::Playout` implements it. A firmware whose speaker runs on the other core
/// implements it over a channel plus a few atomics.
pub trait PlayoutSink {
    /// How many samples can be queued right now.
    fn free(&self) -> usize;
    /// Queues samples at the session's speaker rate. Never called with more than `free()`.
    fn push(&mut self, samples: &[i16]);
    /// The bot's answer is complete: play out what is queued without waiting for more.
    fn end_of_stream(&mut self);
    /// Drops everything queued, now (the user interrupted).
    fn flush(&mut self);
    /// Samples queued and not yet played.
    fn queued(&self) -> usize;
    /// Samples actually played so far (monotonic).
    fn played(&self) -> u64;
    /// Nothing queued and nothing audible any more.
    fn is_idle(&self) -> bool;
    /// Level of what the speaker emits right now (RMS, 0..=32767); 0 if unknown. Only the
    /// full-duplex-without-AEC mode needs it (expected echo).
    fn level(&self) -> u16 {
        0
    }
    /// Plays softer (`true`) until told otherwise: the caller may be talking over the bot
    /// (full duplex). Optional.
    fn duck(&mut self, _on: bool) {}
}

impl<S: audiokit::playout::Samples> PlayoutSink for audiokit::playout::Playout<S> {
    fn free(&self) -> usize {
        audiokit::playout::Playout::free(self)
    }

    fn push(&mut self, samples: &[i16]) {
        let taken = audiokit::playout::Playout::push(self, samples);
        debug_assert_eq!(taken, samples.len());
    }

    fn end_of_stream(&mut self) {
        audiokit::playout::Playout::end_of_stream(self)
    }

    fn flush(&mut self) {
        audiokit::playout::Playout::flush(self)
    }

    fn queued(&self) -> usize {
        self.len()
    }

    fn played(&self) -> u64 {
        audiokit::playout::Playout::played(self)
    }

    fn is_idle(&self) -> bool {
        audiokit::playout::Playout::is_idle(self)
    }

    fn level(&self) -> u16 {
        audiokit::playout::Playout::level(self)
    }

    fn duck(&mut self, on: bool) {
        audiokit::playout::Playout::duck(self, on)
    }
}

/// A playout buffer shared between the session and the speaker path of the same executor:
/// the session queues through this handle, the speaker task pops with
/// `cell.borrow_mut().pop(..)`. (Neither side holds the borrow across an `await`.)
pub struct SharedPlayout<'a, S: audiokit::playout::Samples>(
    pub &'a core::cell::RefCell<audiokit::playout::Playout<S>>,
);

impl<S: audiokit::playout::Samples> PlayoutSink for SharedPlayout<'_, S> {
    fn free(&self) -> usize {
        self.0.borrow().free()
    }

    fn push(&mut self, samples: &[i16]) {
        self.0.borrow_mut().push(samples);
    }

    fn end_of_stream(&mut self) {
        self.0.borrow_mut().end_of_stream()
    }

    fn flush(&mut self) {
        self.0.borrow_mut().flush()
    }

    fn queued(&self) -> usize {
        self.0.borrow().len()
    }

    fn played(&self) -> u64 {
        self.0.borrow().played()
    }

    fn is_idle(&self) -> bool {
        self.0.borrow().is_idle()
    }

    fn level(&self) -> u16 {
        self.0.borrow().level()
    }

    fn duck(&mut self, on: bool) {
        self.0.borrow_mut().duck(on)
    }
}

/// A playout buffer shared between cores: the session (and its speaker pump) on one, the
/// call's receive side on the other ([`CallSession::offload_rx`]). Every access takes the
/// critical section, briefly (a push or pop of one block).
pub struct CsPlayout<'a, S: audiokit::playout::Samples>(
    pub &'a critical_section::Mutex<core::cell::RefCell<audiokit::playout::Playout<S>>>,
);

impl<S: audiokit::playout::Samples> Clone for CsPlayout<'_, S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S: audiokit::playout::Samples> Copy for CsPlayout<'_, S> {}

impl<S: audiokit::playout::Samples> CsPlayout<'_, S> {
    /// Runs `f` on the playout, in the critical section.
    pub fn with<R>(&self, f: impl FnOnce(&mut audiokit::playout::Playout<S>) -> R) -> R {
        critical_section::with(|cs| f(&mut self.0.borrow_ref_mut(cs)))
    }
}

impl<S: audiokit::playout::Samples> PlayoutSink for CsPlayout<'_, S> {
    fn free(&self) -> usize {
        self.with(|p| p.free())
    }

    fn push(&mut self, samples: &[i16]) {
        self.with(|p| p.push(samples));
    }

    fn end_of_stream(&mut self) {
        self.with(|p| p.end_of_stream())
    }

    fn flush(&mut self) {
        self.with(|p| p.flush())
    }

    fn queued(&self) -> usize {
        self.with(|p| p.len())
    }

    fn played(&self) -> u64 {
        self.with(|p| p.played())
    }

    fn is_idle(&self) -> bool {
        self.with(|p| p.is_idle())
    }

    fn level(&self) -> u16 {
        self.with(|p| p.level())
    }

    fn duck(&mut self, on: bool) {
        self.with(|p| p.duck(on))
    }
}
