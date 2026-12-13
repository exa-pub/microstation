//! The send buffer: a byte ring over one allocation. What is written waits here until the peer
//! has acknowledged it (segments are copied out of it, retransmissions too).
use alloc::boxed::Box;

pub struct SendBuf {
    buf: Box<[u8]>,
    head: usize,
    len: usize,
}

impl SendBuf {
    pub fn new(buf: Box<[u8]>) -> Self {
        Self {
            buf,
            head: 0,
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn free(&self) -> usize {
        self.buf.len() - self.len
    }

    /// Append as much of `data` as fits; returns how much.
    pub fn push(&mut self, data: &[u8]) -> usize {
        let cap = self.buf.len();
        let n = data.len().min(cap - self.len);
        let mut done = 0;
        while done < n {
            let at = (self.head + self.len) % cap;
            let run = (n - done).min(cap - at);
            self.buf[at..at + run].copy_from_slice(&data[done..done + run]);
            self.len += run;
            done += run;
        }
        n
    }

    /// Forget the first `n` bytes (acknowledged).
    pub fn drop_front(&mut self, n: usize) {
        let n = n.min(self.len);
        if self.buf.is_empty() {
            return;
        }
        self.head = (self.head + n) % self.buf.len();
        self.len -= n;
        if self.len == 0 {
            self.head = 0;
        }
    }

    /// Copy `out.len()` bytes starting `offset` bytes into the buffer.
    pub fn copy_out(&self, offset: usize, out: &mut [u8]) {
        let cap = self.buf.len();
        debug_assert!(offset + out.len() <= self.len);
        let mut done = 0;
        while done < out.len() {
            let at = (self.head + offset + done) % cap;
            let run = (out.len() - done).min(cap - at);
            out[done..done + run].copy_from_slice(&self.buf[at..at + run]);
            done += run;
        }
    }
}
