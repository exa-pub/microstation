//! Cutting the bot off (a tap, a barge-in): the playout, the truncation of what was heard, the
//! rest of the answer that still comes.

use super::*;

impl<'b, S: Read + Write + RxOffload, R: Rng, P: PlayoutSink> CallSession<'b, S, R, P> {
    /// Notes a completed audio delta of `samples` at the sink's count `start`.
    /// Queues a `conversation.item.truncate`.
    pub(super) fn push_truncate(&mut self, item: FixedStr<48>, content: u8, ms: u32) {
        let at = self.items.next_cut;
        self.items.cuts[at] = (item, content, ms);
        self.items.next_cut = (at + 1) % SPANS;
        self.push_ctl(Ctl::Truncate(at as u8));
    }

    pub(super) fn add_span(&mut self, item: FixedStr<48>, content: u8, start: u64, samples: u64) {
        let end = start + samples;
        if let Some(s) = self.items.spans.iter_mut().rev().flatten().next() {
            if s.item == item && s.content == content && start <= s.end {
                s.end = s.end.max(end);
                return;
            }
        }
        // (oldest first, without the spans played out; the oldest goes if all are queued)
        let played = self.sink.played();
        let mut kept = 0;
        for k in 0..SPANS {
            if let Some(s) = self.items.spans[k].take().filter(|s| s.end > played) {
                self.items.spans[kept] = Some(s);
                kept += 1;
            }
        }
        if kept == SPANS {
            self.items.spans.rotate_left(1);
            kept -= 1;
        }
        self.items.spans[kept] = Some(Span {
            item,
            content,
            start,
            end,
        });
    }

    /// The truncations for a cut at the sink's count `heard`: the span being played (or the
    /// latest) is cut where it was heard, spans queued behind it (not heard at all) at 0. What `played()`
    /// counts has left the playout; on a board whose driver queues more (the Waveshare's
    /// speaker queue and DMA, about 200 ms) that tail still sounds after the cut and counts
    /// as heard. (What the station's own speaker channel held is dropped by the cut: up to
    /// 43 ms counted as heard that were not.) Audio whose delta was still arriving has no
    /// item yet: see `owed_truncate`. Returns the items truncated.
    fn truncate_spans(&mut self, heard: u64) -> u16 {
        let (mut n, mut first) = (0, 0);
        let spans = core::mem::take(&mut self.items.spans);
        let last = spans.iter().flatten().count();
        for (k, s) in spans.into_iter().flatten().enumerate() {
            // (an item heard to its end is left alone, unless it is the latest: more of it
            // may still have been coming)
            if s.end <= heard && k + 1 < last {
                continue;
            }
            let ms = self.samples_ms(heard.saturating_sub(s.start));
            if n == 0 {
                first = ms;
            }
            self.push_truncate(s.item, s.content, ms);
            n += 1;
        }
        if n > 0 {
            turnlog::note(What::Truncate, first.min(u32::from(u16::MAX)) as u16, n);
        }
        n
    }

    /// Cuts the bot off: flush playback, tell the server how much was heard, discard the
    /// rest of the response. `cancel`: the server does not know yet (local decision: a tap,
    /// or the station's own detector).
    pub(super) fn interrupt_now(&mut self, reason: InterruptReason, cancel: bool) {
        if !self.response_active && self.sink.is_idle() && self.sink.queued() == 0 {
            // Nothing is playing or coming.
            return;
        }
        let who = match (reason, cancel) {
            (InterruptReason::Tap, _) => 0,
            (_, false) => 1,
            (_, true) => 2,
        };
        turnlog::note(What::Interrupted, who, 0);
        // (snapshot before the flush: what has left the playout was heard)
        let heard = self.sink.played();
        let arriving = self.sink.played() + self.sink.queued() as u64;
        let arriving = arriving.saturating_sub(self.cur_samples as u64);
        self.cut_and_flush();
        self.sink.duck(false);
        if let Some(b) = self.barge.as_mut() {
            b.clear();
        }
        if self.response_active {
            self.drop_audio = true;
            self.cut = Some((Instant::now(), 0));
            if cancel {
                self.push_ctl(Ctl::Cancel);
            }
        }
        let n = self.truncate_spans(heard);
        self.owed_truncate =
            (n == 0 && self.cur_samples > 0 && heard >= arriving).then(|| heard - arriving);
        self.playback_owed = false;
        self.push_pend(Pend::Interrupted(reason));
    }

