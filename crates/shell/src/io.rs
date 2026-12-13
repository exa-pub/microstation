//! Byte streams of the shell: pipes with small bounded buffers, the output
//! channel towards the caller's sink, files, captures, and a line reader.
//!
//! Everything is single-threaded and cooperative; a stream operation is an
//! await point (and yields to the executor regularly), which is what makes
//! cancellation and timeouts work for commands that never block.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::future::poll_fn;
use core::sync::atomic::{AtomicU32, Ordering};
use core::task::{Poll, Waker};

use async_trait::async_trait;

use vfs::{self, File};

/// Error of a stream operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    /// The reader of a pipe went away (the shell's SIGPIPE).
    BrokenPipe,
    Fs(vfs::Error),
}

impl From<vfs::Error> for IoError {
    fn from(e: vfs::Error) -> IoError {
        IoError::Fs(e)
    }
}

impl core::fmt::Display for IoError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            IoError::BrokenPipe => f.write_str("Broken pipe"),
            IoError::Fs(e) => e.fmt(f),
        }
    }
}

pub type IoResult<T> = Result<T, IoError>;

/// A source of bytes handed to the embedder (`ShellEnv`, external commands).
#[async_trait(?Send)]
pub trait ByteSource {
    /// Read up to `buf.len()` bytes; 0 = end of input.
    async fn read(&mut self, buf: &mut [u8]) -> IoResult<usize>;
}

/// A sink of bytes handed to the embedder (`ShellEnv`, external commands).
#[async_trait(?Send)]
pub trait ByteSink {
    async fn write_all(&mut self, data: &[u8]) -> IoResult<()>;
}

static COOP: AtomicU32 = AtomicU32::new(0);

/// Yield to the executor every few calls, so that loops over streams that
/// never block (RAM files, `/dev/zero`) stay cancellable and fair.
pub async fn coop() {
    if COOP.fetch_add(1, Ordering::Relaxed) % 8 == 7 {
        embassy_futures::yield_now().await;
    }
}

fn wake_all(list: &mut Vec<Waker>) {
    for w in list.drain(..) {
        w.wake();
    }
}

fn register(list: &mut Vec<Waker>, w: &Waker) {
    if !list.iter().any(|x| x.will_wake(w)) {
        list.push(w.clone());
    }
}

struct PipeState {
    buf: VecDeque<u8>,
    cap: usize,
    readers: usize,
    writers: usize,
    read_wakers: Vec<Waker>,
    write_wakers: Vec<Waker>,
}

/// Read end of a pipe; end-of-file once all writers are dropped.
pub struct PipeReader(Rc<RefCell<PipeState>>);
/// Write end of a pipe; `BrokenPipe` once all readers are dropped.
pub struct PipeWriter(Rc<RefCell<PipeState>>);

/// Create a pipe that buffers at most `cap` bytes.
pub fn pipe(cap: usize) -> (PipeReader, PipeWriter) {
    let st = Rc::new(RefCell::new(PipeState {
        buf: VecDeque::new(),
        cap: cap.max(1),
        readers: 1,
        writers: 1,
        read_wakers: Vec::new(),
        write_wakers: Vec::new(),
    }));
    (PipeReader(st.clone()), PipeWriter(st))
}

impl Drop for PipeReader {
    fn drop(&mut self) {
        let mut s = self.0.borrow_mut();
        s.readers -= 1;
        if s.readers == 0 {
            s.buf.clear();
            s.buf.shrink_to_fit();
        }
        wake_all(&mut s.write_wakers);
    }
}

impl Drop for PipeWriter {
    fn drop(&mut self) {
        let mut s = self.0.borrow_mut();
        s.writers -= 1;
        wake_all(&mut s.read_wakers);
    }
}

impl PipeReader {
    pub async fn read(&self, buf: &mut [u8]) -> IoResult<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        poll_fn(|cx| {
            let mut s = self.0.borrow_mut();
            if !s.buf.is_empty() {
                let n = buf.len().min(s.buf.len());
                for (i, b) in s.buf.drain(..n).enumerate() {
                    buf[i] = b;
                }
                wake_all(&mut s.write_wakers);
                Poll::Ready(Ok(n))
            } else if s.writers == 0 {
                Poll::Ready(Ok(0))
            } else {
                register(&mut s.read_wakers, cx.waker());
                Poll::Pending
            }
        })
        .await
    }
}

