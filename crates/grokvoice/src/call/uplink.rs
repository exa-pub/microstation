//! The caller's audio: what the station hears goes into the turn manager and the barge-in
//! detector, and out as `input_audio_buffer.append` frames built in the transmit buffer.

use super::*;

/// The microphone's way to the wire as far as it needs no session: resampling to the wire
/// rate and base64. For an embedder that prepares the caller's audio away from the session
/// (on another core) and hands it over with [`CallSession::push_mic_wire`]; the result is
/// what [`CallSession::push_mic`] makes of the same samples.
pub struct MicEncoder {
    rs: Option<Resampler>,
    /// Up to two samples at the wire rate that did not make a whole base64 group (three
    /// samples) with their block; they go first with the next block.
    carry: [i16; 2],
    carried: usize,
}

impl MicEncoder {
    /// `None` if `mic_rate` cannot be converted to the wire rate ([`uplink_rate`]).
    pub fn new(mic_rate: u32) -> Option<Self> {
        Self::with_wire_rate(mic_rate, uplink_rate(mic_rate))
    }

    /// The same for an explicit wire rate (the session's [`CallConfig::wire_mic_rate`]).
    pub fn with_wire_rate(mic_rate: u32, wire_rate: u32) -> Option<Self> {
        resampler(mic_rate, wire_rate).ok().map(|rs| Self {
            rs,
            carry: [0; 2],
            carried: 0,
        })
    }

    /// Characters a block of `samples` at the microphone's rate needs in `out`.
    pub fn chars(&self, samples: usize) -> usize {
        let wire = match &self.rs {
            None => samples,
            Some(rs) => rs.max_output(samples),
        };
        b64::encoded_len(wire * 2)
    }

    /// Encodes one block (30 ms at most). Returns (characters written, samples at the wire
    /// rate they stand for). The session puts the blocks one behind the other, so each makes a
    /// whole number of base64 groups (three samples): up to two samples are kept back for the
    /// next block (a 20 ms block at 16 kHz is 320 samples). `None` for an `out` that is too
    /// small (the block is lost).
    pub fn encode(&mut self, pcm: &[i16], out: &mut [u8]) -> Option<(usize, usize)> {
        let mut wire = [0i16; 722];
        wire[..self.carried].copy_from_slice(&self.carry[..self.carried]);
        let at = self.carried;
        let made = match &mut self.rs {
            None => {
                let n = pcm.len().min(wire.len() - at);
                wire[at..at + n].copy_from_slice(&pcm[..n]);
                n
            }
            Some(rs) => rs.process(pcm, &mut wire[at..]).1,
        };
        let all = at + made;
        let samples = all / 3 * 3;
        if out.len() < b64::encoded_len(samples * 2) {
            return None;
        }
        self.carried = all - samples;
        self.carry[..self.carried].copy_from_slice(&wire[samples..all]);
        let mut enc = b64::Encoder::new();
        let mut bytes = [0u8; 96];
        let mut at = 0;
        for block in wire[..samples].chunks(48) {
            let n = samples_to_le(block, &mut bytes);
            at += enc.encode(&bytes[..n], &mut out[at..]).1;
        }
        Some((at, samples))
    }
}

impl<'b, S: Read + Write + RxOffload, R: Rng, P: PlayoutSink> CallSession<'b, S, R, P> {
    /// Closes the audio frame under construction, if any, and stages it.
    pub(super) fn close_mic_frame(&mut self) {
        if self.mic_len == 0 {
            return;
        }
        let mut len = self.mic_len;
        let spare = self.tx.spare();
        len += self.b64enc.finish(&mut spare[MAX_HEADER + len..]);
        spare[MAX_HEADER + len..MAX_HEADER + len + APPEND_SUFFIX.len()]
            .copy_from_slice(APPEND_SUFFIX);
        len += APPEND_SUFFIX.len();
        self.mic_len = 0;
        self.mic_samples = 0;
        self.tx.set_pinned(false);
        self.commit_frame(OP_TEXT, len);
    }

    /// Room an audio frame needs in the transmit buffer.
    fn mic_frame_room(&self) -> usize {
        MAX_HEADER
            + APPEND_PREFIX.len()
            + b64::encoded_len(self.chunk_samples * 2)
            + APPEND_SUFFIX.len()
            + 4
    }

