//! Picture avatars: download with a size cap, decode (PNG as a stream, JPEG in one piece),
//! crop and scale to a small RGB565 square, cache.
//!
//! The upstream format is a 256×256 PNG (what the app's avatar editor uploads; the desktop
//! fetches `avatar_url` with a plain `GET` without credentials). JPEG is accepted too, for
//! pictures that pass through a CDN.
//!
//! [`decode`] and [`ImageSink`] are usable on their own (no network involved).

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::convert::Infallible;

use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Timer};
use grokclient::fetch::{FetchOpts, FetchSink};
use grokclient::http::Connector;
use grokclient::session::TokenStore;
use uimodel::{Avatar, AvatarImage, Model};

use crate::ctx::Conversations;
use crate::platform::{BlobCache, Platform};
use crate::roster::id_hash;

#[cfg(feature = "jpeg")]
pub mod jpeg;
pub mod png;
pub mod scale;

pub use png::PngDecoder;
pub use scale::Scaler;

/// The `Accept` header of a picture download: JPEG only where it can be decoded.
pub const ACCEPT: &str = if cfg!(feature = "jpeg") {
    "image/png,image/jpeg;q=0.9,*/*;q=0.5"
} else {
    "image/png,*/*;q=0.5"
};

/// Why a picture could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    /// Neither PNG nor JPEG (or JPEG support is compiled out).
    Format,
    /// A valid file of a flavour that is not supported (interlaced PNG).
    Unsupported,
    /// Larger than the limits allow (bytes or pixels).
    TooLarge,
    /// Damaged or cut short.
    Corrupt,
}

impl core::fmt::Display for ImageError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            ImageError::Format => "not a PNG or JPEG picture",
            ImageError::Unsupported => "unsupported kind of picture",
            ImageError::TooLarge => "picture too large",
            ImageError::Corrupt => "damaged picture",
        })
    }
}

/// Receives a decoded picture row by row, top to bottom.
pub trait RowSink {
    /// The size of the picture, before the first row. `false` refuses it.
    fn size(&mut self, width: u32, height: u32) -> bool;
    /// One row: `3 * width` bytes of RGB.
    fn row(&mut self, y: u32, rgb: &[u8]);
}

/// A decoded, scaled avatar picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    /// Side of the square, in pixels.
    pub size: u16,
    /// `size * size` pixels, RGB565, row-major.
    pub pixels: Vec<u16>,
}

/// Limits and looks of a decode.
#[derive(Debug, Clone, Copy)]
pub struct ImageOpts {
    /// Side of the result (a smaller source keeps its size).
    pub px: u16,
    /// What shows through transparent pixels, `0xRRGGBB`.
    pub matte: u32,
    /// Largest file.
    pub max_bytes: usize,
    /// Largest width or height of a PNG.
    pub max_dim: u32,
    /// Largest width or height of a JPEG.
    pub jpeg_max_dim: u32,
}

enum Kind {
    /// The first bytes, until the format is known.
    Sniff(Vec<u8>),
    Png(Box<PngDecoder>),
    /// A JPEG is collected whole and decoded at the end.
    #[cfg_attr(not(feature = "jpeg"), allow(dead_code))]
    Jpeg(Vec<u8>),
    Failed(ImageError),
}

/// Takes a picture file in pieces (as it comes off the network) and turns it into a
/// [`Picture`]. A PNG is decoded while it arrives and never held; a JPEG is collected first.
pub struct ImageSink {
    opts: ImageOpts,
    kind: Kind,
    scaler: Option<Scaler>,
    received: usize,
}

impl ImageSink {
    pub fn new(opts: ImageOpts) -> Self {
        Self {
            opts,
            kind: Kind::Sniff(Vec::new()),
            scaler: Some(Scaler::new(opts.px)),
            received: 0,
        }
    }

    fn matte(&self) -> [u8; 3] {
        let m = self.opts.matte;
        [(m >> 16) as u8, (m >> 8) as u8, m as u8]
    }

