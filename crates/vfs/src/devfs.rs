//! Device and status files: [`DevFs`] (mounted at `/dev`) and [`ProcFs`]
//! (mounted at `/proc`), both driven by one trait, [`DeviceNodes`], that the
//! firmware implements.
//!
//! # `/dev`
//!
//! | node | mode | behaviour |
//! | --- | --- | --- |
//! | `screen.bmp` | r | the framebuffer as a 24-bit bottom-up BMP; exact size, seekable |
//! | `screen.raw` | r | the framebuffer as RGB565 little-endian, `w*h*2` bytes; seekable |
//! | `screen.png` | r | the framebuffer as a PNG (see [`png`]); size unknown (0), sequential read only |
//! | `mic.wav` | r/w | reading records: a PCM16 mono WAV of exactly the configured duration. Writing a number of seconds (`3`, `2.5`) sets the duration of the *next* recording only. One recording at a time (`Busy`) |
//! | `speaker` | w | plays what is written: a WAV stream (PCM 8/16 bit, mono/stereo) or, without a RIFF header, raw PCM16LE mono at [`DevConfig::raw_pcm_rate`]. `close` waits until playback has drained. One writer at a time (`Busy`) |
//! | `touch` | w | lines of `x y [ms]` (tap) or `x1 y1 x2 y2 [ms]` (swipe) |
//! | `keys` | w | `A`, `B` or `C`, each optionally followed by a hold time in ms |
//! | `backlight` | r/w | read: `80\n` (percent); write a number 0–100 |
//! | `null` `zero` | r/w | as on Unix |
//! | `random` `urandom` | r | random bytes |
//!
//! Text written to `touch`, `keys`, `backlight` and `mic.wav` is processed
//! line by line: a line runs when its newline arrives, an unterminated last
//! line runs on `close`. Numbers are separated by blanks or commas. A line
//! is checked completely before any of it is executed; a bad line fails the
//! `write` (or `close`) with `Invalid`.
//!
//! All nodes report [`FileType::Device`]. `stat` gives the exact size for
//! `screen.bmp`/`screen.raw` and 0 for everything else; `fstat` of an open
//! recording also knows its exact length. The open flags `CREATE`,
//! `TRUNCATE` and `APPEND` are accepted and ignored (that is what `>` and
//! `>>` use). Opening a node in a direction it does not support gives
//! `PermissionDenied`, as do `mkdir`, `remove` and `rename`.
//!
//! # `/proc`
//!
//! Small read-only text files. The content is produced by the firmware when
//! the file is opened and then served from that snapshot, so a reader sees
//! one consistent state. `stat` reports size 0, as on Linux.
//!
//! # Cancellation
//!
//! A task may be dropped at any await point. No `RefCell` borrow is held
//! across an await; the per-handle state is copied out, and written back
//! before each await. After a cancelled call the VFS calls `release`, which
//! stops the microphone or aborts the playback that the handle owned.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use core::cell::{Cell, RefCell};

use async_trait::async_trait;

use crate::{
    DirEntry, Error, Fh, FileSystem, FileType, FsStats, HandleTable, Metadata, OpenFlags, Result,
    SeekFrom,
};

pub mod mock;
pub mod png;
pub mod wav;

use png::{rgb565_to_888, PngEncoder};
use wav::{wav_header, WavParser, WAV_HEADER_LEN};

/// The `/proc` files every station is expected to provide.
pub const DEFAULT_PROC_NODES: [&str; 6] =
    ["meminfo", "uptime", "wifi", "apps", "version", "battery"];

/// One of the three touch buttons below the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    A,
    B,
    C,
}

/// A synthetic input gesture, in screen coordinates (already validated
/// against [`DeviceNodes::screen_size`]). `ms` is how long the finger stays
/// down (tap, key) or how long the movement takes (swipe).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    Tap {
        x: u16,
        y: u16,
        ms: u32,
    },
    Swipe {
        x1: u16,
        y1: u16,
        x2: u16,
        y2: u16,
        ms: u32,
    },
    Key {
        key: Key,
        ms: u32,
    },
}

/// What the device/proc filesystems need from the firmware.
///
/// Only the two screen accessors are required. Everything else has a default
/// that makes the corresponding node fail with [`Error::Unsupported`] (or do
/// nothing, for the `stop`/`abort`/hook methods), so a firmware can start
/// with a framebuffer and add hardware piece by piece.
///
/// Rules for implementations:
/// - Calls arrive from several tasks of one single-threaded executor. The
///   filesystems make sure that at most one recording and one playback
///   exist at a time, and they hold none of their own state borrowed while
///   an `async` method of this trait is pending.
/// - The futures of the `async` methods may be dropped at any time. After
///   that the filesystem calls [`mic_stop`](Self::mic_stop) or
///   [`speaker_abort`](Self::speaker_abort); a dropped
///   [`input`](Self::input) must leave no finger down.
/// - The synchronous methods must not block and must not call back into
///   the filesystems: they are called from `open`, `read` and from
///   `release` (which runs inside `Drop`).
#[async_trait(?Send)]
pub trait DeviceNodes {
    // ---- screen ------------------------------------------------------

    /// Width and height of the framebuffer in pixels. Must not change.
    fn screen_size(&self) -> (u16, u16);

    /// Copy `out.len()` pixels (RGB565) of row `y`, starting at column `x`,
    /// into `out`. The range always lies inside the screen. This is called
    /// a few dozen pixels at a time, or a row at a time: never keep or build
    /// a copy of the whole frame for it.
    fn screen_read(&self, x: u16, y: u16, out: &mut [u16]);

    /// A screen node has been opened. The pixels should stay stable until
    /// the matching [`screen_thaw`](Self::screen_thaw) (e.g. snapshot the
    /// framebuffer into PSRAM, or pause redrawing) so that a screenshot
    /// that takes seconds to transfer is not torn. Calls nest: keep a count.
    /// Optional; without it a screenshot may mix two frames.
    fn screen_freeze(&self) {}

    /// The screen node opened with [`screen_freeze`](Self::screen_freeze)
    /// has been closed or released.
    fn screen_thaw(&self) {}

    // ---- microphone --------------------------------------------------

    /// Start capturing and return the sample rate in Hz. Samples are queued
    /// from now on. Fails with `Busy` while the speaker is in use.
    fn mic_start(&self) -> Result<u32> {
        Err(Error::Unsupported)
    }