    /// Appends samples at the wire rate to the audio frame under construction. The caller made sure
    /// there is room for a whole frame.
    fn mic_append(&mut self, samples: &[i16]) {
        let mut bytes = [0u8; 96];
        for block in samples.chunks(48) {
            if self.mic_len == 0 {
                self.tx.set_pinned(true);
                let spare = self.tx.spare();
                spare[MAX_HEADER..MAX_HEADER + APPEND_PREFIX.len()].copy_from_slice(APPEND_PREFIX);
                self.mic_len = APPEND_PREFIX.len();
            }
            let n = samples_to_le(block, &mut bytes);
            let at = MAX_HEADER + self.mic_len;
            let (_, written) = self.b64enc.encode(&bytes[..n], &mut self.tx.spare()[at..]);
            self.mic_len += written;
            self.mic_samples += block.len();
            self.input_samples += block.len() as u64;
            if self.mic_samples >= self.chunk_samples {
                self.close_mic_frame();
            }
        }
    }

    /// What the call's own voice detector makes of the microphone frame about to be pushed:
    /// `speech` its smoothed decision, `active` its decision for this frame alone (a
    /// detector that follows the room's noise floor: `VadConfig::barge_in()`), `level` the
    /// frame's RMS. Call it for every frame before `push_mic` / `push_mic_wire`, also while
    /// muted (with `false`). It lets the turn manager end a turn the server's voice detection
    /// does not end (`audiokit::turn`, "the end of the user's turn"), and goes into the turn
    /// record ([`turnlog`]).
    pub fn caller_heard(&mut self, speech: bool, active: bool, level: u16) {
        if self.ended.is_some() {
            return;
        }
        if speech != self.caller_on {
            let what = if speech { What::CallerOn } else { What::CallerOff };
            turnlog::note(what, level, self.caller_loudest);
            self.caller_on = speech;
            self.caller_loudest = 0;
        }
        // (the room: frames the detector does not take for the caller, also not the first
        // frames of a word before its smoothed decision follows)
        if speech || !active {
            self.caller_loudest = self.caller_loudest.max(level);
        }
        if self.ready {
            self.turn.caller(now_ms(), speech || active);
            self.drain_turn(true);
        }
    }

    /// Feeds microphone audio (mono, at `mic_rate`). Frames of 10–40 ms are ideal; any length
    /// works. The turn manager decides what is sent: nothing while a half-duplex bot speaks,
    /// silence while a full-duplex-without-AEC bot speaks (unless the user barges in).
    pub async fn push_mic(&mut self, pcm: &[i16]) -> Result<(), CallError> {
        if self.ended.is_some() {
            return Err(CallError::Ended);
        }
        let began = Instant::now();
        let done = self.push_mic_blocks(pcm).await;
        self.reading.mic_blocks += 1;
        self.reading.mic_us = self
            .reading
            .mic_us
            .saturating_add(began.elapsed().as_micros() as u32);
        done
    }

    async fn push_mic_blocks(&mut self, pcm: &[i16]) -> Result<(), CallError> {
        // (what a tap queued goes out before the audio that follows it)
        if self.ctl[0].is_some() {
            self.service_ctl().await?;
        }
        let block_len = (self.mic_rate / 100).clamp(80, 240) as usize;
        let mut block = [0i16; 240];
        let mut wire = [0i16; 384];
        for piece in pcm.chunks(block_len) {
            if self.muted {
                // A muted microphone is no microphone: nothing is sent and nothing it picks
                // up counts as the user talking over the bot.
                break;
            }
            let block = &mut block[..piece.len()];
            block.copy_from_slice(piece);
            // The user may talk over the bot: a suspicion ducks it, a confirmation cuts it (the
            // turn manager makes it a barge-in), else it plays on at full volume.
            let armed = self.turn.state() == TurnState::BotSpeaking;
            match self.barge.as_mut().and_then(|b| b.process(block, armed)) {
                Some(BargeEvent::Suspect) => {
                    self.sink.duck(true);
                    turnlog::note(What::Suspect, audiokit::level::rms(block), 0);
                }
                Some(BargeEvent::Dropped { ms }) => {
                    self.sink.duck(false);
                    turnlog::note(What::SuspectDropped, ms as u16, 0);
                }
                Some(BargeEvent::Confirmed { ms }) => {
                    turnlog::note(What::LocalConfirmed, ms as u16, 0);
                    self.local_cut = Some((self.input_ms(), self.reply_gen));
                    self.turn.barge_in(now_ms());
                }
                None => {}
            }
            let action = if self.ready {
                self.turn.mic(now_ms(), block)
            } else {
                MicAction::Drop
            };
            self.drain_turn(true);
            let ms = (piece.len() as u32 * 1000) / self.mic_rate.max(1);
            match action {
                MicAction::Drop => continue,
                MicAction::Silence => {
                    // (the end-of-turn assist sends its silence for as long as it lasts: the
                    // server's detector needs as much of it as its rule asks for)
                    if self.silence_ms >= SILENCE_TAIL_MS && !self.turn.end_assist() {
                        continue;
                    }
                    self.silence_ms = self.silence_ms.saturating_add(ms);
                }
                MicAction::Send => self.silence_ms = 0,
            }
            let samples = match &mut self.mic_rs {
                None => &block[..],
                Some(rs) => {
                    let (_, produced) = rs.process(block, &mut wire);
                    &wire[..produced]
                }
            };
            // Hand over in frame-sized pieces, making room first.
            let mut rest = samples;
            while !rest.is_empty() {
                if self.mic_len == 0 {
                    self.tx.rewind();
                    if self.tx.free() < self.mic_frame_room() {
                        self.drain().await?;
                    }
                }
                let take = rest.len().min(self.chunk_samples - self.mic_samples);
                self.mic_append(&rest[..take]);
                rest = &rest[take..];
            }
        }
        self.service_ctl().await
    }

