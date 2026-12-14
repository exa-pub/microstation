//! The turn manager's view of the call and what the session does with its decisions.

use super::*;

impl<'b, S: Read + Write + RxOffload, R: Rng, P: PlayoutSink> CallSession<'b, S, R, P> {
    /// Reports the speaker path to the turn manager and acts on what it decides.
    pub(super) fn service_turn(&mut self) {
        let now = now_ms();
        // Audio that waits in the playout for more of its kind (it starts with a reserve in
        // hand) and gets none, although nothing says that the answer is over: play it. Queued
        // audio counts as activity for the turn manager, so without this the bot's turn —
        // and with it a half-duplex board's closed microphone — would last for ever.
        let mark = (self.sink.queued(), self.sink.played());
        if mark.0 == 0 || mark != self.held_mark {
            self.held_mark = mark;
            self.held_since = Instant::now();
        } else if self.held_since.elapsed() >= HELD_TIMEOUT {
            log::info!(
                "voice call: {} samples waited for more that did not come: played",
                mark.0
            );
            self.sink.end_of_stream();
            self.held_since = Instant::now();
        }
        self.turn.playback(
            now,
            self.sink.queued(),
            self.sink.is_idle(),
            self.sink.level(),
        );
        self.drain_turn(true);
    }

    /// Acts on the turn manager's decisions. `cancel`: an interruption found here is news to
    /// the server (a local decision), so the response must be cancelled.
    pub(super) fn drain_turn(&mut self, cancel: bool) {
        while let Some(event) = self.turn.poll() {
            match event {
                TurnEvent::State(state) => {
                    turnlog::note(What::State, state as u16, 0);
                    self.push_pend(Pend::Turn(state))
                }
                TurnEvent::Interrupt(reason) => self.interrupt_now(reason, cancel),
                TurnEvent::PlaybackDone => {
                    if core::mem::take(&mut self.playback_owed) && self.server_run {
                        self.push_ctl(Ctl::PlaybackCompleted);
                    }
                }
                // The server waits for the end of a turn that the caller has finished (see
                // `audiokit::turn`, "the end of the user's turn").
                TurnEvent::EndAssist(on) => {
                    if on {
                        log::info!("voice call: the caller is quiet and the server still hears speech: sending silence");
                        turnlog::note(What::AssistOn, self.caller_loudest, 0);
                    } else {
                        turnlog::note(What::AssistOff, 0, 0);
                    }
                }
                TurnEvent::EndTurn => {
                    log::warn!("voice call: the server did not end the caller's turn: ending it here");
                    turnlog::note(What::EndTurn, 0, 0);
                    self.push_ctl(Ctl::Commit);
                    self.push_ctl(Ctl::Respond);
                }
                TurnEvent::NoReply => {
                    log::warn!("voice call: no reply to the caller's turn: listening again");
                    turnlog::note(What::NoReply, 0, 0);
                }
                TurnEvent::Unconfirmed => {
                    log::info!("voice call: the server never heard the speech the station cut the bot for: listening again");
                    turnlog::note(What::Unconfirmed, 0, 0);
                }
            }
        }
    }

    pub(super) fn samples_ms(&self, samples: u64) -> u32 {
        (samples * 1000 / u64::from(self.speaker_rate.max(1))).min(u64::from(u32::MAX)) as u32
    }

    /// The caller's audio sent so far, ms (the input's own time).
    pub(super) fn input_ms(&self) -> u32 {
        (self.input_samples * 1000 / u64::from(self.wire_mic_rate.max(1))) as u32
    }
}
