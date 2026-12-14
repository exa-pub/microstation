//! Trace points of a bring-up timeline (`trace on` / `trace dump` on the firmware's console).
//!
//! The portable crates and the vendored drivers call [`ev`] where something happens on the way
//! of the bot's audio from the socket to the speaker. Without the `on` feature (production
//! builds, host tests) both functions are empty and inline to nothing. With it — only the
//! firmware's `bringup` feature enables it — they call two functions the firmware defines,
//! which store a 20-byte record (time in microseconds, core, kind, three numbers) while a
//! trace is armed and return at once otherwise.
#![no_std]

/// What a record is about. The numbers `x`, `a`, `b`, `c` mean what each kind says.
pub mod kind {
    /// Frame handed to the driver by the WiFi library: x local port, a TCP sequence number,
    /// b payload bytes | 1<<16 copied to the PSRAM pool | 1<<17 dropped (queue full),
    /// c frames waiting before it.
    pub const RX_CB: u8 = 1;
    /// Frame taken from the radio's queue by the network task: x, a, b as RX_CB.
    pub const RX_INGEST: u8 = 2;
    /// TCP segment sent: x local port, a acknowledgement number, b advertised window
    /// (bytes, after any experiment), c payload bytes | flags << 16.
    pub const TX_SEG: u8 = 3;
    /// Bytes taken from a socket by its reader: x port, a bytes, b socket fill before,
    /// c microseconds the read waited for data.
    pub const SOCK_READ: u8 = 4;
    /// TLS record header seen: x port, a record length, b content type.
    pub const TLS_HDR: u8 = 5;
    /// Last byte of a TLS record handed to the TLS layer: x port, a record length.
    pub const TLS_REC: u8 = 6;
    /// Plaintext handed up by the TLS layer: x port, a bytes, c microseconds the read took.
    pub const TLS_PLAIN: u8 = 7;
    /// Plaintext written into TLS: x port, a bytes, c microseconds.
    pub const TLS_WRITE: u8 = 8;
    /// WebSocket frame header parsed: a payload bytes, b opcode | fin << 8.
    pub const WS_FRAME: u8 = 9;
    /// WebSocket message complete: a 1 = text.
    pub const WS_END: u8 = 10;
    /// Server event complete (call): a event kind number, b audio samples queued for it,
    /// c its `audio_start_ms` / `audio_end_ms` + 1 (0: none).
    pub const EVENT: u8 = 11;
    /// JSON/base64 decoding of an audio piece (call): a base64 characters, b samples out,
    /// c microseconds.
    pub const B64: u8 = 12;
    /// HTTP body piece read (speech): a bytes.
    pub const BODY: u8 = 13;
    /// MP3 frame decoded (speech): a bytes used, b samples out, c microseconds.
    pub const MP3: u8 = 14;
    /// Resampling: a samples in, b samples out, c microseconds.
    pub const RESAMPLE: u8 = 15;
    /// Samples into the playout buffer: a samples, b queued after.
    pub const PLAY_PUSH: u8 = 16;
    /// Samples out of the playout buffer toward the speaker: x the level of what was popped
    /// (RMS), a samples, b queued after, c real samples among them | underruns << 16.
    pub const PLAY_POP: u8 = 17;
    /// Samples into the DMA ring of the speaker: a samples, b ring bytes free before,
    /// c microseconds the write waited for room.
    pub const SPK_DMA: u8 = 18;
    /// The speaker's ring ran dry: a milliseconds of silence.
    pub const SPK_DRY: u8 = 19;
    /// Microphone frame written into the call: a characters, b samples, c microseconds.
    pub const MIC_WRITE: u8 = 20;
    /// Microphone frame prepared (audio task): a samples, c microseconds.
    pub const MIC_PREP: u8 = 21;
    /// Connection opened: x local port, a which host (1 voice, 2 API, 3 test host, 0 other).
    pub const CONN: u8 = 23;
    /// A marker from the console: a code.
    pub const MARK: u8 = 24;
    /// An entry of the call's turn record (`grokvoice::turnlog`): x what, a and b its numbers.
    pub const TURN: u8 = 25;
    /// The call's microphone muted (a 1) or unmuted (a 0).
    pub const MUTE: u8 = 26;
}

#[cfg(feature = "on")]
extern "Rust" {
    fn station_trace_ev(kind: u8, x: u16, a: u32, b: u32, c: u32);
    fn station_trace_now() -> u32;
}

/// Records an event (nothing unless a trace is armed).
#[inline(always)]
pub fn ev(kind: u8, x: u16, a: u32, b: u32, c: u32) {
    #[cfg(feature = "on")]
    // SAFETY: defined by the firmware's bring-up build, the only one with the feature
    unsafe {
        station_trace_ev(kind, x, a, b, c)
    }
    #[cfg(not(feature = "on"))]
    let _ = (kind, x, a, b, c);
}

/// Microseconds on the trace's clock (0 unless a trace is armed): for durations.
#[inline(always)]
pub fn now() -> u32 {
    #[cfg(feature = "on")]
    // SAFETY: as above
    unsafe {
        station_trace_now()
    }
    #[cfg(not(feature = "on"))]
    0
}

/// Microseconds since `t0` (from [`now`]); 0 unless a trace is armed.
#[inline(always)]
pub fn since(t0: u32) -> u32 {
    if t0 == 0 {
        0
    } else {
        now().wrapping_sub(t0)
    }
}
