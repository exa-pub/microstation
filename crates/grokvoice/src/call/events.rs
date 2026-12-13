//! The server's side: the receive side's records become events of the call.

use super::*;

impl<'b, S: Read + Write + RxOffload, R: Rng, P: PlayoutSink> CallSession<'b, S, R, P> {
    /// One step over the receive side's records (and, while the session runs the receive side
    /// itself, over what was read). Synchronous: everything it touches is in memory.
    pub(super) fn rx_step(&mut self) -> Step {
        // Drop the caption text handed out by the previous event.
        if self.text_emitted > 0 {
            self.text.copy_within(self.text_emitted..self.text_len, 0);
            self.text_len -= self.text_emitted;
            self.text_emitted = 0;
        }
        loop {
            if self.ended.is_some() {
                return Step::Again;
            }
            if self.text_len > TEXT_CAP - crate::realtime::TEXT_PIECE_MAX - 4 {
                return Step::Out(Out::BotText);
            }
            let Some((t, len, next)) = self.q.peek(&mut self.inbox.rec) else {
                // Nothing queued. While the session runs the receive side: work through what
                // was read.
                if let Some(down) = self.down.as_mut() {
                    if !self.rx.is_empty() {
                        let n = down.feed(self.rx.data_mut(), &mut self.sink);
                        self.rx.consume(n);
                        if n > 0 || !self.q.is_empty() {
                            continue;
                        }
                        // The jitter buffer is full: let the speaker play.
                        return Step::Blocked;
                    }
                }
                if let Some(failed) = self.q.ended() {
                    if failed {
                        log::warn!("voice call: the connection failed");
                        self.end(EndReason::Dropped, 0, b"read failed");
                    } else {
                        self.end(EndReason::Dropped, 0, b"connection closed");
                    }
                    return Step::Again;
                }
                return Step::NeedInput;
            };
            self.q.commit(next);
            let rec = &self.inbox.rec[..len];
            match t {
                tag::AUDIO => {
                    // Audio that started to arrive: the bot speaks.
                    self.cur_samples =
                        u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
                    if !self.drop_audio {
                        self.bot_audio_started();
                    }
                }
                tag::CAPTION => {
                    // (nor are the captions of a cut-off answer shown)
                    if !self.drop_audio {
                        let take = rec.len().min(TEXT_CAP - self.text_len);
                        self.text[self.text_len..self.text_len + take]
                            .copy_from_slice(&rec[..take]);
                        self.text_len += take;
                    }
                }
                tag::TEXT => {
                    if core::mem::take(&mut self.evtext_done) {
                        self.evtext_len = 0;
                    }
                    let take = len.min(self.evtext.len() - self.evtext_len);
                    self.evtext[self.evtext_len..self.evtext_len + take]
                        .copy_from_slice(&self.inbox.rec[..take]);
                    self.evtext_len += take;
                }
                tag::EVENT => {
                    let ev = RxEvent::parse(rec);
                    // (its text came in the `TEXT` records before it)
                    if !ev.has_text {
                        self.evtext_len = 0;
                    }
                    self.evtext_done = true;
                    self.inbox.ev_id = ev.id;
                    self.inbox.ev_code = ev.code;
                    self.inbox.ev_name = ev.name;
                    if ev.stray {
                        log::warn!(
                            "voice call: audio streamed for an event that was no audio delta"
                        );
                    }
                    if let Some(out) = self.on_event(&ev) {
                        return Step::Out(out);
                    }
                    if self.pend[0].is_some() {
                        return Step::Again;
                    }
                }
                tag::PING => {
                    self.pong.clear();
                    let mut p = [0u8; 125];
                    let n = len.min(125);
                    p[..n].copy_from_slice(&rec[..n]);
                    self.pong.push_bytes(&p[..n]);
                    self.push_ctl(Ctl::Pong);
                }
                tag::CLOSE => {
                    let code = u16::from_le_bytes([rec[0], rec[1]]);
                    let mut detail = FixedStr::<64>::new();
                    detail.push_bytes(&rec[2..]);
                    self.on_close(code, detail);
                    return Step::Again;
                }
                tag::WS_ERROR => {
                    self.push_ctl(Ctl::Close(1002));
                    self.end(EndReason::Dropped, 1002, b"websocket protocol error");
                    return Step::Again;
                }
                _ => {}
            }
        }
    }