    /// Wait until at least one captured sample (PCM16 mono) is available,
    /// copy up to `out.len()` of them and return how many. `Ok(0)` means the
    /// capture has ended early; the rest of the recording is then silence.
    /// Samples that are not fetched in time may be dropped.
    async fn mic_read(&self, _out: &mut [i16]) -> Result<usize> {
        Err(Error::Unsupported)
    }

    /// Stop capturing and discard queued samples. Called exactly once per
    /// successful [`mic_start`](Self::mic_start), possibly from `Drop`.
    fn mic_stop(&self) {}

    // ---- speaker -----------------------------------------------------

    /// Prepare to play PCM16 mono at `rate` Hz. May fail with `Unsupported`
    /// for a rate the hardware cannot do, or `Busy` while the microphone is
    /// in use.
    fn speaker_start(&self, _rate: u32) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Queue samples for playback, waiting while the playback buffer is
    /// full (this is the flow control of a `write` to `/dev/speaker`).
    /// Blocks of at most [`AUDIO_BLOCK`] samples.
    async fn speaker_write(&self, _samples: &[i16]) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Wait until everything queued has been played, then stop. Ends the
    /// playback begun by [`speaker_start`](Self::speaker_start).
    async fn speaker_finish(&self) -> Result<()> {
        Ok(())
    }

    /// Stop playing at once and discard what is queued. Called instead of
    /// (or after a failed or cancelled) `speaker_finish`, possibly from `Drop`.
    fn speaker_abort(&self) {}

    // ---- input injection, backlight ----------------------------------

    /// Perform a synthetic tap, swipe or key press and return when it is
    /// over (so that a screenshot taken next shows its effect).
    async fn input(&self, _event: InputEvent) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Backlight brightness in percent (0–100).
    fn backlight(&self) -> Result<u8> {
        Err(Error::Unsupported)
    }

    /// Set the backlight brightness; `percent` is at most 100.
    async fn set_backlight(&self, _percent: u8) -> Result<()> {
        Err(Error::Unsupported)
    }

    // ---- misc --------------------------------------------------------

    /// Fill `buf` with random bytes (`/dev/random`).
    fn fill_random(&self, _buf: &mut [u8]) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Names of the files in `/proc`. Override to add more.
    fn proc_nodes(&self) -> &[&'static str] {
        &DEFAULT_PROC_NODES
    }

    /// Append the current text of the `/proc` file `name` to `out` and
    /// return true, or return false if there is no such information.
    /// Called once per `open`; keep the text small (a few hundred bytes).
    fn proc_read(&self, _name: &str, _out: &mut String) -> bool {
        false
    }
}

/// Largest block of samples passed to [`DeviceNodes::speaker_write`] or
/// requested from [`DeviceNodes::mic_read`] in one call.
pub const AUDIO_BLOCK: usize = 128;

/// Tunables of [`DevFs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevConfig {
    /// Length of a recording when none was written to `/dev/mic.wav`.
    pub mic_default_ms: u32,
    /// Longest recording; longer requests are clamped to this.
    pub mic_max_ms: u32,
    /// Sample rate of data written to `/dev/speaker` without a WAV header.
    pub raw_pcm_rate: u32,
    /// Duration of a tap when the line gives none.
    pub tap_ms: u32,
    /// Duration of a swipe when the line gives none.
    pub swipe_ms: u32,
    /// Hold time of a key when none is given.
    pub key_ms: u32,
    /// Longest accepted tap/swipe/key duration (`Invalid` above it).
    pub max_input_ms: u32,
}

impl DevConfig {
    pub const DEFAULT: DevConfig = DevConfig {
        mic_default_ms: 5_000,
        mic_max_ms: 30_000,
        raw_pcm_rate: 16_000,
        tap_ms: 60,
        swipe_ms: 300,
        key_ms: 60,
        max_input_ms: 10_000,
    };
}

impl Default for DevConfig {
    fn default() -> Self {
        DevConfig::DEFAULT
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    ScreenBmp,
    ScreenPng,
    ScreenRaw,
    Mic,
    Speaker,
    Touch,
    Keys,
    Backlight,
    Null,
    Zero,
    Random,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
    Both,
}

const NODES: [(&str, Kind, Access); 12] = [
    ("screen.bmp", Kind::ScreenBmp, Access::Read),
    ("screen.png", Kind::ScreenPng, Access::Read),
    ("screen.raw", Kind::ScreenRaw, Access::Read),
    ("mic.wav", Kind::Mic, Access::Both),
    ("speaker", Kind::Speaker, Access::Write),
    ("touch", Kind::Touch, Access::Write),
    ("keys", Kind::Keys, Access::Write),
    ("backlight", Kind::Backlight, Access::Both),
    ("null", Kind::Null, Access::Both),
    ("zero", Kind::Zero, Access::Both),
    ("random", Kind::Random, Access::Read),
    ("urandom", Kind::Random, Access::Read),
];

const MAX_HANDLES: usize = 16;
const BMP_HEADER_LEN: usize = 54;
/// Pixels fetched per [`DeviceNodes::screen_read`] call by the BMP/raw readers.
const PIXEL_BLOCK: usize = 64;
/// Longest accepted line of a text node.
const LINE_MAX: usize = 64;

const DIR_META: Metadata = Metadata {
    kind: FileType::Dir,
    size: 0,
    mtime: 0,
    readonly: true,
};

const STATS: FsStats = FsStats {
    total_bytes: 0,
    free_bytes: 0,
    block_size: 1,
};

/// Split a backend path into the name of the top-level entry (`None` for
/// the root) and whether more components follow.
fn top_level(path: &str) -> (Option<&str>, bool) {
    let p = path.trim_start_matches('/');
    if p.is_empty() {
        return (None, false);
    }
    match p.find('/') {
        Some(i) => (Some(&p[..i]), true),
        None => (Some(p), false),
    }
}

fn bmp_stride(w: u16) -> u64 {
    (w as u64 * 3 + 3) & !3
}

fn screen_bytes(kind: Kind, w: u16, h: u16) -> u64 {
    match kind {
        Kind::ScreenBmp => BMP_HEADER_LEN as u64 + bmp_stride(w) * h as u64,
        Kind::ScreenRaw => w as u64 * h as u64 * 2,
        _ => 0,
    }
}

fn bmp_header(w: u16, h: u16) -> [u8; BMP_HEADER_LEN] {
    let image = bmp_stride(w) * h as u64;
    let image32 = image.min(u32::MAX as u64 - BMP_HEADER_LEN as u64) as u32;
    let mut b = [0u8; BMP_HEADER_LEN];
    b[0..2].copy_from_slice(b"BM");
    b[2..6].copy_from_slice(&(image32 + BMP_HEADER_LEN as u32).to_le_bytes());
    b[10..14].copy_from_slice(&(BMP_HEADER_LEN as u32).to_le_bytes());
    b[14..18].copy_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
    b[18..22].copy_from_slice(&(w as u32).to_le_bytes());
    b[22..26].copy_from_slice(&(h as u32).to_le_bytes()); // positive: bottom-up
    b[26..28].copy_from_slice(&1u16.to_le_bytes()); // planes
    b[28..30].copy_from_slice(&24u16.to_le_bytes()); // bits per pixel
    b[34..38].copy_from_slice(&image32.to_le_bytes());
    b[38..42].copy_from_slice(&2835u32.to_le_bytes()); // 72 dpi
    b[42..46].copy_from_slice(&2835u32.to_le_bytes());
    b
}

fn seek_to(cur: u64, size: u64, pos: SeekFrom) -> Result<u64> {
    match pos {
        SeekFrom::Start(n) => Some(n),
        SeekFrom::End(d) => size.checked_add_signed(d),
        SeekFrom::Current(d) => cur.checked_add_signed(d),
    }
    .ok_or(Error::Invalid)
}

/// A seek on a stream that cannot seek: only "stay where you are" works.
fn seek_stream(cur: u64, pos: SeekFrom) -> Result<u64> {
    match pos {
        SeekFrom::Start(n) if n == cur => Ok(cur),
        SeekFrom::Current(0) => Ok(cur),
        _ => Err(Error::Unsupported),
    }
}

/// Next token of a text line: tokens are separated by blanks and commas.
fn next_token<'a>(line: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let is_sep = |b: u8| matches!(b, b' ' | b'\t' | b'\r' | b',');
    while *pos < line.len() && is_sep(line[*pos]) {
        *pos += 1;
    }
    let start = *pos;
    while *pos < line.len() && !is_sep(line[*pos]) {
        *pos += 1;
    }
    if start == *pos {
        None
    } else {
        Some(&line[start..*pos])
    }
}