impl PipeWriter {
    pub async fn write_all(&self, data: &[u8]) -> IoResult<()> {
        let mut data = data;
        poll_fn(|cx| {
            let mut s = self.0.borrow_mut();
            if s.readers == 0 {
                return Poll::Ready(Err(IoError::BrokenPipe));
            }
            let room = s.cap.saturating_sub(s.buf.len());
            if room > 0 {
                let n = room.min(data.len());
                s.buf.extend(&data[..n]);
                data = &data[n..];
                wake_all(&mut s.read_wakers);
            }
            if data.is_empty() {
                Poll::Ready(Ok(()))
            } else {
                register(&mut s.write_wakers, cx.waker());
                Poll::Pending
            }
        })
        .await
    }
}

enum ChanMode {
    /// Chunks wait in the buffer for the foreground `exec` to forward them.
    Queue,
    /// The command was moved to the background: output goes to its log file.
    File(Rc<File>, usize),
    Discard,
}

struct ChanState {
    buf: Vec<u8>,
    is_err: bool,
    cap: usize,
    mode: ChanMode,
    reader: Option<Waker>,
    writers: Vec<Waker>,
}

/// The channel between a running command and whoever consumes its
/// stdout/stderr. One buffer holds bytes of one stream at a time, so the
/// relative order of stdout and stderr chunks is preserved exactly.
pub struct OutChan {
    st: RefCell<ChanState>,
}

enum WriteStep {
    Done,
    ToFile(Rc<File>, usize),
}

impl OutChan {
    pub fn new(cap: usize) -> OutChan {
        OutChan {
            st: RefCell::new(ChanState {
                buf: Vec::new(),
                is_err: false,
                cap: cap.max(16),
                mode: ChanMode::Queue,
                reader: None,
                writers: Vec::new(),
            }),
        }
    }

    pub async fn write(&self, is_err: bool, data: &[u8]) -> IoResult<()> {
        let mut data = data;
        let step = poll_fn(|cx| {
            let mut s = self.st.borrow_mut();
            match &s.mode {
                ChanMode::Discard => Poll::Ready(WriteStep::Done),
                ChanMode::File(f, left) => Poll::Ready(WriteStep::ToFile(f.clone(), *left)),
                ChanMode::Queue => {
                    if s.buf.is_empty() {
                        s.is_err = is_err;
                    }
                    if s.is_err == is_err && s.buf.len() < s.cap {
                        let n = (s.cap - s.buf.len()).min(data.len());
                        s.buf.extend_from_slice(&data[..n]);
                        data = &data[n..];
                        if let Some(w) = s.reader.take() {
                            w.wake();
                        }
                    }
                    if data.is_empty() {
                        Poll::Ready(WriteStep::Done)
                    } else {
                        register(&mut s.writers, cx.waker());
                        Poll::Pending
                    }
                }
            }
        })
        .await;
        if let WriteStep::ToFile(f, left) = step {
            let n = data.len().min(left);
            if n > 0 {
                {
                    let mut s = self.st.borrow_mut();
                    if let ChanMode::File(_, l) = &mut s.mode {
                        *l = l.saturating_sub(n);
                    }
                }
                // A full log must not kill the job: ignore write errors.
                let _ = f.write_all(&data[..n]).await;
            }
        }
        Ok(())
    }

    /// Take the buffered chunk, if any: `(is_stderr)` and the bytes in `out`.
    pub fn try_take(&self, out: &mut Vec<u8>) -> Option<bool> {
        let mut s = self.st.borrow_mut();
        if s.buf.is_empty() {
            return None;
        }
        out.clear();
        core::mem::swap(&mut s.buf, out);
        wake_all(&mut s.writers);
        Some(s.is_err)
    }

    /// Register the waker to notify when a chunk arrives.
    pub fn set_reader(&self, w: &Waker) {
        self.st.borrow_mut().reader = Some(w.clone());
    }