    /// Waits for input (or `tick`): what the receive side's queue or the stream brings.
    pub(super) async fn wait_input(&mut self, tick: Duration) -> Input {
        if self.down.is_none() {
            if let Either::Second(()) = select(self.q.wait(), Timer::after(tick)).await {
                return Input::Timeout;
            }
            let fed = self.q.fed.load(core::sync::atomic::Ordering::Relaxed);
            let n = fed.wrapping_sub(core::mem::replace(&mut self.fed_seen, fed));
            return Input::Bytes(n as usize);
        }
        if self.rx.is_full() {
            // (the receive side is blocked: nothing to read into)
            Timer::after(tick).await;
            return Input::Timeout;
        }
        match select(self.rx.fill(&mut self.stream), Timer::after(tick)).await {
            Either::First(Ok(0)) => Input::Closed,
            Either::First(Ok(n)) => Input::Bytes(n),
            Either::First(Err(kind)) => Input::Failed(kind),
            Either::Second(()) => Input::Timeout,
        }
    }

    fn bot_audio_started(&mut self) {
        if !self.playback_owed {
            // First audio of this response: it starts after whatever is still queued.
            self.playback_owed = true;
            self.reply_gen = self.reply_gen.wrapping_add(1);
            turnlog::note(What::BotAudio, 0, 0);
        }
        self.turn.bot_audio(now_ms());
    }

    fn on_close(&mut self, code: u16, detail: FixedStr<64>) {
        let text = detail.as_str();
        let refusal = REFUSALS.contains(&text) || (!self.refusal.is_empty() && !self.ready);
        let reason = if self.close_sent {
            EndReason::HungUp
        } else if refusal {
            EndReason::Refused
        } else {
            match code {
                4435 => EndReason::BotEnded,
                1008 if text.contains("concurrent") => EndReason::ConcurrentSession,
                1008 if text.contains("minute limit") => EndReason::MinuteLimit,
                1000 | 4000..=4999 => EndReason::Closed,
                _ => EndReason::Dropped,
            }
        };
        if !self.close_sent {
            // Complete the closing handshake with the same code.
            self.push_ctl(Ctl::Close(
                if (1000..5000).contains(&code) && code != 1005 && code != 1006 {
                    code
                } else {
                    1000
                },
            ));
        }
        let detail_bytes: FixedStr<64> = if text.is_empty() && reason == EndReason::Refused {
            FixedStr::from_text(self.refusal.as_str())
        } else {
            detail
        };
        self.end(reason, code, detail_bytes.as_bytes());
    }