fn parse_u32(tok: &[u8]) -> Option<u32> {
    if tok.is_empty() {
        return None;
    }
    let mut v: u32 = 0;
    for &b in tok {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(v)
}

/// Decimal seconds (`3`, `2.5`, `.25`) to milliseconds.
fn parse_seconds_ms(tok: &[u8]) -> Option<u32> {
    let (int, frac) = match tok.iter().position(|&b| b == b'.') {
        Some(i) => (&tok[..i], &tok[i + 1..]),
        None => (tok, &tok[..0]),
    };
    if int.is_empty() && frac.is_empty() {
        return None;
    }
    let secs = if int.is_empty() { 0 } else { parse_u32(int)? };
    let mut ms = 0;
    let mut scale = 100;
    for &b in frac {
        if !b.is_ascii_digit() {
            return None;
        }
        ms += (b - b'0') as u32 * scale;
        scale /= 10;
    }
    secs.checked_mul(1000)?.checked_add(ms)
}

fn parse_key(tok: &[u8]) -> Option<Key> {
    match tok {
        [b'a' | b'A'] => Some(Key::A),
        [b'b' | b'B'] => Some(Key::B),
        [b'c' | b'C'] => Some(Key::C),
        _ => None,
    }
}

/// State of a handle that takes (and for `backlight` also gives) short text.
#[derive(Clone, Copy)]
struct TextIo {
    kind: Kind,
    readable: bool,
    writable: bool,
    /// The unfinished input line.
    line: [u8; LINE_MAX],
    len: u8,
    /// Text served to a reader, produced at open.
    snap: [u8; 5],
    snap_len: u8,
    rpos: u8,
}

/// State of an open recording.
#[derive(Clone, Copy)]
struct Rec {
    rate: u32,
    /// Length of the whole WAV file in bytes.
    total: u32,
    /// Bytes handed to the reader so far.
    pos: u32,
    /// High byte of a sample whose low byte ended a read.
    carry: Option<u8>,
    /// The device stopped delivering; the rest is silence.
    drained: bool,
    /// The microphone is running for this handle.
    active: bool,
    failed: Option<Error>,
}

/// State of the writer of `/dev/speaker`.
#[derive(Clone, Copy)]
struct Spk {
    parser: WavParser,
    /// `speaker_start` has succeeded and no finish/abort happened yet.
    started: bool,
    failed: Option<Error>,
}

enum Handle {
    Dir {
        next: usize,
    },
    /// `screen.bmp` / `screen.raw`: a window into a computed file.
    Screen {
        kind: Kind,
        w: u16,
        h: u16,
        pos: u64,
    },
    Png(Box<PngEncoder>),
    Rec(Rec),
    Text(TextIo),
    Speaker(Spk),
    /// `null`, `zero`, `random`, and any node opened without READ or WRITE.
    Simple {
        kind: Kind,
        readable: bool,
        writable: bool,
    },
}

/// The `/dev` filesystem. See the module docs.
pub struct DevFs {
    nodes: Rc<dyn DeviceNodes>,
    cfg: DevConfig,
    handles: RefCell<HandleTable<Handle>>,
    /// A recording is in progress.
    mic_busy: Cell<bool>,
    /// `/dev/speaker` is open.
    speaker_busy: Cell<bool>,
    /// Duration written to `/dev/mic.wav` for the next recording.
    next_rec_ms: Cell<Option<u32>>,
}

/// Ends a playback if `close` fails or is cancelled half-way.
struct SpeakerGuard<'a> {
    fs: &'a DevFs,
    abort: bool,
}

impl Drop for SpeakerGuard<'_> {
    fn drop(&mut self) {
        if self.abort {
            self.fs.nodes.speaker_abort();
        }
        self.fs.speaker_busy.set(false);
    }
}

impl DevFs {
    pub fn new(nodes: Rc<dyn DeviceNodes>, cfg: DevConfig) -> DevFs {
        DevFs {
            nodes,
            cfg,
            handles: RefCell::new(HandleTable::new(MAX_HANDLES)),
            mic_busy: Cell::new(false),
            speaker_busy: Cell::new(false),
            next_rec_ms: Cell::new(None),
        }
    }

    /// Number of open handles (for leak checks in tests).
    pub fn open_handles(&self) -> usize {
        self.handles.borrow().len()
    }

    /// Duration of the next recording in milliseconds.
    pub fn next_recording_ms(&self) -> u32 {
        self.next_rec_ms
            .get()
            .unwrap_or(self.cfg.mic_default_ms)
            .min(self.cfg.mic_max_ms)
    }