    /// Wait for the next chunk.
    pub async fn take(&self, out: &mut Vec<u8>) -> bool {
        poll_fn(|cx| match self.try_take(out) {
            Some(e) => Poll::Ready(e),
            None => {
                self.st.borrow_mut().reader = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }

    /// Send everything written from now on to `file` (at most `limit` bytes).
    /// A chunk still in the buffer stays there for `try_take`.
    pub fn redirect_to_file(&self, file: Rc<File>, limit: usize) {
        let mut s = self.st.borrow_mut();
        s.mode = ChanMode::File(file, limit);
        wake_all(&mut s.writers);
    }

    /// Drop everything written from now on.
    pub fn discard(&self) {
        let mut s = self.st.borrow_mut();
        s.mode = ChanMode::Discard;
        wake_all(&mut s.writers);
    }
}

/// An in-memory capture with a size limit (command substitution).
pub struct Capture {
    pub data: RefCell<Vec<u8>>,
    pub limit: usize,
    pub overflow: Cell<bool>,
}

/// An in-memory input (here-documents, `exec` stdin).
pub struct BytesSrc {
    pub data: Vec<u8>,
    pub pos: Cell<usize>,
}

/// What a file descriptor of a command points at. Cheap to clone.
#[derive(Clone)]
pub enum Stream {
    Null,
    Out(Rc<OutChan>, bool),
    PipeR(Rc<PipeReader>),
    PipeW(Rc<PipeWriter>),
    File(Rc<File>),
    Capture(Rc<Capture>),
    Bytes(Rc<BytesSrc>),
}

impl Stream {
    pub fn bytes(data: Vec<u8>) -> Stream {
        Stream::Bytes(Rc::new(BytesSrc {
            data,
            pos: Cell::new(0),
        }))
    }

    pub fn capture(limit: usize) -> (Stream, Rc<Capture>) {
        let c = Rc::new(Capture {
            data: RefCell::new(Vec::new()),
            limit,
            overflow: Cell::new(false),
        });
        (Stream::Capture(c.clone()), c)
    }

    /// Read up to `buf.len()` bytes; 0 = end of input.
    pub async fn read(&self, buf: &mut [u8]) -> IoResult<usize> {
        coop().await;
        match self {
            Stream::PipeR(p) => p.read(buf).await,
            Stream::File(f) => Ok(f.read(buf).await?),
            Stream::Bytes(b) => {
                let pos = b.pos.get();
                let n = buf.len().min(b.data.len() - pos);
                buf[..n].copy_from_slice(&b.data[pos..pos + n]);
                b.pos.set(pos + n);
                Ok(n)
            }
            Stream::Null | Stream::Out(..) | Stream::PipeW(_) | Stream::Capture(_) => Ok(0),
        }
    }

    pub async fn write_all(&self, data: &[u8]) -> IoResult<()> {
        if data.is_empty() {
            return Ok(());
        }
        coop().await;
        match self {
            Stream::Out(chan, is_err) => chan.write(*is_err, data).await,
            Stream::PipeW(p) => p.write_all(data).await,
            Stream::File(f) => Ok(f.write_all(data).await?),
            Stream::Capture(c) => {
                let mut d = c.data.borrow_mut();
                let room = c.limit.saturating_sub(d.len());
                if data.len() > room {
                    c.overflow.set(true);
                }
                d.extend_from_slice(&data[..data.len().min(room)]);
                Ok(())
            }
            Stream::Null | Stream::PipeR(_) | Stream::Bytes(_) => Ok(()),
        }
    }

    /// The open file behind this stream, if it is one.
    pub fn as_file(&self) -> Option<&Rc<File>> {
        match self {
            Stream::File(f) => Some(f),
            _ => None,
        }
    }

    /// Commit and close the underlying file if this is the last reference.
    pub async fn close(self) -> IoResult<()> {
        if let Stream::File(f) = self {
            if let Ok(file) = Rc::try_unwrap(f) {
                file.close().await?;
            }
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl ByteSource for Stream {
    async fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        Stream::read(self, buf).await
    }
}

#[async_trait(?Send)]
impl ByteSink for Stream {
    async fn write_all(&mut self, data: &[u8]) -> IoResult<()> {
        Stream::write_all(self, data).await
    }
}

/// The three standard streams of a command.
#[derive(Clone)]
pub struct Io {
    pub stdin: Stream,
    pub stdout: Stream,
    pub stderr: Stream,
}

/// Buffered line reader over a stream. Lines longer than `max_line` are
/// returned in pieces (documented deviation; keeps memory bounded).
pub struct LineReader {
    src: Stream,
    buf: Vec<u8>,
    start: usize,
    eof: bool,
    max_line: usize,
    /// Whether the line returned last ended with a newline.
    pub had_newline: bool,
}

impl LineReader {
    pub fn new(src: Stream, max_line: usize) -> LineReader {
        LineReader {
            src,
            buf: Vec::new(),
            start: 0,
            eof: false,
            max_line: max_line.max(64),
            had_newline: false,
        }
    }

    /// Read the next line into `line` (without the newline). Returns
    /// `false` at end of input.
    pub async fn read_line(&mut self, line: &mut Vec<u8>) -> IoResult<bool> {
        line.clear();
        loop {
            if let Some(i) = self.buf[self.start..].iter().position(|&b| b == b'\n') {
                // Grow exactly: doubling would overshoot for long lines.
                line.reserve_exact(i);
                line.extend_from_slice(&self.buf[self.start..self.start + i]);
                self.start += i + 1;
                self.had_newline = true;
                return Ok(true);
            }
            // No newline in the buffer: move the remainder into `line`.
            line.reserve_exact(self.buf.len() - self.start);
            line.extend_from_slice(&self.buf[self.start..]);
            self.buf.clear();
            self.start = 0;
            if self.eof || line.len() >= self.max_line {
                self.had_newline = false;
                return Ok(!line.is_empty());
            }
            self.buf.resize(512, 0);
            let n = self.src.read(&mut self.buf).await?;
            self.buf.truncate(n);
            if n == 0 {
                self.eof = true;
            }
        }
    }

    /// Bytes already read from the source but not yet returned.
    pub fn take_buffered(&mut self) -> Vec<u8> {
        let rest = self.buf[self.start..].to_vec();
        self.buf.clear();
        self.start = 0;
        rest
    }
}

/// Convert a stream of arbitrary bytes into valid UTF-8 text chunks that
/// never split a code point; invalid sequences become U+FFFD. Used by
/// protocol layers that must put output into JSON strings.
#[derive(Default)]
pub struct Utf8Chunker {
    carry: [u8; 4],
    carry_len: usize,
}

impl Utf8Chunker {
    pub const fn new() -> Utf8Chunker {
        Utf8Chunker {
            carry: [0; 4],
            carry_len: 0,
        }
    }

    /// Feed bytes; valid text is appended to `out`. An incomplete trailing
    /// sequence is kept for the next call.
    pub fn push(&mut self, mut data: &[u8], out: &mut alloc::string::String) {
        // Complete a sequence carried over from the previous chunk.
        while self.carry_len > 0 && !data.is_empty() {
            self.carry[self.carry_len] = data[0];
            self.carry_len += 1;
            data = &data[1..];
            match core::str::from_utf8(&self.carry[..self.carry_len]) {
                Ok(s) => {
                    out.push_str(s);
                    self.carry_len = 0;
                }
                Err(e) if e.error_len().is_some() => {
                    out.push(char::REPLACEMENT_CHARACTER);
                    // Re-scan the bytes after the invalid prefix.
                    let bad = e.error_len().unwrap_or(1).max(1);
                    let rest_len = self.carry_len - bad;
                    let mut rest = [0u8; 4];
                    rest[..rest_len].copy_from_slice(&self.carry[bad..self.carry_len]);
                    self.carry_len = 0;
                    let mut tmp = alloc::string::String::new();
                    self.push(&rest[..rest_len], &mut tmp);
                    out.push_str(&tmp);
                }
                Err(_) => {
                    if self.carry_len == 4 {
                        out.push(char::REPLACEMENT_CHARACTER);
                        self.carry_len = 0;
                    }
                }
            }
        }
        loop {
            match core::str::from_utf8(data) {
                Ok(s) => {
                    out.push_str(s);
                    return;
                }
                Err(e) => {
                    let (good, rest) = data.split_at(e.valid_up_to());
                    out.push_str(core::str::from_utf8(good).unwrap_or(""));
                    match e.error_len() {
                        Some(n) => {
                            out.push(char::REPLACEMENT_CHARACTER);
                            data = &rest[n..];
                        }
                        None => {
                            // Incomplete sequence at the end: carry it.
                            self.carry[..rest.len()].copy_from_slice(rest);
                            self.carry_len = rest.len();
                            return;
                        }
                    }
                }
            }
        }
    }

    /// End of stream: a dangling incomplete sequence becomes U+FFFD.
    pub fn finish(&mut self, out: &mut alloc::string::String) {
        if self.carry_len > 0 {
            out.push(char::REPLACEMENT_CHARACTER);
            self.carry_len = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;
    use futures_executor::block_on;

    #[test]
    fn pipe_eof_and_broken() {
        block_on(async {
            let (r, w) = pipe(4);
            let writer = async {
                w.write_all(b"hello world").await.unwrap();
                drop(w);
            };
            let reader = async {
                let mut got = Vec::new();
                let mut buf = [0u8; 3];
                loop {
                    let n = r.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    got.extend_from_slice(&buf[..n]);
                }
                got
            };
            let (_, got) = embassy_futures::join::join(writer, reader).await;
            assert_eq!(got, b"hello world");

            let (r, w) = pipe(4);
            drop(r);
            assert_eq!(w.write_all(b"x").await, Err(IoError::BrokenPipe));
        });
    }

    #[test]
    fn line_reader() {
        block_on(async {
            let mut lr = LineReader::new(Stream::bytes(b"a\n\nbcd\nlast".to_vec()), 1024);
            let mut line = Vec::new();
            let mut lines = Vec::new();
            while lr.read_line(&mut line).await.unwrap() {
                lines.push((String::from_utf8(line.clone()).unwrap(), lr.had_newline));
            }
            assert_eq!(
                lines,
                [
                    ("a".into(), true),
                    ("".into(), true),
                    ("bcd".into(), true),
                    ("last".into(), false)
                ]
            );
            let long = alloc::vec![b'x'; 5000];
            let mut lr = LineReader::new(Stream::bytes(long), 1000);
            let mut n = 0;
            while lr.read_line(&mut line).await.unwrap() {
                assert!(line.len() <= 1512);
                n += line.len();
            }
            assert_eq!(n, 5000);
        });
    }

    #[test]
    fn utf8_chunker() {
        let text = "héllo wörld ☃ 𝄞 end";
        let bytes = text.as_bytes();
        for split in 0..bytes.len() {
            let mut c = Utf8Chunker::new();
            let mut out = String::new();
            c.push(&bytes[..split], &mut out);
            c.push(&bytes[split..], &mut out);
            c.finish(&mut out);
            assert_eq!(out, text, "split at {split}");
        }
        let mut c = Utf8Chunker::new();
        let mut out = String::new();
        for b in bytes {
            c.push(&[*b], &mut out);
        }
        assert_eq!(out, text);
        let mut c = Utf8Chunker::new();
        let mut out = String::new();
        c.push(&[b'a', 0xff, b'b', 0xe2, 0x98], &mut out);
        c.push(b"c", &mut out);
        c.push(&[0xf0, 0x9d], &mut out);
        c.finish(&mut out);
        assert_eq!(out, "a\u{fffd}b\u{fffd}c\u{fffd}");
    }

    #[test]
    fn outchan_orders_streams() {
        block_on(async {
            let chan = OutChan::new(64);
            let w = async {
                chan.write(false, b"out1").await.unwrap();
                chan.write(true, b"err1").await.unwrap();
                chan.write(false, b"out2").await.unwrap();
                chan.discard();
            };
            let r = async {
                let mut got = Vec::new();
                let mut buf = Vec::new();
                for _ in 0..3 {
                    let e = chan.take(&mut buf).await;
                    got.push((e, buf.clone()));
                }
                got
            };
            let (_, got) = embassy_futures::join::join(w, r).await;
            assert_eq!(
                got,
                [
                    (false, b"out1".to_vec()),
                    (true, b"err1".to_vec()),
                    (false, b"out2".to_vec())
                ]
            );
        });
    }
}