    /// The next piece of the file.
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), ImageError> {
        self.received += chunk.len();
        if self.received > self.opts.max_bytes {
            self.kind = Kind::Failed(ImageError::TooLarge);
            self.scaler = None;
        }
        if let Kind::Sniff(head) = &mut self.kind {
            let take = chunk.len().min(8 - head.len());
            head.extend_from_slice(&chunk[..take]);
            if head.len() < 8 {
                return Ok(());
            }
            // The format is known: the decoder gets everything from the start.
            let head = core::mem::take(head);
            self.kind = if head == png::SIGNATURE {
                Kind::Png(Box::new(PngDecoder::new(self.opts.max_dim, self.matte())))
            } else if head.starts_with(&[0xff, 0xd8, 0xff]) && cfg!(feature = "jpeg") {
                Kind::Jpeg(Vec::new())
            } else {
                Kind::Failed(ImageError::Format)
            };
            self.feed(&head)?;
            return self.feed(&chunk[take..]);
        }
        self.feed(chunk)
    }

    fn feed(&mut self, chunk: &[u8]) -> Result<(), ImageError> {
        let result = match (&mut self.kind, &mut self.scaler) {
            (Kind::Png(decoder), Some(scaler)) => decoder.feed(chunk, scaler),
            (Kind::Jpeg(file), _) => {
                file.extend_from_slice(chunk);
                Ok(())
            }
            (Kind::Failed(e), _) => Err(*e),
            _ => Ok(()),
        };
        if let Err(e) = result {
            // Free what was allocated; the rest of the download is refused.
            self.kind = Kind::Failed(e);
            self.scaler = None;
        }
        result
    }

    /// The file is complete: the picture.
    pub fn finish(mut self) -> Result<Picture, ImageError> {
        match core::mem::replace(&mut self.kind, Kind::Failed(ImageError::Corrupt)) {
            Kind::Failed(e) => return Err(e),
            Kind::Sniff(_) => return Err(ImageError::Format),
            Kind::Png(decoder) => {
                if !decoder.is_complete() {
                    return Err(ImageError::Corrupt);
                }
            }
            #[cfg(feature = "jpeg")]
            Kind::Jpeg(file) => {
                let scaler = self.scaler.as_mut().ok_or(ImageError::Corrupt)?;
                jpeg::decode(&file, self.opts.jpeg_max_dim, scaler)?;
            }
            #[cfg(not(feature = "jpeg"))]
            Kind::Jpeg(_) => return Err(ImageError::Format),
        }
        let (size, pixels) = self
            .scaler
            .take()
            .and_then(Scaler::finish)
            .ok_or(ImageError::Corrupt)?;
        Ok(Picture { size, pixels })
    }
}

/// Decodes a complete picture file held in memory.
pub fn decode(file: &[u8], opts: ImageOpts) -> Result<Picture, ImageError> {
    let mut sink = ImageSink::new(opts);
    for piece in file.chunks(2048) {
        sink.push(piece)?;
    }
    sink.finish()
}

impl FetchSink for ImageSink {
    fn begin(&mut self, _content_type: Option<&str>, content_length: Option<u64>) -> bool {
        content_length.is_none_or(|n| n <= self.opts.max_bytes as u64)
    }

    async fn data(&mut self, chunk: &[u8]) -> grokclient::Result<()> {
        // Stops the download at the first sign of trouble.
        self.push(chunk).map_err(|_| grokclient::Error::Cancelled)
    }
}

// --- the cache -----------------------------------------------------------------------------------

const BLOB_MAGIC: [u8; 4] = *b"AV1\0";

/// Name of a picture in the blob cache: the bot, the version of its picture and the size.
/// Without a version the URL (minus its query, which may be a signature) stands in.
pub(crate) fn cache_key(agent_id: &str, version: &str, url: &str, px: u16) -> String {
    let what = if version.is_empty() {
        url.split(['?', '#']).next().unwrap_or(url)
    } else {
        version
    };
    format!(
        "avatar-{:016x}-{:08x}-{px}",
        id_hash(agent_id),
        id_hash(what) as u32
    )
}

pub(crate) fn to_blob(picture: &Picture) -> Vec<u8> {
    let mut blob = Vec::with_capacity(6 + picture.pixels.len() * 2);
    blob.extend_from_slice(&BLOB_MAGIC);
    blob.extend_from_slice(&picture.size.to_le_bytes());
    for px in &picture.pixels {
        blob.extend_from_slice(&px.to_le_bytes());
    }
    blob
}