    fn lookup(path: &str) -> Result<Option<(Kind, Access)>> {
        let (name, deeper) = top_level(path);
        let Some(name) = name else {
            return Ok(None);
        };
        match NODES.iter().find(|n| n.0 == name) {
            Some(_) if deeper => Err(Error::NotDir),
            Some(n) => Ok(Some((n.1, n.2))),
            None => Err(Error::NotFound),
        }
    }

    fn meta(&self, kind: Kind, access: Access) -> Metadata {
        let size = match kind {
            Kind::ScreenBmp | Kind::ScreenRaw => {
                let (w, h) = self.nodes.screen_size();
                screen_bytes(kind, w, h)
            }
            _ => 0,
        };
        Metadata {
            kind: FileType::Device,
            size,
            mtime: 0,
            readonly: access == Access::Read,
        }
    }

    fn kind_meta(&self, kind: Kind) -> Metadata {
        let access = NODES
            .iter()
            .find(|n| n.1 == kind)
            .map_or(Access::Both, |n| n.2);
        self.meta(kind, access)
    }

    fn insert(&self, h: Handle) -> Result<Fh> {
        self.handles.borrow_mut().insert(h)
    }

    /// Store the state of a handle (if the handle still exists).
    fn put(&self, fh: Fh, h: Handle) {
        if let Ok(slot) = self.handles.borrow_mut().get_mut(fh) {
            *slot = h;
        }
    }

    /// Copy bytes of the computed `screen.bmp` / `screen.raw` file.
    fn read_screen(&self, kind: Kind, w: u16, h: u16, pos: u64, buf: &mut [u8]) -> usize {
        let size = screen_bytes(kind, w, h);
        if pos >= size {
            return 0;
        }
        let n = (size - pos).min(buf.len() as u64) as usize;
        let mut px = [0u16; PIXEL_BLOCK];
        let mut done = 0;
        while done < n {
            let p = pos + done as u64;
            let left = n - done;
            if kind == Kind::ScreenRaw {
                let pixel = p / 2;
                let (x, y) = ((pixel % w as u64) as u16, (pixel / w as u64) as u16);
                let skip = (p % 2) as usize;
                let count = PIXEL_BLOCK
                    .min((w - x) as usize)
                    .min((left + skip).div_ceil(2));
                self.nodes.screen_read(x, y, &mut px[..count]);
                let bytes = px[..count].iter().flat_map(|v| v.to_le_bytes()).skip(skip);
                for (dst, b) in buf[done..n].iter_mut().zip(bytes) {
                    *dst = b;
                    done += 1;
                }
            } else if p < BMP_HEADER_LEN as u64 {
                let header = bmp_header(w, h);
                let k = left.min(BMP_HEADER_LEN - p as usize);
                buf[done..done + k].copy_from_slice(&header[p as usize..p as usize + k]);
                done += k;
            } else {
                let off = p - BMP_HEADER_LEN as u64;
                let stride = bmp_stride(w);
                // The file starts with the bottom row.
                let y = h - 1 - (off / stride) as u16;
                let col = (off % stride) as usize;
                if col >= w as usize * 3 {
                    // Row padding.
                    let k = left.min(stride as usize - col);
                    buf[done..done + k].fill(0);
                    done += k;
                } else {
                    let x = (col / 3) as u16;
                    let skip = col % 3;
                    let count = PIXEL_BLOCK
                        .min((w - x) as usize)
                        .min((left + skip).div_ceil(3));
                    self.nodes.screen_read(x, y, &mut px[..count]);
                    let bytes = px[..count]
                        .iter()
                        .flat_map(|&v| {
                            let [r, g, b] = rgb565_to_888(v);
                            [b, g, r]
                        })
                        .skip(skip);
                    for (dst, b) in buf[done..n].iter_mut().zip(bytes) {
                        *dst = b;
                        done += 1;
                    }
                }
            }
        }
        n
    }

    /// The microphone of `rec` is no longer needed.
    fn stop_mic(&self, rec: &mut Rec) {
        if rec.active {
            rec.active = false;
            self.nodes.mic_stop();
            self.mic_busy.set(false);
        }
    }

    async fn read_mic(&self, fh: Fh, mut rec: Rec, buf: &mut [u8]) -> Result<usize> {
        if let Some(e) = rec.failed {
            return Err(e);
        }
        if rec.pos >= rec.total {
            return Ok(0);
        }
        let mut n = 0;
        if (rec.pos as usize) < WAV_HEADER_LEN {
            let header = wav_header(rec.rate, (rec.total - WAV_HEADER_LEN as u32) / 2);
            let at = rec.pos as usize;
            n = buf.len().min(WAV_HEADER_LEN - at);
            buf[..n].copy_from_slice(&header[at..at + n]);
        } else if let Some(b) = rec.carry.take() {
            buf[0] = b;
            n = 1;
        } else {
            let want = buf.len().min((rec.total - rec.pos) as usize);
            let count = want.div_ceil(2).min(AUDIO_BLOCK);
            let mut block = [0i16; AUDIO_BLOCK];
            let got = if rec.drained {
                count
            } else {
                // The state in the table is still the one from before this
                // read: if the task is cancelled here, nothing is lost.
                match self.nodes.mic_read(&mut block[..count]).await {
                    Ok(0) => {
                        rec.drained = true;
                        self.stop_mic(&mut rec);
                        count
                    }
                    Ok(k) => k.min(count),
                    Err(e) => {
                        rec.failed = Some(e);
                        self.stop_mic(&mut rec);
                        self.put(fh, Handle::Rec(rec));
                        return Err(e);
                    }
                }
            };
            for s in &block[..got] {
                let [lo, hi] = s.to_le_bytes();
                buf[n] = lo;
                n += 1;
                if n < want {
                    buf[n] = hi;
                    n += 1;
                } else {
                    rec.carry = Some(hi);
                    break;
                }
            }
        }
        rec.pos += n as u32;
        if rec.pos + rec.carry.is_some() as u32 >= rec.total {
            // Every sample has been captured: free the microphone now.
            self.stop_mic(&mut rec);
        }
        self.put(fh, Handle::Rec(rec));
        Ok(n)
    }

