//! A minimal pull interface over a byte stream whose pieces live in somebody else's buffer
//! (the receive buffer of an HTTP connection, a slice in a test).

use crate::error::Result;

/// A forward-only byte source, read without copying.
pub trait ByteStream {
    /// The bytes available right now, waiting for more if there are none. An empty slice means
    /// the stream has ended.
    async fn fill(&mut self) -> Result<&[u8]>;
    /// Marks `n` of the bytes returned by the last [`ByteStream::fill`] as used.
    fn consume(&mut self, n: usize);
}

impl<S: ByteStream> ByteStream for &mut S {
    async fn fill(&mut self) -> Result<&[u8]> {
        (**self).fill().await
    }

    fn consume(&mut self, n: usize) {
        (**self).consume(n);
    }
}

/// A slice as a [`ByteStream`], optionally handed out in small pieces (for tests and fuzzing).
#[derive(Debug, Clone)]
pub struct SliceStream<'a> {
    data: &'a [u8],
    piece: usize,
}

impl<'a> SliceStream<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            piece: usize::MAX,
        }
    }

    /// Hands out at most `piece` bytes per `fill`.
    pub fn pieces(data: &'a [u8], piece: usize) -> Self {
        Self {
            data,
            piece: piece.max(1),
        }
    }

    pub fn remaining(&self) -> usize {
        self.data.len()
    }
}

impl ByteStream for SliceStream<'_> {
    async fn fill(&mut self) -> Result<&[u8]> {
        Ok(&self.data[..self.data.len().min(self.piece)])
    }

    fn consume(&mut self, n: usize) {
        self.data = &self.data[n.min(self.data.len())..];
    }
}

/// The first `limit` bytes of another stream.
pub struct Take<'s, S: ByteStream> {
    inner: &'s mut S,
    remaining: u64,
}

impl<'s, S: ByteStream> Take<'s, S> {
    pub fn new(inner: &'s mut S, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
        }
    }

    /// Bytes of the limit not consumed yet.
    pub fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl<S: ByteStream> ByteStream for Take<'_, S> {
    async fn fill(&mut self) -> Result<&[u8]> {
        if self.remaining == 0 {
            return Ok(&[]);
        }
        let limit = self.remaining;
        let got = self.inner.fill().await?;
        if got.is_empty() {
            // The underlying stream ended inside the limited region.
            return Err(crate::error::ProtocolError::Truncated.into());
        }
        let n = (got.len() as u64).min(limit) as usize;
        Ok(&got[..n])
    }

    fn consume(&mut self, n: usize) {
        let n = (n as u64).min(self.remaining);
        self.remaining -= n;
        self.inner.consume(n as usize);
    }
}