    /// Acts on a complete server event. Returns what to report, if anything.
    fn on_event(&mut self, ev: &RxEvent) -> Option<Out> {
        let (kind, has_text) = (ev.kind, ev.has_text);
        let (item_id, response_id, id, code) = (&ev.item_id, &ev.response_id, &ev.id, &ev.code);
        let now = now_ms();
        tracehook::ev(
            tracehook::kind::EVENT,
            0,
            kind as u32,
            ev.samples as u32,
            ev.ms.map_or(0, |ms| ms.saturating_add(1)),
        );
        match kind {
            EventKind::SessionCreated | EventKind::SessionUpdated => {
                if !self.ready {
                    turnlog::note(What::Ready, 0, 0);
                    self.ready = true;
                    self.turn.start(now);
                    self.push_pend(Pend::Ready);
                }
            }
            EventKind::ConversationCreated => {
                if !id.is_empty() {
                    self.conversation = *id;
                }
            }
            EventKind::ResponseCreated => {
                turnlog::note(What::ResponseCreated, 0, 0);
                self.turn.reply_started(now);
                self.resp_seq = self.resp_seq.wrapping_add(1);
                self.response_active = true;
                self.response_spoke = false;
                self.response_id = *response_id;
                self.caught_up();
                self.drop_audio = false;
                self.had_caption_delta = false;
            }
            EventKind::AudioDelta => {
                let samples = ev.samples;
                self.cur_samples = 0;
                if let Some(heard) = self.owed_truncate.take() {
                    // (a cut fell into this delta while it arrived)
                    if !item_id.is_empty() {
                        let ms = self.samples_ms(heard);
                        turnlog::note(What::Truncate, ms.min(u32::from(u16::MAX)) as u16, 1);
                        self.push_truncate(*item_id, ev.content_index, ms);
                    }
                }
                if self.drop_audio {
                    return None;
                }
                if !item_id.is_empty() && samples > 0 {
                    // (its audio is the last `samples` the playout had queued at the event's end)
                    let end = ev.played + ev.queued;
                    self.add_span(
                        *item_id,
                        ev.content_index,
                        end.saturating_sub(samples as u64),
                        samples as u64,
                    );
                }
                if !response_id.is_empty() {
                    self.audio_response = *response_id;
                } else if !self.response_id.is_empty() {
                    self.audio_response = self.response_id;
                }
                if samples > 0 {
                    self.response_spoke = true;
                    self.bot_audio_started();
                    return Some(Out::BotAudio(samples));
                }
            }
            EventKind::AudioDone => self.sink.end_of_stream(),
            EventKind::TranscriptDelta => {
                self.had_caption_delta = true;
                self.response_spoke |= !self.drop_audio;
                if self.drop_audio {
                    self.text_len = 0;
                } else if self.text_len > 0 {
                    return Some(Out::BotText);
                }
            }
            EventKind::TranscriptDone => {
                if self.drop_audio {
                    return None;
                }
                self.push_pend(Pend::TranscriptDone);
                if !self.had_caption_delta && has_text {
                    return Some(Out::BotTextHeld);
                }
            }
            EventKind::ResponseDone => {
                let status = match code.as_str() {
                    "completed" => 1,
                    "cancelled" => 2,
                    "failed" => 3,
                    "incomplete" => 4,
                    _ => 0,
                };
                turnlog::note(What::ResponseDone, status, 0);
                self.response_active = false;
                self.caught_up();
                self.drop_audio = false;
                self.sink.end_of_stream();
                self.turn.bot_done(now);
            }
            EventKind::SpeechStarted => {
                // If the bot is speaking on a board whose microphone stays open, this is a
                // barge-in: the server has already cancelled its response; playback stops at
                // once and the server is told how much was heard (spec §4.7).
                turnlog::note(What::SpeechStarted, 0, 0);
                // ... unless it is about speech the station has already cut the bot for, and a
                // newer answer plays by now: that answer is not cut for it.
                if let Some((cut_ms, reply)) = self.local_cut.take() {
                    let same = ev.ms.is_none_or(|at| at <= cut_ms.saturating_add(MATCH_MS));
                    if same && reply != self.reply_gen {
                        let before = cut_ms.saturating_sub(ev.ms.unwrap_or(cut_ms));
                        turnlog::note(What::StaleStart, before.min(u32::from(u16::MAX)) as u16, 0);
                        return None;
                    }
                }
                self.turn.user_speech_started(now);
                self.drain_turn(false);
            }
            EventKind::SpeechStopped => {
                turnlog::note(What::SpeechStopped, 0, 0);
                self.turn.user_speech_stopped(now)
            }
            EventKind::UserTranscript => {
                turnlog::note(What::UserText, self.evtext_len as u16, 0);
                return has_text.then_some(Out::UserTranscript(true));
            }
            EventKind::UserTranscriptPartial => {
                return has_text.then_some(Out::UserTranscript(false))
            }
            EventKind::ToolCall => return Some(Out::ToolCall(ev.truncated)),
            EventKind::Error => {
                turnlog::note(What::Error, 0, 0);
                if REFUSALS.iter().any(|r| *code == *r) || *code == "usage_exhausted" {
                    self.refusal = *code;
                }
                return Some(Out::Error);
            }
            EventKind::Ping => self.ping_seen = true,
            EventKind::UserTranscriptFailed
            | EventKind::ItemAdded
            | EventKind::ItemTruncated
            | EventKind::Other => {}
        }
        // Turn changes caused by this event.
        self.drain_turn(true);
        None
    }