    async fn write_speaker(&self, fh: Fh, mut st: Spk, buf: &[u8]) -> Result<usize> {
        if let Some(e) = st.failed {
            return Err(e);
        }
        let mut block = [0i16; AUDIO_BLOCK];
        let mut off = 0;
        let res = loop {
            if off == buf.len() {
                break Ok(());
            }
            let step = match st.parser.push(&buf[off..], &mut block) {
                Ok(s) => s,
                Err(e) => break Err(e),
            };
            if step.consumed == 0 && step.samples == 0 {
                break Err(Error::Io);
            }
            off += step.consumed;
            if !st.started {
                if let Some(rate) = st.parser.rate() {
                    if let Err(e) = self.nodes.speaker_start(rate) {
                        break Err(e);
                    }
                    st.started = true;
                }
            }
            // Keep the table up to date across the await: `release` must
            // know that the speaker has been started.
            self.put(fh, Handle::Speaker(st));
            if step.samples > 0 {
                if let Err(e) = self.nodes.speaker_write(&block[..step.samples]).await {
                    break Err(e);
                }
            }
        };
        if let Err(e) = res {
            if st.started {
                st.started = false;
                self.nodes.speaker_abort();
            }
            st.failed = Some(e);
        }
        self.put(fh, Handle::Speaker(st));
        res.map(|()| buf.len())
    }

    async fn close_speaker(&self, mut st: Spk) -> Result<()> {
        let mut guard = SpeakerGuard {
            fs: self,
            abort: st.started,
        };
        if st.failed.is_some() {
            // The error has been reported by `write`.
            return Ok(());
        }
        let mut block = [0i16; 2];
        let n = st.parser.finish(&mut block)?;
        if n > 0 {
            if !guard.abort {
                let rate = st.parser.rate().unwrap_or(self.cfg.raw_pcm_rate);
                self.nodes.speaker_start(rate)?;
                guard.abort = true;
            }
            self.nodes.speaker_write(&block[..n]).await?;
        }
        if guard.abort {
            self.nodes.speaker_finish().await?;
            guard.abort = false;
        }
        Ok(())
    }

    /// Next key press of a `/dev/keys` line.
    fn next_key(&self, line: &[u8], pos: &mut usize) -> Option<Result<InputEvent>> {
        let tok = next_token(line, pos)?;
        let Some(key) = parse_key(tok) else {
            return Some(Err(Error::Invalid));
        };
        let after_key = *pos;
        let ms = match next_token(line, pos).and_then(parse_u32) {
            Some(ms) => ms,
            None => {
                *pos = after_key;
                self.cfg.key_ms
            }
        };
        if ms > self.cfg.max_input_ms {
            return Some(Err(Error::Invalid));
        }
        Some(Ok(InputEvent::Key { key, ms }))
    }

    fn parse_touch(&self, line: &[u8]) -> Result<Option<InputEvent>> {
        let mut v = [0u32; 5];
        let mut n = 0;
        let mut pos = 0;
        while let Some(tok) = next_token(line, &mut pos) {
            if n == v.len() {
                return Err(Error::Invalid);
            }
            v[n] = parse_u32(tok).ok_or(Error::Invalid)?;
            n += 1;
        }
        let (w, h) = self.nodes.screen_size();
        let point = |x: u32, y: u32| {
            if x < w as u32 && y < h as u32 {
                Ok((x as u16, y as u16))
            } else {
                Err(Error::Invalid)
            }
        };
        let duration = |given: bool, ms: u32, default: u32| {
            let ms = if given { ms } else { default };
            if ms > self.cfg.max_input_ms {
                Err(Error::Invalid)
            } else {
                Ok(ms)
            }
        };
        match n {
            0 => Ok(None),
            2 | 3 => {
                let (x, y) = point(v[0], v[1])?;
                let ms = duration(n == 3, v[2], self.cfg.tap_ms)?;
                Ok(Some(InputEvent::Tap { x, y, ms }))
            }
            4 | 5 => {
                let (x1, y1) = point(v[0], v[1])?;
                let (x2, y2) = point(v[2], v[3])?;
                let ms = duration(n == 5, v[4], self.cfg.swipe_ms)?;
                Ok(Some(InputEvent::Swipe { x1, y1, x2, y2, ms }))
            }
            _ => Err(Error::Invalid),
        }
    }

    /// Run one complete line written to a text node.
    async fn exec_line(&self, kind: Kind, line: &[u8]) -> Result<()> {
        match kind {
            Kind::Touch => match self.parse_touch(line)? {
                Some(ev) => self.nodes.input(ev).await,
                None => Ok(()),
            },
            Kind::Keys => {
                // Validate the whole line, then press.
                let mut pos = 0;
                while let Some(ev) = self.next_key(line, &mut pos) {
                    ev?;
                }
                let mut pos = 0;
                while let Some(ev) = self.next_key(line, &mut pos) {
                    self.nodes.input(ev?).await?;
                }
                Ok(())
            }
            Kind::Backlight | Kind::Mic => {
                let mut pos = 0;
                let Some(tok) = next_token(line, &mut pos) else {
                    return Ok(());
                };
                if next_token(line, &mut pos).is_some() {
                    return Err(Error::Invalid);
                }
                if kind == Kind::Mic {
                    let tok = tok.strip_suffix(b"s").unwrap_or(tok);
                    match parse_seconds_ms(tok) {
                        Some(ms) if ms > 0 => {
                            self.next_rec_ms.set(Some(ms.min(self.cfg.mic_max_ms)));
                            Ok(())
                        }
                        _ => Err(Error::Invalid),
                    }
                } else {
                    let tok = tok.strip_suffix(b"%").unwrap_or(tok);
                    match parse_u32(tok) {
                        Some(v) if v <= 100 => self.nodes.set_backlight(v as u8).await,
                        _ => Err(Error::Invalid),
                    }
                }
            }
            _ => Ok(()),
        }
    }

    async fn write_text(&self, fh: Fh, mut st: TextIo, buf: &[u8]) -> Result<usize> {
        for &b in buf {
            if b == b'\n' {
                let line = st.line;
                let len = st.len as usize;
                st.len = 0;
                // The line is consumed whatever happens next.
                self.put(fh, Handle::Text(st));
                self.exec_line(st.kind, &line[..len]).await?;
            } else if (st.len as usize) < LINE_MAX {
                st.line[st.len as usize] = b;
                st.len += 1;
            } else {
                st.len = 0;
                self.put(fh, Handle::Text(st));
                return Err(Error::Invalid);
            }
        }
        self.put(fh, Handle::Text(st));
        Ok(buf.len())
    }

    /// Synchronous part of giving up a handle; returns what `close` still
    /// has to finish asynchronously.
    fn dispose(&self, h: Handle, closing: bool) -> Option<Handle> {
        match h {
            Handle::Screen { .. } | Handle::Png(_) => self.nodes.screen_thaw(),
            Handle::Rec(mut rec) => self.stop_mic(&mut rec),
            Handle::Speaker(st) => {
                if closing {
                    return Some(Handle::Speaker(st));
                }
                if st.started {
                    self.nodes.speaker_abort();
                }
                self.speaker_busy.set(false);
            }
            Handle::Text(st) if closing && st.writable && st.len > 0 => {
                return Some(Handle::Text(st));
            }
            _ => {}
        }
        None
    }
}