    /// The rest of an answer that was cut off is still coming in and being thrown away.
    ///
    /// The service makes an answer as a whole and sends it as fast as the connection takes
    /// it; what has not been played when the user interrupts still has to be read, and
    /// whatever the service says next — that it hears the caller, its next answer — waits
    /// behind it in the stream. (The rest is read as fast as the link and the reader go: on a
    /// Core2 near its access point about 1 MB/s, some sixteen times the 64 kB/s of the
    /// answer's base64 audio; much slower on a weak
    /// link.) Until this is over the call is not really listening, although the caller's
    /// audio is sent and will be answered.
    pub fn catching_up(&self) -> bool {
        self.drop_audio
    }

    /// The rest of a cut-off answer has been read: says how much it was and how long it took
    /// (the time in which the call heard nothing new).
    pub(super) fn caught_up(&mut self) {
        if let Some((since, bytes)) = self.cut.take() {
            self.report_reading();
            let ms = since.elapsed().as_millis().max(1);
            log::info!(
                "voice call: the rest of the answer that was cut off: {} kB read in {ms} ms ({} kB/s)",
                bytes / 1000,
                bytes as u64 / ms
            );
        }
    }

    /// One line for the second that has passed of reading the rest of a cut-off answer:
    /// what was read, and where the session's time went, in milliseconds: in the stream's
    /// `read` (waiting for bytes, and TLS), in frames and events, in the microphone's path
    /// (`push_mic`, and how many blocks), in the stream's `write` (how many; part of the
    /// microphone's time, and control messages), and outside the session ("caller").
    pub(super) fn report_reading(&mut self) {
        let r = core::mem::take(&mut self.reading);
        let Some(since) = r.since else {
            return;
        };
        let us = since.elapsed().as_micros().max(1) as u32;
        let ms = |us: u32| us / 1000;
        // (a short line: on a device the log is a serial line, and a second of it is 11 kB)
        log::info!(
            "voice call: the rest: {} kB in {} ms; of them in the stream's read {}, events {}, microphone {} ({} blocks), write {} ({}), caller {}",
            r.bytes / 1000,
            ms(us),
            ms(r.read_us),
            ms(r.step_us),
            ms(r.mic_us),
            r.mic_blocks,
            ms(r.send_us),
            r.sends,
            ms(us.saturating_sub(r.read_us + r.step_us + r.mic_us)),
        );
    }

    /// "Tap to interrupt": stops the bot now. Playback is flushed, the response cancelled and
    /// the server told how much of it was heard. An [`CallEvent::Interrupted`] follows.
    pub async fn interrupt(&mut self) -> Result<(), CallError> {
        self.interrupt_local()?;
        self.service_ctl().await
    }

    /// [`Self::interrupt`] without waiting for the network: the answer is cut and the playout
    /// flushed at once, [`CallEvent::Interrupted`] is the next event, and the cancel and the
    /// truncation are staged if the send buffer has room — else they go out with the next
    /// [`Self::next_event`] or before the next microphone audio. A tap must not wait behind
    /// a write that the network holds up (audit S6).
    pub fn interrupt_local(&mut self) -> Result<(), CallError> {
        if self.ended.is_some() {
            return Err(CallError::Ended);
        }
        let was = self
            .pend
            .iter()
            .flatten()
            .filter(|p| matches!(p, Pend::Interrupted(_)))
            .count();
        self.turn.tap(now_ms());
        self.service_turn();
        let now = self
            .pend
            .iter()
            .flatten()
            .filter(|p| matches!(p, Pend::Interrupted(_)))
            .count();
        if now == was && (self.response_active || !self.sink.is_idle()) {
            // The turn manager had nothing to interrupt (the bot was still thinking, or its
            // audio had not started): cancel all the same.
            self.interrupt_now(InterruptReason::Tap, true);
        }
        self.stage_ctl();
        Ok(())
    }

    /// Drops what the playout holds, and the rest of the current response's audio: the cut
    /// and the flush in one critical section, so that the receive side (perhaps on another
    /// core) either queued its audio before, and it is flushed with the rest, or sees the cut
    /// and queues no more of this response.
    pub(super) fn cut_and_flush(&mut self) {
        let (q, sink) = (&self.q, &mut self.sink);
        let seq = if self.response_active {
            self.resp_seq
        } else {
            0
        };
        critical_section::with(|_| {
            if seq != 0 {
                q.cut.store(seq, core::sync::atomic::Ordering::Release);
            }
            sink.flush();
        });
    }
}