    fn make_event(&mut self, out: Out) -> CallEvent<'_> {
        match out {
            Out::BotAudio(samples) => CallEvent::BotAudio { samples },
            Out::BotText => {
                let text = utf8_prefix(&self.text[..self.text_len]);
                // An incomplete character at the end waits for its remaining bytes; anything
                // else that is not UTF-8 is dropped.
                self.text_emitted = if text.len() + 4 <= self.text_len {
                    self.text_len
                } else {
                    text.len()
                };
                CallEvent::BotTranscriptDelta(text)
            }
            Out::BotTextHeld => {
                CallEvent::BotTranscriptDelta(utf8_prefix(&self.evtext[..self.evtext_len]))
            }
            Out::UserTranscript(is_final) => CallEvent::UserTranscript {
                text: utf8_prefix(&self.evtext[..self.evtext_len]),
                is_final,
            },
            Out::ToolCall(truncated) => CallEvent::ToolCall {
                call_id: self.inbox.ev_id.as_str(),
                name: self.inbox.ev_name.as_str(),
                arguments: utf8_prefix(&self.evtext[..self.evtext_len]),
                truncated,
            },
            Out::Error => CallEvent::Error {
                code: self.inbox.ev_code.as_str(),
                message: utf8_prefix(&self.evtext[..self.evtext_len]),
            },
        }
    }

    /// The next event of the call. Cancel-safe: dropping the future loses nothing.
    ///
    /// Call it continuously; it is also what moves bot audio from the socket into the sink,
    /// watches the playback for the end of the bot's turn and keeps the connection alive.
    /// After `Ended` it keeps returning `Ended`.
    pub async fn next_event(&mut self) -> CallEvent<'_> {
        let out = loop {
            if let Some(p) = self.pop_pend() {
                return match p {
                    Pend::Ready => CallEvent::Ready,
                    Pend::Turn(state) => CallEvent::TurnState(state),
                    Pend::Interrupted(reason) => CallEvent::Interrupted(reason),
                    Pend::TranscriptDone => CallEvent::BotTranscriptDone,
                };
            }
            if let Some((reason, code)) = self.ended {
                // Best effort, once: the close reply.
                if !core::mem::replace(&mut self.end_flushed, true)
                    && (self.ctl[0].is_some() || !self.tx.is_empty())
                {
                    let _ = with_timeout(Duration::from_millis(500), self.service_ctl()).await;
                    self.ctl = [None; 6];
                }
                return CallEvent::Ended {
                    reason,
                    code,
                    detail: self.detail.as_str(),
                };
            }
            // A path that brings nothing any more. (Looked at on every pass, not when the wait
            // below times out: a caller who has other things to wait for — the microphone,
            // every 20 ms — starts this function again before any timer in it has run out,
            // and with an open microphone the rule never applied.)
            // Every byte the downlink took counts, wherever it was taken: with the receive
            // side offloaded, a frame that arrives while the caller is busy elsewhere (the
            // microphone's audio is sent every 20 ms) is worked through by `rx_step` at the
            // start of the next call, never by the wait below; counted there only, the pings
            // of a quiet line went unseen at random and a live call ended as dropped.
            let fed = self.q.fed.load(core::sync::atomic::Ordering::Relaxed);
            if fed != self.fed_alive {
                self.fed_alive = fed;
                self.last_rx = Instant::now();
            }
            if self.ping_seen && self.last_rx.elapsed() > self.silence_timeout {
                self.end(EndReason::Dropped, 0, b"no frames from the server");
                continue;
            }
            if self.ready {
                self.service_turn();
                if self.pend[0].is_some() {
                    continue;
                }
            }
            match self.service_ctl().await {
                Ok(()) => {}
                Err(CallError::BufferTooSmall) => self.ctl = [None; 6],
                Err(_) => continue,
            }
            // (while the rest of a cut-off answer is read: where the time goes, once a second)
            if self.cut.is_some() {
                match self.reading.since {
                    None => {
                        self.reading = Reading::default();
                        self.reading.since = Some(Instant::now());
                    }
                    Some(since) if since.elapsed() >= Duration::from_secs(1) => {
                        self.report_reading();
                        self.reading.since = Some(Instant::now());
                    }
                    Some(_) => {}
                }
            }
            let stepped = Instant::now();
            let step = self.rx_step();
            self.reading.step_us = self
                .reading
                .step_us
                .saturating_add(stepped.elapsed().as_micros() as u32);
            match step {
                Step::Out(out) => break out,
                Step::Again => continue,
                Step::Blocked => {
                    // The jitter buffer is full: let the speaker play.
                    Timer::after(Duration::from_millis(10)).await;
                    continue;
                }
                Step::NeedInput => {}
            }
            // Wait for input, but look at the playback regularly while the bot's turn is
            // being played out, and watch for a dead path.
            let tick = if self.turn.state() == TurnState::BotSpeaking || !self.sink.is_idle() {
                Duration::from_millis(20)
            } else {
                Duration::from_millis(1000)
            };
            let began = Instant::now();
            // (the session's own reads directly: a frame less on the stack under the TLS read)
            let input = if self.down.is_some() && !self.rx.is_full() {
                match select(self.rx.fill(&mut self.stream), Timer::after(tick)).await {
                    Either::First(Ok(0)) => Input::Closed,
                    Either::First(Ok(n)) => Input::Bytes(n),
                    Either::First(Err(kind)) => Input::Failed(kind),
                    Either::Second(()) => Input::Timeout,
                }
            } else {
                self.wait_input(tick).await
            };
            self.reading.read_us = self
                .reading
                .read_us
                .saturating_add(began.elapsed().as_micros() as u32);
            match input {
                Input::Closed => self.end(EndReason::Dropped, 0, b"connection closed"),
                Input::Bytes(n) => {
                    self.last_rx = Instant::now();
                    if let Some((_, bytes)) = &mut self.cut {
                        *bytes = bytes.saturating_add(n as u32);
                        self.reading.bytes += n as u32;
                    }
                    // An answer arrives faster than it is played, so there is input again and
                    // again without a wait: give way before each piece is worked through, or
                    // whoever shares the executor (the speaker's pump) waits until the playout
                    // buffer is full — on the device a second without a pause, and the
                    // speaker ran dry half a second into the answer.
                    // (Not while the rest of an answer that was cut off is thrown away:
                    // nothing is played then, and everything the service says next waits
                    // behind it. On the board that rest is through a quarter sooner.)
                    if !self.drop_audio && self.down.is_some() {
                        embassy_futures::yield_now().await;
                    }
                }
                Input::Failed(kind) => {
                    log::warn!("voice call: read failed: {kind:?}");
                    self.end(EndReason::Dropped, 0, b"read failed");
                }
                Input::Timeout => {}
            }
        };
        self.make_event(out)
    }
}