#[async_trait(?Send)]
impl FileSystem for DevFs {
    fn fs_name(&self) -> &'static str {
        "devfs"
    }

    async fn open(&self, path: &str, flags: OpenFlags) -> Result<Fh> {
        let Some((kind, access)) = Self::lookup(path)? else {
            return Err(Error::IsDir);
        };
        if flags.contains(OpenFlags::CREATE) && flags.contains(OpenFlags::EXCL) {
            return Err(Error::Exists);
        }
        let (readable, writable) = (flags.readable(), flags.writable());
        if (writable && access == Access::Read) || (readable && access == Access::Write) {
            return Err(Error::PermissionDenied);
        }
        let simple = Handle::Simple {
            kind,
            readable,
            writable,
        };
        if !readable && !writable {
            // E.g. `touch`: a handle that does nothing.
            return self.insert(simple);
        }
        let text = TextIo {
            kind,
            readable,
            writable,
            line: [0; LINE_MAX],
            len: 0,
            snap: [0; 5],
            snap_len: 0,
            rpos: 0,
        };
        match kind {
            Kind::ScreenBmp | Kind::ScreenRaw | Kind::ScreenPng => {
                let (w, h) = self.nodes.screen_size();
                if w == 0 || h == 0 {
                    return Err(Error::Unsupported);
                }
                let handle = if kind == Kind::ScreenPng {
                    Handle::Png(Box::new(PngEncoder::new(w, h)?))
                } else {
                    Handle::Screen { kind, w, h, pos: 0 }
                };
                self.nodes.screen_freeze();
                let res = self.insert(handle);
                if res.is_err() {
                    self.nodes.screen_thaw();
                }
                res
            }
            Kind::Mic if readable && writable => Err(Error::PermissionDenied),
            Kind::Mic if writable => self.insert(Handle::Text(text)),
            Kind::Mic => {
                if self.mic_busy.get() {
                    return Err(Error::Busy);
                }
                let ms = self.next_recording_ms();
                let rate = self.nodes.mic_start()?;
                let samples = (rate as u64 * ms as u64 / 1000).min(i32::MAX as u64 / 2) as u32;
                let rec = Rec {
                    rate,
                    total: WAV_HEADER_LEN as u32 + samples * 2,
                    pos: 0,
                    carry: None,
                    drained: false,
                    active: true,
                    failed: None,
                };
                match self.insert(Handle::Rec(rec)) {
                    Ok(fh) => {
                        self.mic_busy.set(true);
                        // The written duration applies to one recording.
                        self.next_rec_ms.set(None);
                        Ok(fh)
                    }
                    Err(e) => {
                        self.nodes.mic_stop();
                        Err(e)
                    }
                }
            }
            Kind::Speaker => {
                if self.speaker_busy.get() {
                    return Err(Error::Busy);
                }
                let fh = self.insert(Handle::Speaker(Spk {
                    parser: WavParser::new(self.cfg.raw_pcm_rate),
                    started: false,
                    failed: None,
                }))?;
                self.speaker_busy.set(true);
                Ok(fh)
            }
            Kind::Touch | Kind::Keys => self.insert(Handle::Text(text)),
            Kind::Backlight => {
                let mut text = text;
                if readable {
                    let v = self.nodes.backlight()?.min(100);
                    let mut n = 0;
                    for (div, always) in [(100, false), (10, false), (1, true)] {
                        if v >= div || always {
                            text.snap[n] = b'0' + (v / div) % 10;
                            n += 1;
                        }
                    }
                    text.snap[n] = b'\n';
                    text.snap_len = n as u8 + 1;
                }
                self.insert(Handle::Text(text))
            }
            Kind::Null | Kind::Zero | Kind::Random => self.insert(simple),
        }
    }

    async fn read(&self, fh: Fh, buf: &mut [u8]) -> Result<usize> {
        let rec = {
            let mut g = self.handles.borrow_mut();
            match g.get_mut(fh)? {
                Handle::Dir { .. } => return Err(Error::IsDir),
                Handle::Screen { kind, w, h, pos } => {
                    let n = self.read_screen(*kind, *w, *h, *pos, buf);
                    *pos += n as u64;
                    return Ok(n);
                }
                Handle::Png(enc) => {
                    let nodes = &self.nodes;
                    return Ok(enc.read(&mut |y, px| nodes.screen_read(0, y, px), buf));
                }
                Handle::Rec(rec) => *rec,
                Handle::Text(t) => {
                    if !t.readable {
                        return Err(Error::BadHandle);
                    }
                    let at = t.rpos as usize;
                    let n = buf.len().min(t.snap_len as usize - at);
                    buf[..n].copy_from_slice(&t.snap[at..at + n]);
                    t.rpos += n as u8;
                    return Ok(n);
                }
                Handle::Speaker(_) => return Err(Error::BadHandle),
                Handle::Simple { kind, readable, .. } => {
                    if !*readable {
                        return Err(Error::BadHandle);
                    }
                    return match *kind {
                        Kind::Zero => {
                            buf.fill(0);
                            Ok(buf.len())
                        }
                        Kind::Random => self.nodes.fill_random(buf).map(|()| buf.len()),
                        _ => Ok(0),
                    };
                }
            }
        };
        if buf.is_empty() {
            return Ok(0);
        }
        // Boxed: the sample block should not make the future of every
        // `read` call (e.g. of a screenshot) that large.
        Box::pin(self.read_mic(fh, rec, buf)).await
    }

    async fn write(&self, fh: Fh, buf: &[u8]) -> Result<usize> {
        enum Job {
            Text(TextIo),
            Speaker(Spk),
        }
        let job = match self.handles.borrow().get(fh)? {
            Handle::Text(t) if t.writable => Job::Text(*t),
            Handle::Speaker(s) => Job::Speaker(*s),
            Handle::Simple { writable: true, .. } => return Ok(buf.len()),
            _ => return Err(Error::BadHandle),
        };
        match job {
            Job::Text(t) => self.write_text(fh, t, buf).await,
            Job::Speaker(s) => self.write_speaker(fh, s, buf).await,
        }
    }

    async fn seek(&self, fh: Fh, pos: SeekFrom) -> Result<u64> {
        let mut g = self.handles.borrow_mut();
        match g.get_mut(fh)? {
            Handle::Dir { .. } => Err(Error::IsDir),
            Handle::Screen {
                kind,
                w,
                h,
                pos: cur,
            } => {
                *cur = seek_to(*cur, screen_bytes(*kind, *w, *h), pos)?;
                Ok(*cur)
            }
            Handle::Png(enc) => seek_stream(enc.position(), pos),
            Handle::Rec(rec) => seek_stream(rec.pos as u64, pos),
            Handle::Text(t) if t.readable => {
                let new = seek_to(t.rpos as u64, t.snap_len as u64, pos)?;
                t.rpos = new.min(t.snap_len as u64) as u8;
                Ok(t.rpos as u64)
            }
            _ => Ok(0),
        }
    }

    async fn truncate(&self, fh: Fh, _len: u64) -> Result<()> {
        match self.handles.borrow().get(fh)? {
            Handle::Text(TextIo { writable: true, .. })
            | Handle::Speaker(_)
            | Handle::Simple { writable: true, .. } => Ok(()),
            _ => Err(Error::BadHandle),
        }
    }

    async fn sync(&self, fh: Fh) -> Result<()> {
        self.handles.borrow().get(fh).map(|_| ())
    }

    async fn fstat(&self, fh: Fh) -> Result<Metadata> {
        let g = self.handles.borrow();
        Ok(match g.get(fh)? {
            Handle::Dir { .. } => DIR_META,
            Handle::Screen { kind, .. } => self.kind_meta(*kind),
            Handle::Png(_) => self.kind_meta(Kind::ScreenPng),
            Handle::Rec(rec) => Metadata {
                size: rec.total as u64,
                ..self.kind_meta(Kind::Mic)
            },
            Handle::Text(t) => self.kind_meta(t.kind),
            Handle::Speaker(_) => self.kind_meta(Kind::Speaker),
            Handle::Simple { kind, .. } => self.kind_meta(*kind),
        })
    }

    async fn close(&self, fh: Fh) -> Result<()> {
        let h = self.handles.borrow_mut().remove(fh)?;
        match self.dispose(h, true) {
            Some(Handle::Speaker(st)) => self.close_speaker(st).await,
            Some(Handle::Text(st)) => self.exec_line(st.kind, &st.line[..st.len as usize]).await,
            _ => Ok(()),
        }
    }

    fn release(&self, fh: Fh) {
        let removed = self.handles.borrow_mut().remove(fh);
        if let Ok(h) = removed {
            self.dispose(h, false);
        }
    }

    async fn stat(&self, path: &str) -> Result<Metadata> {
        match Self::lookup(path)? {
            None => Ok(DIR_META),
            Some((kind, access)) => Ok(self.meta(kind, access)),
        }
    }

    async fn opendir(&self, path: &str) -> Result<Fh> {
        match Self::lookup(path)? {
            None => self.insert(Handle::Dir { next: 0 }),
            Some(_) => Err(Error::NotDir),
        }
    }

    async fn readdir(&self, fh: Fh) -> Result<Option<DirEntry>> {
        let mut g = self.handles.borrow_mut();
        match g.get_mut(fh)? {
            Handle::Dir { next } => {
                let Some(&(name, kind, access)) = NODES.get(*next) else {
                    return Ok(None);
                };
                *next += 1;
                Ok(Some(DirEntry {
                    name: name.to_string(),
                    meta: self.meta(kind, access),
                }))
            }
            _ => Err(Error::NotDir),
        }
    }

    async fn mkdir(&self, _path: &str) -> Result<()> {
        Err(Error::PermissionDenied)
    }

    async fn remove(&self, _path: &str) -> Result<()> {
        Err(Error::PermissionDenied)
    }

    async fn rename(&self, _from: &str, _to: &str) -> Result<()> {
        Err(Error::PermissionDenied)
    }

    async fn statvfs(&self) -> Result<FsStats> {
        Ok(STATS)
    }
}

