//! JPEG pictures, through `zune-jpeg` (baseline and progressive). The decoder works on the
//! whole file and returns the whole picture, so both are in memory for a moment:
//! `3 * width * height` bytes for the pixels. The size limit keeps that bounded.

use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use super::{ImageError, RowSink};

/// Decodes a complete JPEG file and hands its rows (RGB) to `sink`.
pub fn decode(file: &[u8], max_dim: u32, sink: &mut impl RowSink) -> Result<(), ImageError> {
    // The size is checked here, after the headers, so that "too large" can be told from
    // "damaged".
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(file), options);
    decoder.decode_headers().map_err(|_| ImageError::Corrupt)?;
    let info = decoder.info().ok_or(ImageError::Corrupt)?;
    let (width, height) = (info.width as usize, info.height as usize);
    if width == 0 || height == 0 {
        return Err(ImageError::Corrupt);
    }
    if width > max_dim as usize || height > max_dim as usize {
        return Err(ImageError::TooLarge);
    }
    if !sink.size(width as u32, height as u32) {
        return Err(ImageError::TooLarge);
    }
    let pixels = decoder.decode().map_err(|_| ImageError::Corrupt)?;
    if pixels.len() < width * height * 3 {
        return Err(ImageError::Corrupt);
    }
    for (y, row) in pixels.chunks_exact(width * 3).take(height).enumerate() {
        sink.row(y as u32, row);
    }
    Ok(())
}