    /// Feeds microphone audio that is ready for the wire: the characters a [`MicEncoder`]
    /// made of a block, and how many samples at the wire rate they are. Half-duplex calls
    /// only (the other classes decide by the samples what is sent): what `push_mic` would
    /// do with the block the characters were made of.
    pub async fn push_mic_wire(&mut self, chars: &[u8], samples: usize) -> Result<(), CallError> {
        if self.ended.is_some() {
            return Err(CallError::Ended);
        }
        let began = Instant::now();
        let t = tracehook::now();
        let done = self.push_wire_block(chars, samples).await;
        tracehook::ev(
            tracehook::kind::MIC_WRITE,
            0,
            chars.len() as u32,
            samples as u32,
            tracehook::since(t),
        );
        self.reading.mic_blocks += 1;
        self.reading.mic_us = self
            .reading
            .mic_us
            .saturating_add(began.elapsed().as_micros() as u32);
        done
    }

    async fn push_wire_block(&mut self, chars: &[u8], samples: usize) -> Result<(), CallError> {
        // (what a tap queued goes out before the audio that follows it)
        if self.ctl[0].is_some() {
            self.service_ctl().await?;
        }
        if !self.muted && !chars.is_empty() {
            let action = if self.ready {
                self.turn.mic(now_ms(), &mut [])
            } else {
                MicAction::Drop
            };
            self.drain_turn(true);
            if action != MicAction::Drop {
                if action == MicAction::Send {
                    self.silence_ms = 0;
                }
                if self.mic_len == 0 {
                    self.tx.rewind();
                    if self.tx.free() < self.mic_frame_room().max(chars.len() + CTL_RESERVE) {
                        self.drain().await?;
                    }
                    self.tx.set_pinned(true);
                    let spare = self.tx.spare();
                    spare[MAX_HEADER..MAX_HEADER + APPEND_PREFIX.len()]
                        .copy_from_slice(APPEND_PREFIX);
                    self.mic_len = APPEND_PREFIX.len();
                }
                let at = MAX_HEADER + self.mic_len;
                let spare = self.tx.spare();
                // (a block that would not fit the frame's room is not sent: blocks are
                // 20 ms, a frame holds 40)
                if at + chars.len() + APPEND_SUFFIX.len() + 4 <= spare.len() {
                    if action == MicAction::Silence {
                        // The end-of-turn assist: the same samples as silence. The block is
                        // whole base64 groups, and "AAAA" is three zero bytes.
                        spare[at..at + chars.len()].fill(b'A');
                    } else {
                        spare[at..at + chars.len()].copy_from_slice(chars);
                    }
                    self.mic_len += chars.len();
                    self.mic_samples += samples;
                    self.input_samples += samples as u64;
                }
                if self.mic_samples >= self.chunk_samples {
                    self.close_mic_frame();
                }
            }
        }
        self.service_ctl().await
    }

    /// Mutes or unmutes the microphone. On muting, half a second of silence is appended once
    /// so that the server VAD closes the turn (what the desktop does).
    pub async fn mute(&mut self, on: bool) -> Result<(), CallError> {
        tracehook::ev(tracehook::kind::MUTE, 0, u32::from(on), 0, 0);
        if on && !self.muted && self.ready && self.ended.is_none() {
            let zeros = [0i16; 240];
            let mut left = self.wire_mic_rate as usize / 2;
            while left > 0 {
                if self.mic_len == 0 {
                    self.tx.rewind();
                    if self.tx.free() < self.mic_frame_room() {
                        self.drain().await?;
                    }
                }
                let take = left
                    .min(zeros.len())
                    .min(self.chunk_samples - self.mic_samples);
                self.mic_append(&zeros[..take]);
                left -= take;
            }
            self.close_mic_frame();
            self.drain().await?;
        }
        self.muted = on;
        Ok(())
    }
}