enum ProcHandle {
    Dir { next: usize },
    Text { data: String, pos: usize },
}

const PROC_META: Metadata = Metadata {
    kind: FileType::Device,
    size: 0,
    mtime: 0,
    readonly: true,
};

/// The `/proc` filesystem. See the module docs.
pub struct ProcFs {
    nodes: Rc<dyn DeviceNodes>,
    handles: RefCell<HandleTable<ProcHandle>>,
}

impl ProcFs {
    pub fn new(nodes: Rc<dyn DeviceNodes>) -> ProcFs {
        ProcFs {
            nodes,
            handles: RefCell::new(HandleTable::new(MAX_HANDLES)),
        }
    }

    /// Number of open handles (for leak checks in tests).
    pub fn open_handles(&self) -> usize {
        self.handles.borrow().len()
    }

    /// The node name of `path`, or `None` for the root.
    fn lookup<'a>(&self, path: &'a str) -> Result<Option<&'a str>> {
        let (name, deeper) = top_level(path);
        let Some(name) = name else {
            return Ok(None);
        };
        if !self.nodes.proc_nodes().contains(&name) {
            Err(Error::NotFound)
        } else if deeper {
            Err(Error::NotDir)
        } else {
            Ok(Some(name))
        }
    }
}

#[async_trait(?Send)]
impl FileSystem for ProcFs {
    fn fs_name(&self) -> &'static str {
        "proc"
    }

    async fn open(&self, path: &str, flags: OpenFlags) -> Result<Fh> {
        let Some(name) = self.lookup(path)? else {
            return Err(Error::IsDir);
        };
        if flags.contains(OpenFlags::CREATE) && flags.contains(OpenFlags::EXCL) {
            return Err(Error::Exists);
        }
        if flags.writable() {
            return Err(Error::PermissionDenied);
        }
        let mut data = String::new();
        if flags.readable() && !self.nodes.proc_read(name, &mut data) {
            return Err(Error::Unsupported);
        }
        self.handles
            .borrow_mut()
            .insert(ProcHandle::Text { data, pos: 0 })
    }

    async fn read(&self, fh: Fh, buf: &mut [u8]) -> Result<usize> {
        match self.handles.borrow_mut().get_mut(fh)? {
            ProcHandle::Dir { .. } => Err(Error::IsDir),
            ProcHandle::Text { data, pos } => {
                let bytes = data.as_bytes();
                let start = (*pos).min(bytes.len());
                let n = buf.len().min(bytes.len() - start);
                buf[..n].copy_from_slice(&bytes[start..start + n]);
                *pos = start + n;
                Ok(n)
            }
        }
    }

    async fn write(&self, fh: Fh, _buf: &[u8]) -> Result<usize> {
        self.handles.borrow().get(fh)?;
        Err(Error::BadHandle)
    }

    async fn seek(&self, fh: Fh, pos: SeekFrom) -> Result<u64> {
        match self.handles.borrow_mut().get_mut(fh)? {
            ProcHandle::Dir { .. } => Err(Error::IsDir),
            ProcHandle::Text { data, pos: cur } => {
                let new = seek_to(*cur as u64, data.len() as u64, pos)?;
                *cur = new.min(data.len() as u64) as usize;
                Ok(new)
            }
        }
    }

    async fn truncate(&self, fh: Fh, _len: u64) -> Result<()> {
        self.handles.borrow().get(fh)?;
        Err(Error::BadHandle)
    }

    async fn sync(&self, fh: Fh) -> Result<()> {
        self.handles.borrow().get(fh).map(|_| ())
    }

    async fn fstat(&self, fh: Fh) -> Result<Metadata> {
        match self.handles.borrow().get(fh)? {
            ProcHandle::Dir { .. } => Ok(DIR_META),
            ProcHandle::Text { data, .. } => Ok(Metadata {
                size: data.len() as u64,
                ..PROC_META
            }),
        }
    }

    async fn close(&self, fh: Fh) -> Result<()> {
        self.handles.borrow_mut().remove(fh).map(|_| ())
    }

    fn release(&self, fh: Fh) {
        let _ = self.handles.borrow_mut().remove(fh);
    }

    async fn stat(&self, path: &str) -> Result<Metadata> {
        match self.lookup(path)? {
            None => Ok(DIR_META),
            Some(_) => Ok(PROC_META),
        }
    }

    async fn opendir(&self, path: &str) -> Result<Fh> {
        match self.lookup(path)? {
            None => self
                .handles
                .borrow_mut()
                .insert(ProcHandle::Dir { next: 0 }),
            Some(_) => Err(Error::NotDir),
        }
    }

    async fn readdir(&self, fh: Fh) -> Result<Option<DirEntry>> {
        match self.handles.borrow_mut().get_mut(fh)? {
            ProcHandle::Dir { next } => {
                let Some(name) = self.nodes.proc_nodes().get(*next) else {
                    return Ok(None);
                };
                *next += 1;
                Ok(Some(DirEntry {
                    name: name.to_string(),
                    meta: PROC_META,
                }))
            }
            ProcHandle::Text { .. } => Err(Error::NotDir),
        }
    }

    async fn mkdir(&self, _path: &str) -> Result<()> {
        Err(Error::PermissionDenied)
    }

    async fn remove(&self, _path: &str) -> Result<()> {
        Err(Error::PermissionDenied)
    }

    async fn rename(&self, _from: &str, _to: &str) -> Result<()> {
        Err(Error::PermissionDenied)
    }

    async fn statvfs(&self) -> Result<FsStats> {
        Ok(STATS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_parsing() {
        let line = b"  12,34\t 5 \r";
        let mut pos = 0;
        assert_eq!(next_token(line, &mut pos), Some(&b"12"[..]));
        assert_eq!(next_token(line, &mut pos), Some(&b"34"[..]));
        assert_eq!(next_token(line, &mut pos), Some(&b"5"[..]));
        assert_eq!(next_token(line, &mut pos), None);
        assert_eq!(parse_u32(b"0"), Some(0));
        assert_eq!(parse_u32(b"4294967295"), Some(u32::MAX));
        assert_eq!(parse_u32(b"4294967296"), None);
        assert_eq!(parse_u32(b""), None);
        assert_eq!(parse_u32(b"-1"), None);
        assert_eq!(parse_u32(b"1x"), None);
        assert_eq!(parse_seconds_ms(b"3"), Some(3000));
        assert_eq!(parse_seconds_ms(b"2.5"), Some(2500));
        assert_eq!(parse_seconds_ms(b".25"), Some(250));
        assert_eq!(parse_seconds_ms(b"1."), Some(1000));
        assert_eq!(parse_seconds_ms(b"0.0019"), Some(1));
        assert_eq!(parse_seconds_ms(b"."), None);
        assert_eq!(parse_seconds_ms(b"1.2.3"), None);
        assert_eq!(parse_seconds_ms(b"abc"), None);
        assert_eq!(parse_seconds_ms(b"4294968"), None);
        assert_eq!(parse_key(b"a"), Some(Key::A));
        assert_eq!(parse_key(b"C"), Some(Key::C));
        assert_eq!(parse_key(b"d"), None);
        assert_eq!(parse_key(b"ab"), None);
    }

    #[test]
    fn bmp_geometry() {
        assert_eq!(bmp_stride(320), 960);
        assert_eq!(bmp_stride(1), 4);
        assert_eq!(bmp_stride(5), 16);
        assert_eq!(screen_bytes(Kind::ScreenBmp, 320, 240), 54 + 230_400);
        assert_eq!(screen_bytes(Kind::ScreenRaw, 320, 240), 153_600);
        let h = bmp_header(320, 240);
        assert_eq!(&h[..2], b"BM");
        assert_eq!(u32::from_le_bytes(h[2..6].try_into().unwrap()), 230_454);
        // Huge screens do not overflow the 32-bit header fields.
        let h = bmp_header(u16::MAX, u16::MAX);
        assert_eq!(u32::from_le_bytes(h[2..6].try_into().unwrap()), u32::MAX);
    }

    #[test]
    fn handle_state_is_small() {
        // A slot of the handle table; everything bigger is boxed (the PNG
        // encoder) or lives in the firmware.
        std::println!(
            "devfs handle slot: {} bytes, wav parser: {} bytes, png encoder: {} bytes",
            core::mem::size_of::<(u16, Option<Handle>)>(),
            core::mem::size_of::<WavParser>(),
            core::mem::size_of::<PngEncoder>()
        );
        assert!(core::mem::size_of::<(u16, Option<Handle>)>() <= 96);
    }

    #[test]
    fn seek_rules() {
        assert_eq!(seek_to(5, 10, SeekFrom::End(-3)), Ok(7));
        assert_eq!(seek_to(5, 10, SeekFrom::Current(-6)), Err(Error::Invalid));
        assert_eq!(seek_stream(5, SeekFrom::Start(5)), Ok(5));
        assert_eq!(seek_stream(0, SeekFrom::Start(0)), Ok(0));
        assert_eq!(seek_stream(5, SeekFrom::Current(0)), Ok(5));
        assert_eq!(seek_stream(5, SeekFrom::Start(0)), Err(Error::Unsupported));
        assert_eq!(seek_stream(5, SeekFrom::End(0)), Err(Error::Unsupported));
    }
}