pub(crate) fn from_blob(blob: &[u8]) -> Option<Picture> {
    let (head, body) = blob.split_at_checked(6)?;
    if head[..4] != BLOB_MAGIC {
        return None;
    }
    let size = u16::from_le_bytes([head[4], head[5]]);
    let n = usize::from(size) * usize::from(size);
    (size > 0 && body.len() == n * 2).then(|| Picture {
        size,
        pixels: body
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .collect(),
    })
}

impl<'s, 'a, C: Connector, T: TokenStore, P: Platform> Conversations<'s, 'a, C, T, P> {
    /// Fetches the pictures of the bots on screen, one after the other, in the background:
    /// from the blob cache if it has them, else from the network. The list never waits for
    /// this; a bot shows its generated character until its picture is there (and for good if
    /// the picture cannot be had).
    pub(crate) async fn avatar_actor(&self) -> Infallible {
        loop {
            let job = self
                .roster
                .borrow()
                .next_picture(self.cfg.avatars.retry)
                .filter(|_| self.usable() && !self.in_call.get());
            let Some((handle, agent_id, version, url)) = job else {
                // Something changes (a list arrives, a call ends), or a retry comes due.
                select(
                    self.until_roster_or_state(),
                    Timer::after(Duration::from_secs(30)),
                )
                .await;
                continue;
            };
            let picture = match select(
                self.picture(&agent_id, &version, &url),
                self.until_state(|| self.in_call.get()),
            )
            .await
            {
                Either::First(picture) => picture,
                // A call needs the network and the memory: later.
                Either::Second(()) => continue,
            };
            let ok = picture.is_some();
            let current = self.roster.borrow_mut().picture_done(handle, &url, ok);
            if let (Some(picture), true) = (picture, current) {
                self.ui(Model::BotAvatar {
                    bot: handle,
                    avatar: Avatar::Image(AvatarImage {
                        size: picture.size,
                        pixels: picture.pixels.into(),
                    }),
                })
                .await;
            }
        }
    }

    async fn until_roster_or_state(&self) {
        select(self.roster_changed.wait(), self.state_changed.wait()).await;
    }

    /// One picture: cache, else download and decode.
    async fn picture(&self, agent_id: &str, version: &str, url: &str) -> Option<Picture> {
        let config = &self.cfg.avatars;
        let key = cache_key(agent_id, version, url, config.px);
        let side = usize::from(config.px);
        {
            let mut blob = vec![0u8; 6 + side * side * 2];
            if let Some(n) = self.p.blobs().get(&key, &mut blob).await {
                if let Some(picture) = blob.get(..n).and_then(from_blob) {
                    return Some(picture);
                }
            }
        }
        let opts = ImageOpts {
            px: config.px,
            matte: config.matte,
            max_bytes: config.max_bytes as usize,
            max_dim: config.max_dim,
            jpeg_max_dim: config.jpeg_max_dim,
        };
        let mut sink = ImageSink::new(opts);
        let fetch = FetchOpts {
            max_bytes: u64::from(config.max_bytes),
            timeout: config.timeout,
            accept: ACCEPT,
            ..FetchOpts::default()
        };
        let fetched = self.session.http_get(url, &fetch, &mut sink).await;
        let picture = match fetched {
            Ok(_) => sink.finish(),
            Err(e) => {
                // The decoder's own verdict says more than "cancelled".
                match sink.finish() {
                    Err(why) if e == grokclient::Error::Cancelled => {
                        log::info!("convo: avatar picture not usable: {why}");
                    }
                    _ => log::info!("convo: avatar picture not fetched: {e}"),
                }
                return None;
            }
        };
        match picture {
            Ok(picture) => {
                let blob = to_blob(&picture);
                if !self.p.blobs().put(&key, &blob).await {
                    log::debug!("convo: avatar picture not cached");
                }
                Some(picture)
            }
            Err(why) => {
                log::info!("convo: avatar picture not usable: {why}");
                None
            }
        }
    }
}