/// What the session's wait for input brought.
pub(super) enum Input {
    Timeout,
    /// Bytes read (or taken by the offloaded receive side since the last look).
    Bytes(usize),
    Closed,
    Failed(ErrorKind),
}

/// A server event as the receive side reports it (`downlink::tag::EVENT`).
#[derive(Clone, Copy)]
struct RxEvent {
    kind: EventKind,
    stray: bool,
    has_text: bool,
    /// The text did not fit the hold buffer.
    truncated: bool,
    /// Samples queued for this event (audio deltas).
    samples: usize,
    /// The playout when the event ended: played and queued samples.
    played: u64,
    queued: u64,
    /// `audio_start_ms` / `audio_end_ms`.
    ms: Option<u32>,
    content_index: u8,
    item_id: FixedStr<48>,
    response_id: FixedStr<48>,
    id: FixedStr<64>,
    code: FixedStr<48>,
    name: FixedStr<48>,
}

impl RxEvent {
    fn parse(rec: &[u8]) -> Self {
        let u64_at = |i: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&rec[i..i + 8]);
            u64::from_le_bytes(b)
        };
        let mut at = crate::downlink::HEAD;
        let mut next = || {
            let n = usize::from(rec[at]);
            let s = &rec[at + 1..at + 1 + n];
            at += 1 + n;
            s
        };
        let (item_id, response_id, id, code, name) = (next(), next(), next(), next(), next());
        let fs48 = |b: &[u8]| {
            let mut f = FixedStr::<48>::new();
            f.push_bytes(b);
            f
        };
        let mut idf = FixedStr::<64>::new();
        idf.push_bytes(id);
        Self {
            kind: EventKind::from_u8(rec[0]),
            stray: rec[1] & 1 != 0,
            has_text: rec[1] & 2 != 0,
            truncated: rec[1] & 4 != 0,
            samples: u32::from_le_bytes([rec[2], rec[3], rec[4], rec[5]]) as usize,
            played: u64_at(6),
            queued: u64_at(14),
            ms: Some(u32::from_le_bytes([rec[22], rec[23], rec[24], rec[25]]))
                .filter(|&ms| ms != u32::MAX),
            content_index: rec[26],
            item_id: fs48(item_id),
            response_id: fs48(response_id),
            id: idf,
            code: fs48(code),
            name: fs48(name),
        }
    }
}
