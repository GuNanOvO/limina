//! Windows clipboard listener and writer owned by the normal-user agent.
//!
//! The helper never owns clipboard APIs; the agent connects to the node
//! control pipe for local/remote clipboard messages and uses a hidden window
//! on the interactive desktop for clipboard notifications. Text and bounded
//! PNG images are supported; file-list transfers are intentionally unsupported.

use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Cursor, Write};
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use limina_ipc::{ClipboardEvent, Command, Reply};
use limina_proto::{
    CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES, ClipboardChunk, ClipboardKind, ClipboardMessage,
    ClipboardOffer, PeerId,
};
use sha2::{Digest, Sha256};

#[cfg(windows)]
const CLIPBOARD_RETRY_ATTEMPTS: usize = 6;
#[cfg(windows)]
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(10);
#[cfg(windows)]
const CF_UNICODETEXT_FORMAT: u32 = 13;
#[cfg(windows)]
const CF_DIB_FORMAT: u32 = 8;

/// Upper bound for either image edge. Combined with `MAX_IMAGE_PIXELS` this
/// keeps decoded RGBA buffers at or below 64 MiB before any allocation.
const MAX_IMAGE_DIMENSION: u32 = 8192;
const MAX_IMAGE_PIXELS: usize = 16 * 1024 * 1024;
/// Maximum raw CF_DIB bytes accepted from the Windows clipboard: bounded RGBA
/// pixels plus at most 3 bytes of row padding per row for 24-bit images, plus
/// room for standard BITMAPINFOHEADER-family headers.
const MAX_DIB_BYTES: usize = MAX_IMAGE_PIXELS * 4 + 64 * 1024;
const PNG_SIGNATURE: [u8; 8] = *b"\x89PNG\r\n\x1a\n";
const DIB_HEADER_MIN_BYTES: usize = 40;
const DIB_BI_RGB: u32 = 0;

const CONTROL_IO_TIMEOUT: Duration = Duration::from_secs(2);
/// Mirror the Linux bridge's 1 ms inter-chunk yield so a large paste cannot
/// flood the control pipe in a tight loop.
const CLIPBOARD_CHUNK_PACING: Duration = Duration::from_millis(1);
#[cfg(windows)]
const SUBSCRIBE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(windows)]
const CLIPBOARD_STATUS_POLL: Duration = Duration::from_secs(2);

/// Tracks clipboard sequence numbers produced by our own remote writes.
#[derive(Debug, Default)]
pub(crate) struct SequenceGate {
    suppressed: Option<u32>,
    last_seen: Option<u32>,
}

impl SequenceGate {
    pub(crate) fn suppress_next(&mut self, sequence: u32) {
        if sequence != 0 {
            self.suppressed = Some(sequence);
        }
    }

    pub(crate) fn should_emit(&mut self, sequence: u32) -> bool {
        if sequence == 0 {
            return false;
        }
        if self.suppressed == Some(sequence) {
            self.suppressed = None;
            self.last_seen = Some(sequence);
            return false;
        }
        self.suppressed = None;
        if self.last_seen == Some(sequence) {
            return false;
        }
        self.last_seen = Some(sequence);
        true
    }
}

#[cfg(windows)]
pub(crate) fn retry_bounded<T, E, F>(
    attempts: usize,
    delay: Duration,
    mut operation: F,
) -> Result<T, E>
where
    F: FnMut() -> Result<T, E>,
{
    let attempts = attempts.max(1);
    let mut last = None;
    for attempt in 0..attempts {
        match operation() {
            Ok(value) => return Ok(value),
            Err(err) => {
                last = Some(err);
                if attempt + 1 < attempts && !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            }
        }
    }
    Err(last.expect("bounded retry always executes at least one attempt"))
}

#[cfg(windows)]
pub(crate) fn encode_utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
pub(crate) fn decode_utf16(units: &[u16]) -> Option<String> {
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    String::from_utf16(&units[..end]).ok()
}

fn clipboard_sha256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClipboardPayload {
    Text(String),
    /// Encoded PNG bytes, bounded to `CLIPBOARD_MAX_BYTES`.
    ImagePng(Vec<u8>),
}

fn checked_image_pixels(width: u32, height: u32) -> Result<(usize, usize), &'static str> {
    if width == 0 || height == 0 || width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err("image dimensions are out of bounds");
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or("image dimensions are out of bounds")?;
    if pixels > MAX_IMAGE_PIXELS as u64 {
        return Err("image dimensions are out of bounds");
    }
    Ok((width as usize, height as usize))
}

fn checked_rgba_len(width: usize, height: usize) -> Result<usize, &'static str> {
    width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or("image dimensions are out of bounds")
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let bytes: [u8; 2] = data.get(offset..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_u32_be(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

/// Validate the PNG signature and IHDR header without allocating or decoding.
/// All bounds are checked before the decoder is allowed to allocate.
pub(crate) fn validate_png_bounds(data: &[u8]) -> Result<(u32, u32), &'static str> {
    if data.len() < 33 {
        return Err("PNG header is truncated");
    }
    if data[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
        return Err("PNG signature is invalid");
    }
    if read_u32_be(data, 8) != Some(13) || &data[12..16] != b"IHDR" {
        return Err("PNG IHDR header is malformed");
    }
    let width = read_u32_be(data, 16).ok_or("PNG IHDR header is malformed")?;
    let height = read_u32_be(data, 20).ok_or("PNG IHDR header is malformed")?;
    let bit_depth = data[24];
    let color_type = data[25];
    let valid_depth = matches!(bit_depth, 1 | 2 | 4 | 8 | 16);
    let valid_color = matches!(color_type, 0 | 2 | 3 | 4 | 6);
    if !valid_depth || !valid_color {
        return Err("PNG IHDR header is malformed");
    }
    if data[26] != 0 || data[27] != 0 || !matches!(data[28], 0 | 1) {
        return Err("PNG compression or filter method is unsupported");
    }
    checked_image_pixels(width, height)?;
    Ok((width, height))
}

struct LimitedWriter {
    buffer: Vec<u8>,
    limit: usize,
}

impl Write for LimitedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next = self.buffer.len().checked_add(buf.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "PNG output exceeds the limit")
        })?;
        if next > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "PNG output exceeds the size limit",
            ));
        }
        self.buffer.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn encode_png_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let (width, height) = checked_image_pixels(width, height)?;
    let expected = checked_rgba_len(width, height)?;
    if rgba.len() != expected {
        return Err("RGBA buffer size does not match image dimensions");
    }
    let mut output = LimitedWriter {
        buffer: Vec::new(),
        limit: CLIPBOARD_MAX_BYTES,
    };
    {
        let mut encoder = png::Encoder::new(&mut output, width as u32, height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Balanced);
        let mut writer = encoder.write_header().map_err(|_| "PNG encoding failed")?;
        writer
            .write_image_data(rgba)
            .map_err(|_| "PNG encoding failed")?;
        writer.finish().map_err(|_| "PNG encoding failed")?;
    }
    if output.buffer.len() > CLIPBOARD_MAX_BYTES {
        return Err("PNG image exceeds the size limit");
    }
    Ok(output.buffer)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecodedImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
}

fn png_pixels_to_rgba(
    color_type: png::ColorType,
    mut pixels: Vec<u8>,
    width: usize,
    height: usize,
) -> Result<Vec<u8>, &'static str> {
    let pixel_count = width
        .checked_mul(height)
        .ok_or("image dimensions are out of bounds")?;
    let expected = checked_rgba_len(width, height)?;
    match color_type {
        png::ColorType::Rgba => {
            if pixels.len() != expected {
                return Err("decoded PNG pixel buffer is malformed");
            }
            Ok(pixels)
        }
        png::ColorType::Rgb => {
            if pixels.len() != pixel_count * 3 {
                return Err("decoded PNG pixel buffer is malformed");
            }
            let mut rgba = Vec::with_capacity(expected);
            for pixel in pixels.as_chunks_mut::<3>().0 {
                rgba.extend_from_slice(pixel);
                rgba.push(255);
            }
            Ok(rgba)
        }
        png::ColorType::GrayscaleAlpha => {
            if pixels.len() != pixel_count * 2 {
                return Err("decoded PNG pixel buffer is malformed");
            }
            let mut rgba = Vec::with_capacity(expected);
            for pixel in pixels.as_chunks_mut::<2>().0 {
                let gray = pixel[0];
                rgba.extend_from_slice(&[gray, gray, gray, pixel[1]]);
            }
            Ok(rgba)
        }
        png::ColorType::Grayscale => {
            if pixels.len() != pixel_count {
                return Err("decoded PNG pixel buffer is malformed");
            }
            let mut rgba = Vec::with_capacity(expected);
            for gray in pixels.drain(..) {
                rgba.extend_from_slice(&[gray, gray, gray, 255]);
            }
            Ok(rgba)
        }
        png::ColorType::Indexed => Err("decoded PNG uses an unsupported color type"),
    }
}

pub(crate) fn decode_png_rgba(data: &[u8]) -> Result<DecodedImage, &'static str> {
    if data.is_empty() || data.len() > CLIPBOARD_MAX_BYTES {
        return Err("PNG image is empty or exceeds the size limit");
    }
    validate_png_bounds(data)?;
    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_limits(png::Limits {
        bytes: MAX_IMAGE_PIXELS * 4 + 1024 * 1024,
    });
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::ALPHA | png::Transformations::STRIP_16,
    );
    {
        let header = decoder
            .read_header_info()
            .map_err(|_| "PNG image is malformed")?;
        checked_image_pixels(header.width, header.height)?;
    }
    let mut reader = decoder.read_info().map_err(|_| "PNG image is malformed")?;
    let (width, height) = {
        let info = reader.info();
        checked_image_pixels(info.width, info.height)?
    };
    let output_size = reader
        .output_buffer_size()
        .ok_or("PNG image dimensions are out of bounds")?;
    if output_size > MAX_IMAGE_PIXELS * 4 {
        return Err("PNG image dimensions are out of bounds");
    }
    let mut raw = vec![0u8; output_size];
    let output = reader
        .next_frame(&mut raw)
        .map_err(|_| "PNG image is malformed")?;
    if output.width != width as u32 || output.height != height as u32 {
        return Err("PNG image dimensions changed while decoding");
    }
    if output.bit_depth != png::BitDepth::Eight {
        return Err("PNG bit depth is unsupported");
    }
    raw.truncate(output.buffer_size());
    let rgba = png_pixels_to_rgba(output.color_type, raw, width, height)?;
    Ok(DecodedImage {
        width: width as u32,
        height: height as u32,
        rgba,
    })
}

/// Decode an uncompressed BI_RGB 24/32-bit CF_DIB into RGBA pixels.
/// Header parsing checks every length and dimension before allocating.
pub(crate) fn decode_dib_to_rgba(data: &[u8]) -> Result<DecodedImage, &'static str> {
    if data.len() > MAX_DIB_BYTES {
        return Err("DIB exceeds the size limit");
    }
    if data.len() < DIB_HEADER_MIN_BYTES {
        return Err("DIB header is truncated");
    }
    let header_size = read_u32_le(data, 0).ok_or("DIB header is malformed")? as usize;
    if header_size < DIB_HEADER_MIN_BYTES || header_size > data.len() {
        return Err("DIB header is malformed");
    }
    let width_i = read_u32_le(data, 4).ok_or("DIB header is malformed")? as i32;
    let height_i = read_u32_le(data, 8).ok_or("DIB header is malformed")? as i32;
    let planes = read_u16_le(data, 12).ok_or("DIB header is malformed")?;
    let bit_count = read_u16_le(data, 14).ok_or("DIB header is malformed")?;
    let compression = read_u32_le(data, 16).ok_or("DIB header is malformed")?;
    if width_i <= 0 || height_i == 0 {
        return Err("DIB dimensions are invalid");
    }
    if planes != 1 {
        return Err("DIB plane count is unsupported");
    }
    if bit_count != 24 && bit_count != 32 {
        return Err("DIB bit depth is unsupported");
    }
    if compression != DIB_BI_RGB {
        return Err("DIB compression is unsupported");
    }
    let width = u32::try_from(width_i).map_err(|_| "DIB dimensions are invalid")?;
    let height_u = height_i.unsigned_abs();
    let (width_usize, height_usize) = checked_image_pixels(width, height_u)?;
    let bytes_per_pixel = usize::from(bit_count / 8);
    let row_bytes = width_usize
        .checked_mul(bytes_per_pixel)
        .ok_or("DIB dimensions are out of bounds")?;
    let row_stride = row_bytes
        .checked_add(3)
        .map(|value| value & !3)
        .ok_or("DIB dimensions are out of bounds")?;
    let pixel_bytes = row_stride
        .checked_mul(height_usize)
        .ok_or("DIB dimensions are out of bounds")?;
    let pixel_start = header_size;
    let pixel_end = pixel_start
        .checked_add(pixel_bytes)
        .ok_or("DIB dimensions are out of bounds")?;
    if pixel_end > data.len() {
        return Err("DIB pixel data is truncated");
    }
    let mut rgba = vec![0u8; checked_rgba_len(width_usize, height_usize)?];
    let bottom_up = height_i > 0;
    let mut any_alpha_nonzero = false;
    for y in 0..height_usize {
        let source_y = if bottom_up { height_usize - 1 - y } else { y };
        let row = pixel_start + source_y * row_stride;
        let destination_row = y * width_usize * 4;
        for x in 0..width_usize {
            let pixel = row + x * bytes_per_pixel;
            let destination = destination_row + x * 4;
            rgba[destination] = data[pixel + 2];
            rgba[destination + 1] = data[pixel + 1];
            rgba[destination + 2] = data[pixel];
            if bit_count == 32 {
                let alpha = data[pixel + 3];
                any_alpha_nonzero |= alpha != 0;
                rgba[destination + 3] = alpha;
            } else {
                rgba[destination + 3] = 255;
            }
        }
    }
    if bit_count == 32 && !any_alpha_nonzero {
        // BITMAPINFOHEADER BI_RGB reserves the fourth byte; an all-zero alpha
        // channel means the DIB is opaque rather than fully transparent.
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }
    Ok(DecodedImage {
        width,
        height: height_u,
        rgba,
    })
}

pub(crate) fn dib_to_png(data: &[u8]) -> Result<Vec<u8>, &'static str> {
    let image = decode_dib_to_rgba(data)?;
    encode_png_rgba(image.width, image.height, &image.rgba)
}

/// Produce a valid 32-bit bottom-up BI_RGB CF_DIB from RGBA pixels.
pub(crate) fn encode_dib_from_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let (width_usize, height_usize) = checked_image_pixels(width, height)?;
    let pixel_bytes = checked_rgba_len(width_usize, height_usize)?;
    if rgba.len() != pixel_bytes {
        return Err("RGBA buffer size does not match image dimensions");
    }
    let total = DIB_HEADER_MIN_BYTES
        .checked_add(pixel_bytes)
        .ok_or("DIB dimensions are out of bounds")?;
    if total > MAX_DIB_BYTES {
        return Err("DIB exceeds the size limit");
    }
    let mut dib = vec![0u8; total];
    dib[0..4].copy_from_slice(&(DIB_HEADER_MIN_BYTES as u32).to_le_bytes());
    dib[4..8].copy_from_slice(&(width_usize as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(height_usize as i32).to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[16..20].copy_from_slice(&DIB_BI_RGB.to_le_bytes());
    dib[20..24].copy_from_slice(
        &(u32::try_from(pixel_bytes).map_err(|_| "DIB exceeds the size limit")?).to_le_bytes(),
    );
    let row_bytes = width_usize * 4;
    for y in 0..height_usize {
        let source_row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        let destination_row = DIB_HEADER_MIN_BYTES + (height_usize - 1 - y) * row_bytes;
        let destination = &mut dib[destination_row..destination_row + row_bytes];
        for (source_pixel, destination_pixel) in source_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(destination.as_chunks_mut::<4>().0.iter_mut())
        {
            destination_pixel[0] = source_pixel[2];
            destination_pixel[1] = source_pixel[1];
            destination_pixel[2] = source_pixel[0];
            destination_pixel[3] = source_pixel[3];
        }
    }
    Ok(dib)
}

/// Bounded latest-wins slot for writes/events that may arrive while the
/// consumer is busy with a previous update.
#[derive(Debug, Default)]
struct LatestSlot {
    latest: Mutex<Option<ClipboardPayload>>,
}

impl LatestSlot {
    fn replace(&self, payload: ClipboardPayload) {
        *self
            .latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(payload);
    }

    fn take(&self) -> Option<ClipboardPayload> {
        self.latest
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }
}

async fn next_local_event(
    rx: &mut tokio::sync::watch::Receiver<Option<ClipboardPayload>>,
) -> Option<ClipboardPayload> {
    loop {
        match rx.changed().await {
            Ok(()) => {
                if let Some(payload) = rx.borrow_and_update().clone() {
                    return Some(payload);
                }
            }
            Err(_) => return None,
        }
    }
}

async fn with_timeout<T, F>(timeout: Duration, future: F) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(result) => result,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "clipboard control operation timed out",
        )),
    }
}

fn text_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or_default().trim();
    base.eq_ignore_ascii_case("text/plain") || base.eq_ignore_ascii_case("UTF8_STRING")
}

fn image_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or_default().trim();
    base.eq_ignore_ascii_case("image/png")
}

fn local_payload_messages(
    bytes: &[u8],
    transfer_id: [u8; 16],
    kind: ClipboardKind,
    mime: &str,
    mimes: Vec<String>,
) -> Vec<ClipboardMessage> {
    let mut messages = Vec::with_capacity(bytes.len().div_ceil(CLIPBOARD_CHUNK_BYTES) + 2);
    messages.push(ClipboardMessage::Offer(ClipboardOffer {
        transfer_id,
        origin: PeerId([0; 16]),
        kind,
        mime: mime.to_owned(),
        mimes,
        total: bytes.len() as u32,
        sha256: clipboard_sha256(bytes),
        files: Vec::new(),
    }));
    for (index, chunk) in bytes.chunks(CLIPBOARD_CHUNK_BYTES).enumerate() {
        messages.push(ClipboardMessage::Chunk(ClipboardChunk {
            transfer_id,
            offset: (index * CLIPBOARD_CHUNK_BYTES) as u32,
            data: chunk.to_vec(),
        }));
    }
    messages.push(ClipboardMessage::Complete { transfer_id });
    messages
}

pub(crate) fn local_text_messages(
    text: &str,
    transfer_id: [u8; 16],
) -> Result<Vec<ClipboardMessage>, &'static str> {
    if text.is_empty() || text.len() > CLIPBOARD_MAX_BYTES || text.contains('\0') {
        return Err("clipboard text is empty, contains NUL, or exceeds the size limit");
    }
    Ok(local_payload_messages(
        text.as_bytes(),
        transfer_id,
        ClipboardKind::Text,
        "text/plain;charset=utf-8",
        vec![
            "text/plain;charset=utf-8".to_owned(),
            "UTF8_STRING".to_owned(),
            "text/plain".to_owned(),
        ],
    ))
}

pub(crate) fn local_image_messages(
    png: &[u8],
    transfer_id: [u8; 16],
) -> Result<Vec<ClipboardMessage>, &'static str> {
    if png.is_empty() || png.len() > CLIPBOARD_MAX_BYTES {
        return Err("clipboard image is empty or exceeds the size limit");
    }
    validate_png_bounds(png)?;
    Ok(local_payload_messages(
        png,
        transfer_id,
        ClipboardKind::Image,
        "image/png",
        vec!["image/png".to_owned()],
    ))
}

struct PendingTransfer {
    offer: ClipboardOffer,
    data: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct ClipboardAssembler {
    pending: HashMap<[u8; 16], PendingTransfer>,
}

impl ClipboardAssembler {
    pub(crate) fn observe(&mut self, message: ClipboardMessage) -> Option<ClipboardPayload> {
        if !message.validate() {
            return None;
        }
        match message {
            ClipboardMessage::Offer(offer) => {
                let supported = match offer.kind {
                    ClipboardKind::Text => text_mime(&offer.mime),
                    ClipboardKind::Image => image_mime(&offer.mime),
                    // File clipboard transfer is intentionally not implemented:
                    // CF_HDROP path/base-name handling, path traversal defenses,
                    // and directory/file content semantics are unresolved.
                    ClipboardKind::Files => false,
                };
                if !supported
                    || offer.total == 0
                    || !offer.files.is_empty()
                    || limina_proto::clipboard_offer_is_sensitive(&offer.mimes)
                    || limina_proto::is_sensitive_clipboard_mime(&offer.mime)
                {
                    return None;
                }
                if self.pending.len() >= 8
                    && let Some(oldest) = self.pending.keys().next().copied()
                {
                    self.pending.remove(&oldest);
                }
                let transfer_id = offer.transfer_id;
                self.pending.insert(
                    transfer_id,
                    PendingTransfer {
                        offer,
                        data: Vec::new(),
                    },
                );
                None
            }
            ClipboardMessage::Chunk(chunk) => {
                let pending = self.pending.get_mut(&chunk.transfer_id)?;
                let expected = pending.data.len();
                let next = expected.checked_add(chunk.data.len());
                if chunk.offset as usize != expected
                    || next.is_none_or(|next| {
                        next > pending.offer.total as usize || next > CLIPBOARD_MAX_BYTES
                    })
                {
                    self.pending.remove(&chunk.transfer_id);
                    return None;
                }
                pending.data.extend_from_slice(&chunk.data);
                None
            }
            ClipboardMessage::Complete { transfer_id } => {
                let pending = self.pending.remove(&transfer_id)?;
                if pending.data.len() != pending.offer.total as usize
                    || clipboard_sha256(&pending.data) != pending.offer.sha256
                {
                    return None;
                }
                match pending.offer.kind {
                    ClipboardKind::Text => {
                        let text = String::from_utf8(pending.data).ok()?;
                        (!text.is_empty()
                            && text.len() <= CLIPBOARD_MAX_BYTES
                            && !text.contains('\0'))
                        .then_some(ClipboardPayload::Text(text))
                    }
                    ClipboardKind::Image => {
                        if pending.data.is_empty() || pending.data.len() > CLIPBOARD_MAX_BYTES {
                            return None;
                        }
                        validate_png_bounds(&pending.data).ok()?;
                        Some(ClipboardPayload::ImagePng(pending.data))
                    }
                    // Files offers are rejected above before any pending entry
                    // is created, so completion can never reach a file path.
                    ClipboardKind::Files => None,
                }
            }
            ClipboardMessage::Cancel { transfer_id, .. } => {
                self.pending.remove(&transfer_id);
                None
            }
        }
    }
}

#[cfg(windows)]
mod windows_backend {
    use super::*;
    use std::ptr::{null, null_mut};
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::thread::{self, JoinHandle};
    use tokio::sync::watch;

    use windows_sys::Win32::Foundation::{GlobalFree, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::DataExchange::{
        AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
        GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
        GetMessageW, GetWindowLongPtrW, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
        SetWindowLongPtrW, TranslateMessage, UnregisterClassW, WM_APP, WM_CLIPBOARDUPDATE,
        WM_CLOSE, WNDCLASSW, WS_EX_TOOLWINDOW,
    };

    const WM_APP_CLIPBOARD_WRITE: u32 = WM_APP + 2;

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct WorkerState {
        gate: Arc<Mutex<SequenceGate>>,
        events: watch::Sender<Option<ClipboardPayload>>,
        writes: Arc<LatestSlot>,
    }

    fn exclusion_formats() -> io::Result<(u32, u32, u32)> {
        use std::sync::LazyLock;

        static FORMATS: LazyLock<(u32, u32, u32)> = LazyLock::new(|| {
            // SAFETY: the wide strings are NUL-terminated and live for each
            // synchronous RegisterClipboardFormatW call.
            unsafe {
                let exclude = wide("ExcludeClipboardContentFromMonitorProcessing");
                let history = wide("CanIncludeInClipboardHistory");
                let cloud = wide("CanUploadToCloudClipboard");
                (
                    RegisterClipboardFormatW(exclude.as_ptr()),
                    RegisterClipboardFormatW(history.as_ptr()),
                    RegisterClipboardFormatW(cloud.as_ptr()),
                )
            }
        });
        let formats = *FORMATS;
        if formats.0 == 0 || formats.1 == 0 || formats.2 == 0 {
            return Err(io::Error::other(
                "cannot register Windows clipboard exclusion formats",
            ));
        }
        Ok(formats)
    }

    fn registered_png_format() -> io::Result<u32> {
        use std::sync::LazyLock;

        static FORMAT: LazyLock<u32> = LazyLock::new(|| {
            let name = wide("PNG");
            // SAFETY: the wide string is NUL-terminated and lives for this
            // synchronous RegisterClipboardFormatW call.
            unsafe { RegisterClipboardFormatW(name.as_ptr()) }
        });
        let format = *FORMAT;
        if format == 0 {
            return Err(io::Error::other(
                "cannot register the Windows PNG clipboard format",
            ));
        }
        Ok(format)
    }

    fn clipboard_global_bytes(handle: HGLOBAL, limit: usize, label: &str) -> io::Result<Vec<u8>> {
        // SAFETY: the handle was returned by GetClipboardData and remains valid
        // while the clipboard is open on this thread.
        let size = unsafe { GlobalSize(handle) };
        if size == 0 {
            return Ok(Vec::new());
        }
        if size > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("clipboard {label} exceeds the size limit"),
            ));
        }
        // SAFETY: the handle is a valid movable global memory handle protected
        // by the open clipboard.
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut bytes = vec![0u8; size];
        // SAFETY: GlobalLock returned a valid buffer for `size` bytes; we copy
        // a bounded slice before unlocking.
        unsafe {
            std::ptr::copy_nonoverlapping(pointer.cast::<u8>(), bytes.as_mut_ptr(), size);
            let _ = GlobalUnlock(handle);
        }
        Ok(bytes)
    }

    fn read_clipboard_flag(handle: HGLOBAL) -> io::Result<u32> {
        // SAFETY: handle is a clipboard HGLOBAL protected by the open clipboard.
        let size = unsafe { GlobalSize(handle) };
        if size < std::mem::size_of::<u32>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "clipboard exclusion flag is too small",
            ));
        }
        // SAFETY: the handle was returned by GetClipboardData and remains valid
        // while the clipboard is open on this thread.
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut value = 0u32;
        // SAFETY: GlobalLock returned writable memory of at least four bytes;
        // the unlock is paired with the successful lock.
        unsafe {
            std::ptr::copy_nonoverlapping(pointer.cast::<u32>(), &mut value, 1);
            let _ = GlobalUnlock(handle);
        }
        Ok(value)
    }

    fn optional_clipboard_flag(format: u32) -> io::Result<Option<u32>> {
        // SAFETY: the caller holds the clipboard open on this thread and
        // `format` was returned by RegisterClipboardFormatW.
        let handle = unsafe { GetClipboardData(format) };
        if handle.is_null() {
            Ok(None)
        } else {
            read_clipboard_flag(handle).map(Some)
        }
    }

    fn clipboard_is_excluded() -> io::Result<bool> {
        let (exclude_format, history_format, cloud_format) = exclusion_formats()?;
        // SAFETY: the caller holds the clipboard open on this thread and the
        // exclusion format was registered by exclusion_formats.
        let marker_present = unsafe { IsClipboardFormatAvailable(exclude_format) } != 0;
        if marker_present {
            return Ok(true);
        }
        let history = optional_clipboard_flag(history_format)?;
        let cloud = optional_clipboard_flag(cloud_format)?;
        Ok(history == Some(0) || cloud == Some(0))
    }

    fn read_clipboard_payload(hwnd: HWND) -> io::Result<Option<ClipboardPayload>> {
        retry_bounded(CLIPBOARD_RETRY_ATTEMPTS, CLIPBOARD_RETRY_DELAY, || {
            // SAFETY: the hidden window belongs to this thread and is valid
            // for the lifetime of the clipboard worker.
            if unsafe { OpenClipboard(hwnd) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let result = (|| -> io::Result<Option<ClipboardPayload>> {
                if clipboard_is_excluded()? {
                    return Ok(None);
                }
                // Prefer the registered "PNG" format when the source provides it.
                let png_format = registered_png_format()?;
                // SAFETY: the clipboard is open on this thread and `png_format`
                // was returned by RegisterClipboardFormatW.
                if unsafe { IsClipboardFormatAvailable(png_format) } != 0 {
                    // SAFETY: the clipboard is open and a non-null handle is
                    // still owned by the clipboard until it closes.
                    let handle = unsafe { GetClipboardData(png_format) };
                    if !handle.is_null() {
                        let bytes = clipboard_global_bytes(handle, CLIPBOARD_MAX_BYTES, "image")?;
                        validate_png_bounds(&bytes).map_err(|message| {
                            io::Error::new(io::ErrorKind::InvalidData, message)
                        })?;
                        return Ok(Some(ClipboardPayload::ImagePng(bytes)));
                    }
                }
                // Fall back to an uncompressed CF_DIB and encode it as PNG.
                // SAFETY: the clipboard is open on this thread and the format
                // code is the documented CF_DIB value.
                if unsafe { IsClipboardFormatAvailable(CF_DIB_FORMAT) } != 0 {
                    // SAFETY: the clipboard is open and a non-null handle is
                    // still owned by the clipboard until it closes.
                    let handle = unsafe { GetClipboardData(CF_DIB_FORMAT) };
                    if !handle.is_null() {
                        let bytes = clipboard_global_bytes(handle, MAX_DIB_BYTES, "image")?;
                        let png = dib_to_png(&bytes).map_err(|message| {
                            io::Error::new(io::ErrorKind::InvalidData, message)
                        })?;
                        return Ok(Some(ClipboardPayload::ImagePng(png)));
                    }
                }
                // CF_HDROP (format 15) is intentionally neither read nor
                // written. File transfer is unsupported until path traversal
                // defenses and file content semantics are resolved.
                // SAFETY: the clipboard is open for this thread and the format
                // code is the documented CF_UNICODETEXT value.
                let handle: HGLOBAL = unsafe { GetClipboardData(CF_UNICODETEXT_FORMAT) };
                if handle.is_null() {
                    return Ok(None);
                }
                // SAFETY: the handle was returned by GetClipboardData; its
                // size bounds the read below.
                let size = unsafe { GlobalSize(handle) };
                if size == 0 {
                    return Ok(None);
                }
                if size > (CLIPBOARD_MAX_BYTES.saturating_add(1)).saturating_mul(2) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "clipboard text exceeds the size limit",
                    ));
                }
                // SAFETY: `handle` is a valid movable global memory handle
                // protected by the open clipboard.
                let pointer = unsafe { GlobalLock(handle) };
                if pointer.is_null() {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: GlobalLock returned a valid buffer for `size` bytes;
                // we copy a bounded u16 slice before unlocking.
                let units = unsafe { std::slice::from_raw_parts(pointer.cast::<u16>(), size / 2) };
                let decoded = decode_utf16(units);
                // SAFETY: paired with the successful GlobalLock above.
                unsafe {
                    let _ = GlobalUnlock(handle);
                }
                let Some(text) = decoded else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "clipboard text is not valid UTF-16",
                    ));
                };
                if text.len() > CLIPBOARD_MAX_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "clipboard text exceeds the size limit",
                    ));
                }
                Ok(Some(ClipboardPayload::Text(text)))
            })();
            // SAFETY: paired with the successful OpenClipboard above.
            let close_ok = unsafe { CloseClipboard() } != 0;
            let close_error = if close_ok {
                None
            } else {
                Some(io::Error::last_os_error())
            };
            match result {
                Ok(value) if close_ok => Ok(value),
                Ok(_) => Err(close_error.unwrap_or_else(io::Error::last_os_error)),
                Err(err) => Err(err),
            }
        })
    }

    fn write_clipboard_text(hwnd: HWND, gate: &Mutex<SequenceGate>, text: &str) -> io::Result<()> {
        if text.is_empty() || text.len() > CLIPBOARD_MAX_BYTES || text.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "clipboard text is empty, contains NUL, or exceeds the size limit",
            ));
        }
        let units = encode_utf16(text);
        let bytes = units
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "clipboard text too large")
            })?;
        let mut guard = gate.lock().unwrap_or_else(|poison| poison.into_inner());
        retry_bounded(CLIPBOARD_RETRY_ATTEMPTS, CLIPBOARD_RETRY_DELAY, || {
            // SAFETY: GlobalAlloc returns a movable global block owned here.
            let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the handle was just allocated as movable global memory.
            let pointer = unsafe { GlobalLock(handle) };
            if pointer.is_null() {
                let error = io::Error::last_os_error();
                // SAFETY: this handle was allocated above and never transferred.
                unsafe {
                    let _ = GlobalFree(handle);
                }
                return Err(error);
            }
            // SAFETY: GlobalLock returned `bytes` writable bytes for this
            // allocation; the UTF-16 source and destination do not overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(units.as_ptr(), pointer.cast::<u16>(), units.len());
                let _ = GlobalUnlock(handle);
            }
            // SAFETY: the hidden window belongs to this thread and is valid
            // for the lifetime of the clipboard worker.
            if unsafe { OpenClipboard(hwnd) } == 0 {
                let error = io::Error::last_os_error();
                // SAFETY: the allocation was never handed to the clipboard.
                unsafe {
                    let _ = GlobalFree(handle);
                }
                return Err(error);
            }
            let mut transferred = false;
            let result = (|| -> io::Result<()> {
                // SAFETY: the clipboard is open on this thread.
                if unsafe { EmptyClipboard() } == 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: the format is registered in `ensure_formats`, the
                // handle is movable global memory, and ownership transfers.
                if unsafe { SetClipboardData(CF_UNICODETEXT_FORMAT, handle) }.is_null() {
                    return Err(io::Error::last_os_error());
                }
                transferred = true;
                Ok(())
            })();
            // SAFETY: paired with the successful OpenClipboard above.
            let close_ok = unsafe { CloseClipboard() } != 0;
            let close_error = if close_ok {
                None
            } else {
                Some(io::Error::last_os_error())
            };
            if !transferred {
                // SAFETY: only an handle still owned by this function is freed.
                unsafe {
                    let _ = GlobalFree(handle);
                }
            }
            result?;
            if let Some(err) = close_error {
                // SAFETY: querying the clipboard sequence number is read-only.
                let sequence = unsafe { GetClipboardSequenceNumber() };
                guard.suppress_next(sequence);
                return Err(err);
            }
            Ok(())
        })?;
        // SAFETY: querying the clipboard sequence number is read-only.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        guard.suppress_next(sequence);
        Ok(())
    }

    fn alloc_global_bytes(bytes: &[u8]) -> io::Result<HGLOBAL> {
        // SAFETY: GlobalAlloc returns a movable global memory block owned by
        // this function until transferred to the clipboard or freed.
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle was just allocated as movable global memory.
        let pointer = unsafe { GlobalLock(handle) };
        if pointer.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: paired with the successful GlobalAlloc above.
            unsafe {
                let _ = GlobalFree(handle);
            }
            return Err(error);
        }
        // SAFETY: GlobalLock returned a valid writable buffer for `bytes.len()`
        // bytes; the unlock is paired with the successful lock.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(handle);
        }
        Ok(handle)
    }

    fn write_clipboard_image(hwnd: HWND, gate: &Mutex<SequenceGate>, png: &[u8]) -> io::Result<()> {
        let image = decode_png_rgba(png)
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
        let dib = encode_dib_from_rgba(image.width, image.height, &image.rgba)
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
        let png_format = registered_png_format()?;
        let mut guard = gate.lock().unwrap_or_else(|poison| poison.into_inner());
        retry_bounded(CLIPBOARD_RETRY_ATTEMPTS, CLIPBOARD_RETRY_DELAY, || {
            let dib_handle = alloc_global_bytes(&dib)?;
            let png_handle = match alloc_global_bytes(png) {
                Ok(handle) => handle,
                Err(error) => {
                    // SAFETY: dib_handle has not been transferred to the clipboard.
                    unsafe {
                        let _ = GlobalFree(dib_handle);
                    }
                    return Err(error);
                }
            };
            // SAFETY: the hidden window belongs to this thread and is valid
            // for the lifetime of the clipboard worker.
            if unsafe { OpenClipboard(hwnd) } == 0 {
                let error = io::Error::last_os_error();
                // SAFETY: neither handle has been transferred to the clipboard.
                unsafe {
                    let _ = GlobalFree(dib_handle);
                    let _ = GlobalFree(png_handle);
                }
                return Err(error);
            }
            let mut dib_transferred = false;
            let mut png_transferred = false;
            let result = (|| -> io::Result<()> {
                // SAFETY: the clipboard is open on this thread.
                if unsafe { EmptyClipboard() } == 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: the clipboard is open and owns the transferred
                // movable handle on success; failure leaves it ours.
                if unsafe { SetClipboardData(CF_DIB_FORMAT, dib_handle) }.is_null() {
                    return Err(io::Error::last_os_error());
                }
                dib_transferred = true;
                // SAFETY: same clipboard ownership contract as CF_DIB.
                if unsafe { SetClipboardData(png_format, png_handle) }.is_null() {
                    // The companion PNG format is best-effort; CF_DIB already
                    // carries the image for consumers that do not read PNG.
                    let error = io::Error::last_os_error();
                    tracing::debug!(%error, "Windows clipboard PNG format write failed");
                } else {
                    png_transferred = true;
                }
                Ok(())
            })();
            // SAFETY: paired with the successful OpenClipboard above.
            let close_ok = unsafe { CloseClipboard() } != 0;
            let close_error = if close_ok {
                None
            } else {
                Some(io::Error::last_os_error())
            };
            // SAFETY: only handles not transferred to the clipboard are freed.
            unsafe {
                if !dib_transferred {
                    let _ = GlobalFree(dib_handle);
                }
                if !png_transferred {
                    let _ = GlobalFree(png_handle);
                }
            }
            result?;
            if let Some(err) = close_error {
                // SAFETY: querying the clipboard sequence number is read-only.
                let sequence = unsafe { GetClipboardSequenceNumber() };
                guard.suppress_next(sequence);
                return Err(err);
            }
            Ok(())
        })?;
        // SAFETY: querying the clipboard sequence number is read-only.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        guard.suppress_next(sequence);
        Ok(())
    }

    fn handle_clipboard_update(hwnd: HWND, state: &mut WorkerState) {
        let mut gate = state
            .gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: querying the clipboard sequence number is read-only.
        let sequence = unsafe { GetClipboardSequenceNumber() };
        if !gate.should_emit(sequence) {
            return;
        }
        drop(gate);
        match read_clipboard_payload(hwnd) {
            Ok(Some(payload)) => {
                let nonempty = match &payload {
                    ClipboardPayload::Text(text) => !text.is_empty(),
                    ClipboardPayload::ImagePng(png) => !png.is_empty(),
                };
                if nonempty {
                    let _ = state.events.send_replace(Some(payload));
                }
            }
            Ok(None) => {}
            Err(err) => tracing::debug!(%err, "Windows clipboard read failed"),
        }
    }

    fn handle_write_requests(hwnd: HWND, state: &mut WorkerState) {
        if let Some(payload) = state.writes.take() {
            let result = match &payload {
                ClipboardPayload::Text(text) => write_clipboard_text(hwnd, &state.gate, text),
                ClipboardPayload::ImagePng(png) => write_clipboard_image(hwnd, &state.gate, png),
            };
            if let Err(err) = result {
                tracing::debug!(%err, "Windows clipboard write failed");
            }
        }
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_CLIPBOARDUPDATE || message == WM_APP_CLIPBOARD_WRITE {
            // SAFETY: `hwnd` is the live clipboard window passed by Win32.
            let state = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WorkerState;
            if !state.is_null() {
                // SAFETY: the pointer was installed by `run_worker` and lives
                // until the window is destroyed below.
                let state = unsafe { &mut *state };
                if message == WM_CLIPBOARDUPDATE {
                    handle_clipboard_update(hwnd, state);
                } else {
                    handle_write_requests(hwnd, state);
                }
            }
            return 0;
        }
        if message == WM_CLOSE {
            // SAFETY: the message loop runs on this window's thread.
            unsafe {
                PostQuitMessage(0);
            }
            return 0;
        }
        // SAFETY: default handling for messages this window does not own.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    fn run_worker(
        hwnd_slot: Arc<AtomicIsize>,
        gate: Arc<Mutex<SequenceGate>>,
        events: watch::Sender<Option<ClipboardPayload>>,
        writes: Arc<LatestSlot>,
        ready: std::sync::mpsc::SyncSender<io::Result<()>>,
    ) {
        // SAFETY: null requests the module handle for this executable.
        let module = unsafe { GetModuleHandleW(null()) };
        if module.is_null() {
            let _ = ready.send(Err(io::Error::last_os_error()));
            return;
        }
        let class_name = wide("LiminaAgentClipboard");
        let title = wide("Limina clipboard listener");
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module,
            lpszClassName: class_name.as_ptr(),
            ..WNDCLASSW::default()
        };
        // SAFETY: `class` points to a valid, NUL-terminated window class.
        let atom = unsafe { RegisterClassW(&class) };
        if atom == 0 {
            let _ = ready.send(Err(io::Error::last_os_error()));
            return;
        }
        // SAFETY: the class is registered and all pointers are valid for the
        // duration of the call.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                module,
                null(),
            )
        };
        if hwnd.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: the class was registered above and no windows remain.
            unsafe {
                let _ = UnregisterClassW(class_name.as_ptr(), module);
            }
            let _ = ready.send(Err(error));
            return;
        }
        let state = Box::into_raw(Box::new(WorkerState {
            gate,
            events,
            writes,
        }));
        // SAFETY: `hwnd` is a live window created above; `state` is leaked
        // into it and reclaimed during window teardown.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state as isize);
        }
        // SAFETY: `hwnd` is a valid clipboard window created above.
        if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
            let error = io::Error::last_os_error();
            // SAFETY: this window owns `state`; teardown is paired with the
            // registration and raw allocation above.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(state));
                let _ = RemoveClipboardFormatListener(hwnd);
                let _ = DestroyWindow(hwnd);
                let _ = UnregisterClassW(class_name.as_ptr(), module);
            }
            let _ = ready.send(Err(error));
            return;
        }
        hwnd_slot.store(hwnd as isize, Ordering::SeqCst);
        let _ = ready.send(Ok(()));

        let mut message = MSG::default();
        loop {
            // SAFETY: `message` is valid writable storage for this thread.
            let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
            if result <= 0 {
                break;
            }
            // SAFETY: the message came from this thread's queue and is valid.
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        // SAFETY: this thread owns the window and the raw `state` pointer;
        // teardown releases both exactly once.
        unsafe {
            let _ = RemoveClipboardFormatListener(hwnd);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(class_name.as_ptr(), module);
            drop(Box::from_raw(state));
        }
    }

    pub(crate) struct WindowsClipboard {
        hwnd: Arc<AtomicIsize>,
        writes: Option<Arc<LatestSlot>>,
        thread: Option<JoinHandle<()>>,
    }

    impl WindowsClipboard {
        pub(crate) fn start() -> io::Result<(Self, watch::Receiver<Option<ClipboardPayload>>)> {
            let (events_tx, events_rx) = watch::channel::<Option<ClipboardPayload>>(None);
            let hwnd = Arc::new(AtomicIsize::new(0));
            let gate = Arc::new(Mutex::new(SequenceGate::default()));
            let writes = Arc::new(LatestSlot::default());
            let worker_writes = Arc::clone(&writes);
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
            let worker_hwnd = Arc::clone(&hwnd);
            let thread = match thread::Builder::new()
                .name("limina-clipboard".to_owned())
                .spawn(move || {
                    run_worker(worker_hwnd, gate, events_tx, worker_writes, ready_tx);
                }) {
                Ok(thread) => thread,
                Err(err) => return Err(io::Error::other(err)),
            };
            match ready_rx.recv() {
                Ok(Ok(())) => Ok((
                    Self {
                        hwnd,
                        writes: Some(writes),
                        thread: Some(thread),
                    },
                    events_rx,
                )),
                Ok(Err(err)) => {
                    let _ = thread.join();
                    Err(err)
                }
                Err(_) => {
                    let _ = thread.join();
                    Err(io::Error::other("clipboard listener failed to start"))
                }
            }
        }

        pub(crate) fn write_payload(&self, payload: ClipboardPayload) -> io::Result<()> {
            match &payload {
                ClipboardPayload::Text(text) => {
                    if text.is_empty() || text.len() > CLIPBOARD_MAX_BYTES || text.contains('\0') {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "clipboard text is empty, contains NUL, or exceeds the size limit",
                        ));
                    }
                }
                ClipboardPayload::ImagePng(png) => {
                    if png.is_empty() || png.len() > CLIPBOARD_MAX_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "clipboard image is empty or exceeds the size limit",
                        ));
                    }
                    validate_png_bounds(png)
                        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
                }
            }
            let Some(writes) = self.writes.as_ref() else {
                return Err(io::Error::other("clipboard writer stopped"));
            };
            let hwnd = self.hwnd.load(Ordering::SeqCst);
            if hwnd == 0 {
                return Err(io::Error::other("clipboard listener unavailable"));
            }
            writes.replace(payload);
            // SAFETY: `hwnd` was published by the worker thread and remains
            // valid until `stop` joins it.
            if unsafe { PostMessageW(hwnd as HWND, WM_APP_CLIPBOARD_WRITE, 0, 0) } == 0 {
                let _ = writes.take();
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(crate) fn stop(&mut self) {
            self.writes.take();
            if let Some(thread) = self.thread.take() {
                let hwnd = self.hwnd.load(Ordering::SeqCst);
                if hwnd != 0 {
                    // SAFETY: the worker thread still owns this live window
                    // until it processes WM_CLOSE and joins.
                    unsafe {
                        let _ = PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
                    }
                }
                let _ = thread.join();
            }
        }
    }

    impl Drop for WindowsClipboard {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(windows)]
pub(crate) use windows_backend::WindowsClipboard;

#[cfg(windows)]
async fn connect_control(socket: &Path) -> io::Result<limina_ipc::ControlClient> {
    super::windows::control::connect(socket)
        .await
        .map(|(client, _)| client)
}

#[cfg(not(windows))]
async fn connect_control(socket: &Path) -> io::Result<limina_ipc::ControlClient> {
    limina_ipc::connect(socket).await
}

async fn control_client(socket: &Path, timeout: Duration) -> io::Result<limina_ipc::ControlClient> {
    let mut client = with_timeout(timeout, connect_control(socket)).await?;
    let hello = with_timeout(timeout, client.handshake(env!("CARGO_PKG_VERSION"))).await?;
    if !hello.ok {
        return Err(io::Error::other(format!(
            "node rejected version handshake: {}",
            hello.message
        )));
    }
    Ok(client)
}

async fn query_clipboard_enabled(socket: &Path) -> io::Result<bool> {
    let mut client = control_client(socket, CONTROL_IO_TIMEOUT).await?;
    with_timeout(CONTROL_IO_TIMEOUT, client.write_json_line(&Command::Status)).await?;
    let mut line = String::new();
    let read = with_timeout(CONTROL_IO_TIMEOUT, client.read_line(&mut line)).await?;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "node closed the clipboard status connection",
        ));
    }
    let reply: Reply = serde_json::from_str(line.trim_end())?;
    if !reply.ok {
        return Err(io::Error::other(format!(
            "node rejected clipboard status query: {}",
            reply.message
        )));
    }
    let status = reply.status.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "node status reply carried no status",
        )
    })?;
    Ok(status.clipboard_enabled)
}

async fn wait_until_clipboard_enabled(socket: &Path, poll: Duration) {
    let mut reported_disabled = false;
    loop {
        match query_clipboard_enabled(socket).await {
            Ok(true) => return,
            Ok(false) => {
                if !reported_disabled {
                    tracing::debug!(
                        "node clipboard sharing is disabled; not starting Windows clipboard listener"
                    );
                    reported_disabled = true;
                }
            }
            Err(err) => {
                tracing::debug!(%err, "Windows clipboard status query failed; retrying");
            }
        }
        tokio::time::sleep(poll).await;
    }
}

struct LocalSendFailure {
    error: io::Error,
    offer_sent: bool,
}

async fn send_local_messages_tracked(
    socket: &Path,
    messages: &[ClipboardMessage],
    timeout: Duration,
) -> Result<(), LocalSendFailure> {
    let mut client = control_client(socket, timeout)
        .await
        .map_err(|error| LocalSendFailure {
            error,
            offer_sent: false,
        })?;
    let mut offer_sent = false;
    let mut line = String::new();
    for message in messages {
        // An Offer write can be delivered to the node even if the client-side
        // write/flush times out. Mark it sent before attempting the write so a
        // retry conservatively cancels the possibly-live transfer.
        if matches!(message, ClipboardMessage::Offer(_)) {
            offer_sent = true;
        }
        with_timeout(
            timeout,
            client.write_json_line(&Command::ClipboardLocal {
                message: message.clone(),
            }),
        )
        .await
        .map_err(|error| LocalSendFailure { error, offer_sent })?;
        line.clear();
        let read = with_timeout(timeout, client.read_line(&mut line))
            .await
            .map_err(|error| LocalSendFailure { error, offer_sent })?;
        if read == 0 {
            return Err(LocalSendFailure {
                error: io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "node closed the clipboard control connection",
                ),
                offer_sent,
            });
        }
        let reply: Reply =
            serde_json::from_str(line.trim_end()).map_err(|error| LocalSendFailure {
                error: error.into(),
                offer_sent,
            })?;
        if !reply.ok {
            return Err(LocalSendFailure {
                error: io::Error::other(format!(
                    "node rejected local clipboard message: {}",
                    reply.message
                )),
                offer_sent,
            });
        }
        if matches!(message, ClipboardMessage::Chunk(_)) {
            tokio::time::sleep(CLIPBOARD_CHUNK_PACING).await;
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
async fn send_local_messages(
    socket: &Path,
    messages: &[ClipboardMessage],
    timeout: Duration,
) -> io::Result<()> {
    send_local_messages_tracked(socket, messages, timeout)
        .await
        .map_err(|failure| failure.error)
}

#[cfg(any(windows, test))]
fn next_distinct_transfer_id(
    next_transfer_id: &mut impl FnMut() -> io::Result<[u8; 16]>,
    previous: Option<[u8; 16]>,
) -> io::Result<[u8; 16]> {
    for _ in 0..8 {
        let transfer_id = next_transfer_id()?;
        if previous != Some(transfer_id) {
            return Ok(transfer_id);
        }
    }
    Err(io::Error::other(
        "clipboard transfer id generator repeatedly reused an old id",
    ))
}

#[cfg(any(windows, test))]
const CLIPBOARD_CANCEL_ATTEMPTS: usize = 3;
#[cfg(any(windows, test))]
const CLIPBOARD_ECHO_WAIT_MARGIN: Duration = Duration::from_millis(100);

#[cfg(any(windows, test))]
async fn send_cancel_before_retry<F, Fut>(
    send_messages: &mut F,
    transfer_id: [u8; 16],
    delay: Duration,
) -> bool
where
    F: FnMut(Vec<ClipboardMessage>) -> Fut,
    Fut: Future<Output = Result<(), LocalSendFailure>>,
{
    let cancel = vec![ClipboardMessage::Cancel {
        transfer_id,
        reason: "local clipboard send retry".to_owned(),
    }];
    for attempt in 0..CLIPBOARD_CANCEL_ATTEMPTS {
        match send_messages(cancel.clone()).await {
            Ok(()) => return true,
            Err(failure) => {
                tracing::debug!(
                    %failure.error,
                    attempt = attempt + 1,
                    "clipboard cancel before retry failed"
                );
                if attempt + 1 < CLIPBOARD_CANCEL_ATTEMPTS && !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
    false
}

#[cfg(any(windows, test))]
async fn send_local_payload_attempts<F, Fut, G>(
    payload: ClipboardPayload,
    attempts: usize,
    delay: Duration,
    next_transfer_id: G,
    send_messages: F,
) -> io::Result<()>
where
    G: FnMut() -> io::Result<[u8; 16]>,
    F: FnMut(Vec<ClipboardMessage>) -> Fut,
    Fut: Future<Output = Result<(), LocalSendFailure>>,
{
    send_local_payload_attempts_with_echo_ttl(
        payload,
        attempts,
        delay,
        limina_proto::CLIPBOARD_ECHO_TTL,
        next_transfer_id,
        send_messages,
    )
    .await
}

#[cfg(any(windows, test))]
async fn send_local_payload_attempts_with_echo_ttl<F, Fut, G>(
    payload: ClipboardPayload,
    attempts: usize,
    delay: Duration,
    echo_ttl: Duration,
    mut next_transfer_id: G,
    mut send_messages: F,
) -> io::Result<()>
where
    G: FnMut() -> io::Result<[u8; 16]>,
    F: FnMut(Vec<ClipboardMessage>) -> Fut,
    Fut: Future<Output = Result<(), LocalSendFailure>>,
{
    let mut previous_id = None;
    for attempt in 0..attempts {
        let transfer_id = next_distinct_transfer_id(&mut next_transfer_id, previous_id)?;
        previous_id = Some(transfer_id);
        let messages = match &payload {
            ClipboardPayload::Text(text) => local_text_messages(text, transfer_id),
            ClipboardPayload::ImagePng(png) => local_image_messages(png, transfer_id),
        }
        .map_err(|message| io::Error::new(io::ErrorKind::InvalidInput, message))?;
        match send_messages(messages).await {
            Ok(()) => return Ok(()),
            Err(failure) => {
                if attempt + 1 >= attempts {
                    return Err(failure.error);
                }
                if failure.offer_sent {
                    let canceled =
                        send_cancel_before_retry(&mut send_messages, transfer_id, delay).await;
                    if !canceled {
                        // Without a confirmed Cancel the old Offer may still be
                        // inside the node's echo-suppression window, where a
                        // fresh transfer id with the same payload hash would be
                        // silently dropped while the control reply still says
                        // "queued". Wait past that window before retrying.
                        let wait = echo_ttl.saturating_add(CLIPBOARD_ECHO_WAIT_MARGIN);
                        tracing::debug!(
                            ?wait,
                            "clipboard cancel could not be sent; waiting past echo window before retry"
                        );
                        tokio::time::sleep(wait).await;
                    }
                }
                tracing::debug!(%failure.error, "clipboard send failed; retrying");
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
    Err(io::Error::other("clipboard send exhausted retries"))
}

#[cfg(windows)]
async fn send_local_payload(socket: &Path, payload: ClipboardPayload) {
    let socket_path = socket.to_path_buf();
    let result =
        send_local_payload_attempts(
            payload,
            2,
            Duration::from_millis(250),
            || {
                let mut transfer_id = [0u8; 16];
                getrandom::getrandom(&mut transfer_id).map_err(|error| {
                    io::Error::other(format!(
                        "Windows clipboard transfer id generation failed: {error}"
                    ))
                })?;
                Ok(transfer_id)
            },
            move |messages| {
                let socket_path = socket_path.clone();
                async move {
                    send_local_messages_tracked(&socket_path, &messages, CONTROL_IO_TIMEOUT).await
                }
            },
        )
        .await;
    if let Err(error) = result {
        tracing::debug!(%error, "Windows clipboard send failed");
    }
}

async fn subscribe_once(
    socket: &Path,
    remote_tx: &tokio::sync::mpsc::Sender<ClipboardPayload>,
    io_timeout: Duration,
    event_timeout: Duration,
) -> io::Result<bool> {
    let mut client = control_client(socket, io_timeout).await?;
    with_timeout(
        io_timeout,
        client.write_json_line(&Command::ClipboardSubscribe),
    )
    .await?;
    let mut line = String::new();
    let read = with_timeout(io_timeout, client.read_line(&mut line)).await?;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "node closed the clipboard subscription",
        ));
    }
    let reply: Reply = serde_json::from_str(line.trim_end())?;
    if !reply.ok {
        return Err(io::Error::other(format!(
            "node rejected clipboard subscription: {}",
            reply.message
        )));
    }
    let mut assembler = ClipboardAssembler::default();
    loop {
        line.clear();
        let read = with_timeout(event_timeout, client.read_line(&mut line)).await?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "node closed the clipboard subscription",
            ));
        }
        let event: ClipboardEvent = serde_json::from_str(line.trim_end())?;
        match event {
            ClipboardEvent::Legacy { message } => {
                if let Some(payload) = assembler.observe(message)
                    && remote_tx.send(payload).await.is_err()
                {
                    return Ok(false);
                }
            }
            ClipboardEvent::BulkServeRequest { transfer_id, .. } => {
                if let Ok(mut control) = control_client(socket, CONTROL_IO_TIMEOUT).await {
                    let _ = with_timeout(
                        CONTROL_IO_TIMEOUT,
                        control.write_json_line(&Command::CancelTransfer { transfer_id }),
                    )
                    .await;
                }
            }
            ClipboardEvent::Shutdown => return Ok(true),
        }
    }
}

#[cfg(windows)]
async fn subscription_loop(
    socket: PathBuf,
    remote_tx: tokio::sync::mpsc::Sender<ClipboardPayload>,
) {
    loop {
        match subscribe_once(
            &socket,
            &remote_tx,
            CONTROL_IO_TIMEOUT,
            SUBSCRIBE_IDLE_TIMEOUT,
        )
        .await
        {
            Ok(true) => return,
            Ok(false) => {}
            Err(err) => {
                tracing::debug!(%err, "Windows clipboard subscription interrupted; reconnecting");
                if err.kind() != io::ErrorKind::TimedOut {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

#[cfg(windows)]
pub(crate) async fn run(socket: PathBuf) {
    wait_until_clipboard_enabled(&socket, CLIPBOARD_STATUS_POLL).await;
    let (clipboard, mut local_events) = loop {
        match WindowsClipboard::start() {
            Ok(value) => break value,
            Err(err) => {
                tracing::debug!(%err, "Windows clipboard listener failed; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    };
    let sender_socket = socket.clone();
    tokio::spawn(async move {
        while let Some(payload) = next_local_event(&mut local_events).await {
            send_local_payload(&sender_socket, payload).await;
        }
    });
    let (remote_tx, mut remote_rx) = tokio::sync::mpsc::channel::<ClipboardPayload>(8);
    tokio::spawn(subscription_loop(socket, remote_tx));
    while let Some(payload) = remote_rx.recv().await {
        if let Err(err) = clipboard.write_payload(payload) {
            tracing::debug!(%err, "Windows clipboard write failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_gate_suppresses_remote_write_echo_and_duplicates() {
        let mut gate = SequenceGate::default();
        gate.suppress_next(42);
        assert!(!gate.should_emit(42));
        assert!(!gate.should_emit(42));
        assert!(gate.should_emit(43));
        assert!(!gate.should_emit(43));
        assert!(gate.should_emit(44));
    }

    #[test]
    fn local_text_messages_are_bounded_and_valid() {
        let text = "hello clipboard";
        let messages = local_text_messages(text, [7; 16]).expect("messages");
        assert!(matches!(messages.first(), Some(ClipboardMessage::Offer(_))));
        assert!(matches!(
            messages.last(),
            Some(ClipboardMessage::Complete { .. })
        ));
        assert!(messages.iter().all(ClipboardMessage::validate));
        assert!(local_text_messages("", [1; 16]).is_err());
        assert!(local_text_messages("a\0b", [1; 16]).is_err());
    }

    #[test]
    fn assembler_accepts_complete_text_and_rejects_bad_hash_or_order() {
        let messages = local_text_messages("clipboard text", [9; 16]).expect("messages");
        let mut assembler = ClipboardAssembler::default();
        let mut payload = None;
        for message in messages.clone() {
            payload = assembler.observe(message).or(payload);
        }
        assert_eq!(
            payload,
            Some(ClipboardPayload::Text("clipboard text".to_owned()))
        );

        let mut bad = ClipboardAssembler::default();
        let mut messages = messages;
        if let ClipboardMessage::Offer(offer) = &mut messages[0] {
            offer.sha256[0] ^= 1;
        }
        for message in messages {
            assert!(bad.observe(message).is_none());
        }
    }

    #[test]
    fn assembler_rejects_out_of_order_and_non_text_messages() {
        let messages = local_text_messages("hello", [3; 16]).expect("messages");
        let mut assembler = ClipboardAssembler::default();
        assert!(assembler.observe(messages[2].clone()).is_none());
        assert!(assembler.observe(messages[0].clone()).is_none());
        assert!(assembler.observe(messages[2].clone()).is_none());
    }

    fn sample_rgba(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    (x * 31 + y * 17) as u8,
                    (x * 11 + y * 47 + 5) as u8,
                    (x * 7 + y * 3 + 9) as u8,
                    (x * 13 + y * 19 + 40) as u8,
                ]);
            }
        }
        rgba
    }

    fn fake_png_header(width: u32, height: u32) -> Vec<u8> {
        let mut header = Vec::with_capacity(33);
        header.extend_from_slice(&PNG_SIGNATURE);
        header.extend_from_slice(&13u32.to_be_bytes());
        header.extend_from_slice(b"IHDR");
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, 6, 0, 0, 0]);
        header.extend_from_slice(&[0; 4]);
        header
    }

    fn dib_header(
        width: i32,
        height: i32,
        bit_count: u16,
        compression: u32,
        header_size: u32,
    ) -> Vec<u8> {
        let mut header = vec![0u8; 40];
        header[0..4].copy_from_slice(&header_size.to_le_bytes());
        header[4..8].copy_from_slice(&width.to_le_bytes());
        header[8..12].copy_from_slice(&height.to_le_bytes());
        header[12..14].copy_from_slice(&1u16.to_le_bytes());
        header[14..16].copy_from_slice(&bit_count.to_le_bytes());
        header[16..20].copy_from_slice(&compression.to_le_bytes());
        header
    }

    #[test]
    fn png_encode_decode_roundtrip_and_bounds() {
        let width = 3u32;
        let rgba = sample_rgba(width, 2);
        let png = encode_png_rgba(width, 2, &rgba).expect("encode PNG");
        assert_eq!(validate_png_bounds(&png).expect("PNG bounds"), (width, 2));
        let decoded = decode_png_rgba(&png).expect("decode PNG");
        assert_eq!(
            decoded,
            DecodedImage {
                width,
                height: 2,
                rgba: rgba.clone(),
            }
        );

        assert!(encode_png_rgba(0, 1, &[]).is_err());
        assert!(encode_png_rgba(1, 0, &[]).is_err());
        assert!(encode_png_rgba(MAX_IMAGE_DIMENSION + 1, 1, &[]).is_err());
        assert!(encode_png_rgba(1, 1, &[0; 3]).is_err());
        assert!(encode_png_rgba(4097, 4096, &[]).is_err());

        assert!(decode_png_rgba(&[]).is_err());
        assert!(decode_png_rgba(&png[..10]).is_err());
        let mut truncated = png.clone();
        truncated.truncate(40);
        assert!(decode_png_rgba(&truncated).is_err());
        let oversized = fake_png_header(MAX_IMAGE_DIMENSION + 1, 1);
        assert!(validate_png_bounds(&oversized).is_err());
        assert!(decode_png_rgba(&oversized).is_err());
        let too_many_pixels = fake_png_header(5000, 5000);
        assert!(decode_png_rgba(&too_many_pixels).is_err());
        assert!(decode_png_rgba(b"not a png").is_err());
    }

    #[test]
    fn dib_roundtrip_and_24_bpp_conversion() {
        let (width, height) = (3u32, 2u32);
        let rgba = sample_rgba(width, height);
        let dib = encode_dib_from_rgba(width, height, &rgba).expect("encode DIB");
        assert_eq!(dib.len(), 40 + (width * height * 4) as usize);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().unwrap()), 40);
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().unwrap()), 3);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(dib[12..14].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().unwrap()), 32);
        assert_eq!(u32::from_le_bytes(dib[16..20].try_into().unwrap()), 0);
        let decoded = decode_dib_to_rgba(&dib).expect("decode DIB");
        assert_eq!(
            decoded,
            DecodedImage {
                width,
                height,
                rgba: rgba.clone(),
            }
        );
        let png = dib_to_png(&dib).expect("DIB to PNG");
        assert_eq!(
            decode_png_rgba(&png).expect("decode converted PNG").rgba,
            rgba
        );

        let mut dib24 = dib_header(2, 1, 24, 0, 40);
        dib24.extend_from_slice(&[10, 20, 30, 40, 50, 60, 0, 0]);
        let image = decode_dib_to_rgba(&dib24).expect("decode 24 bpp DIB");
        assert_eq!(
            image,
            DecodedImage {
                width: 2,
                height: 1,
                rgba: vec![30, 20, 10, 255, 60, 50, 40, 255],
            }
        );

        let opaque32 = {
            let mut dib = dib_header(1, 1, 32, 0, 40);
            dib.extend_from_slice(&[1, 2, 3, 0]);
            decode_dib_to_rgba(&dib).expect("decode opaque 32 bpp DIB")
        };
        assert_eq!(opaque32.rgba, vec![3, 2, 1, 255]);

        assert!(encode_dib_from_rgba(0, 1, &[]).is_err());
        assert!(encode_dib_from_rgba(MAX_IMAGE_DIMENSION + 1, 1, &[]).is_err());
        assert!(encode_dib_from_rgba(1, 1, &[0; 3]).is_err());
    }

    #[test]
    fn dib_rejects_malformed_short_and_oversized_headers() {
        assert!(decode_dib_to_rgba(&[]).is_err());
        assert!(decode_dib_to_rgba(&[0; 39]).is_err());
        let valid_header = dib_header(2, 2, 32, 0, 40);
        assert!(decode_dib_to_rgba(&valid_header).is_err());
        assert!(dib_to_png(&valid_header).is_err());
        assert!(decode_dib_to_rgba(&dib_header(2, 2, 32, 0, 0)).is_err());
        assert!(decode_dib_to_rgba(&dib_header(2, 2, 32, 0, 100)).is_err());
        assert!(decode_dib_to_rgba(&dib_header(0, 2, 32, 0, 40)).is_err());
        assert!(decode_dib_to_rgba(&dib_header(-2, 2, 32, 0, 40)).is_err());
        assert!(decode_dib_to_rgba(&dib_header(i32::MIN, 2, 32, 0, 40)).is_err());
        assert!(decode_dib_to_rgba(&dib_header(2, 0, 32, 0, 40)).is_err());
        assert!(decode_dib_to_rgba(&dib_header(2, i32::MIN, 32, 0, 40)).is_err());
        assert!(decode_dib_to_rgba(&dib_header(2, 2, 16, 0, 40)).is_err());
        assert!(decode_dib_to_rgba(&dib_header(2, 2, 32, 3, 40)).is_err());
        assert!(
            decode_dib_to_rgba(&dib_header(MAX_IMAGE_DIMENSION as i32 + 1, 1, 32, 0, 40)).is_err()
        );
        let mut too_many_pixels = dib_header(5000, 5000, 32, 0, 40);
        too_many_pixels.extend_from_slice(&[0; 16]);
        assert!(decode_dib_to_rgba(&too_many_pixels).is_err());
    }

    #[test]
    fn local_image_messages_roundtrip_through_assembler() {
        let rgba = sample_rgba(3, 2);
        let png = encode_png_rgba(3, 2, &rgba).expect("encode PNG");
        let messages = local_image_messages(&png, [11; 16]).expect("image messages");
        assert!(messages.iter().all(ClipboardMessage::validate));
        match &messages[0] {
            ClipboardMessage::Offer(offer) => {
                assert_eq!(offer.kind, ClipboardKind::Image);
                assert_eq!(offer.mime, "image/png");
                assert!(offer.mimes.iter().any(|mime| mime == "image/png"));
                assert!(offer.files.is_empty());
            }
            _ => panic!("expected clipboard offer"),
        }
        let mut assembler = ClipboardAssembler::default();
        let mut payload = None;
        for message in messages {
            payload = assembler.observe(message).or(payload);
        }
        assert_eq!(payload, Some(ClipboardPayload::ImagePng(png)));

        assert!(local_image_messages(&[], [1; 16]).is_err());
        assert!(local_image_messages(b"not a png", [1; 16]).is_err());
        let oversized = fake_png_header(MAX_IMAGE_DIMENSION + 1, 1);
        assert!(local_image_messages(&oversized, [1; 16]).is_err());
    }

    #[test]
    fn assembler_rejects_oversized_and_mismatched_images() {
        let rgba = sample_rgba(2, 2);
        let png = encode_png_rgba(2, 2, &rgba).expect("encode PNG");
        let messages = local_image_messages(&png, [13; 16]).expect("image messages");

        let mut bad_hash = ClipboardAssembler::default();
        let mut changed = messages.clone();
        if let ClipboardMessage::Offer(offer) = &mut changed[0] {
            offer.sha256[0] ^= 1;
        }
        for message in changed {
            assert!(bad_hash.observe(message).is_none());
        }

        let mut bad_total = ClipboardAssembler::default();
        let mut changed = messages.clone();
        if let ClipboardMessage::Offer(offer) = &mut changed[0] {
            offer.total += 1;
        }
        for message in changed {
            assert!(bad_total.observe(message).is_none());
        }

        let mut wrong_mime = ClipboardAssembler::default();
        let mut changed = messages.clone();
        if let ClipboardMessage::Offer(offer) = &mut changed[0] {
            offer.mime = "text/plain".to_owned();
        }
        for message in changed {
            assert!(wrong_mime.observe(message).is_none());
        }

        let mut sensitive = ClipboardAssembler::default();
        let mut changed = messages.clone();
        if let ClipboardMessage::Offer(offer) = &mut changed[0] {
            offer.mimes.push("x-kde-passwordmanagerhint".to_owned());
        }
        for message in changed {
            assert!(sensitive.observe(message).is_none());
        }

        let mut oversized = ClipboardAssembler::default();
        let mut changed = messages;
        if let ClipboardMessage::Offer(offer) = &mut changed[0] {
            offer.total = (CLIPBOARD_MAX_BYTES + 1) as u32;
        }
        for message in changed {
            assert!(oversized.observe(message).is_none());
        }

        let bad_payload = b"not a png";
        let bad_messages = local_payload_messages(
            bad_payload,
            [14; 16],
            ClipboardKind::Image,
            "image/png",
            vec!["image/png".to_owned()],
        );
        let mut bad_png = ClipboardAssembler::default();
        let mut payload = None;
        for message in bad_messages {
            payload = bad_png.observe(message).or(payload);
        }
        assert!(payload.is_none());
    }

    #[test]
    fn assembler_rejects_files_offers() {
        use limina_proto::ClipboardFile;

        // File clipboard transfer is intentionally not implemented: CF_HDROP
        // path/base-name handling, traversal defenses, and file content
        // semantics are unresolved, so Files offers must never be accepted.
        let payload = b"hello";
        let transfer_id = [15; 16];
        let files_messages = vec![
            ClipboardMessage::Offer(ClipboardOffer {
                transfer_id,
                origin: PeerId([0; 16]),
                kind: ClipboardKind::Files,
                mime: "text/plain".to_owned(),
                mimes: vec!["text/plain".to_owned()],
                total: payload.len() as u32,
                sha256: clipboard_sha256(payload),
                files: vec![ClipboardFile {
                    name: "secret.txt".to_owned(),
                    size: payload.len() as u64,
                }],
            }),
            ClipboardMessage::Chunk(ClipboardChunk {
                transfer_id,
                offset: 0,
                data: payload.to_vec(),
            }),
            ClipboardMessage::Complete { transfer_id },
        ];
        assert!(files_messages[0].validate());
        let mut assembler = ClipboardAssembler::default();
        for message in files_messages {
            assert!(assembler.observe(message).is_none());
        }
        assert!(assembler.pending.is_empty());

        let empty_files_offer = ClipboardMessage::Offer(ClipboardOffer {
            transfer_id: [16; 16],
            origin: PeerId([0; 16]),
            kind: ClipboardKind::Files,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/plain".to_owned()],
            total: payload.len() as u32,
            sha256: clipboard_sha256(payload),
            files: Vec::new(),
        });
        assert!(assembler.observe(empty_files_offer).is_none());
        assert!(assembler.pending.is_empty());

        let mut text_with_files = local_text_messages("hello", [17; 16]).expect("text messages");
        if let ClipboardMessage::Offer(offer) = &mut text_with_files[0] {
            offer.files.push(ClipboardFile {
                name: "secret.txt".to_owned(),
                size: 5,
            });
        }
        assert!(assembler.observe(text_with_files[0].clone()).is_none());
        assert!(assembler.pending.is_empty());
    }

    #[derive(Default)]
    struct RetryTestTransport {
        assembler: ClipboardAssembler,
        received: Vec<ClipboardMessage>,
        payload: Option<ClipboardPayload>,
        attempts: usize,
    }

    #[derive(Default)]
    struct DedupeRetryNode {
        dedupe: limina_proto::ClipboardDedupe,
        dedupe_window: Option<Duration>,
        last_offer_at: Option<std::time::Instant>,
        active: HashMap<[u8; 16], [u8; 32]>,
        assembler: ClipboardAssembler,
        payload: Option<ClipboardPayload>,
        offers: Vec<[u8; 16]>,
        cancels: Vec<[u8; 16]>,
    }

    impl DedupeRetryNode {
        fn apply(&mut self, message: ClipboardMessage) {
            match message {
                ClipboardMessage::Offer(offer) => {
                    self.offers.push(offer.transfer_id);
                    if self.active.contains_key(&offer.transfer_id) {
                        return;
                    }
                    let now = std::time::Instant::now();
                    if let (Some(window), Some(last)) = (self.dedupe_window, self.last_offer_at)
                        && now.saturating_duration_since(last) > window
                    {
                        self.dedupe.clear();
                    }
                    self.last_offer_at = Some(now);
                    if !self.dedupe.observe_at(&offer, now) {
                        // The real control command still replies ok: queued;
                        // the coordinator silently drops the echoed Offer.
                        return;
                    }
                    self.active.insert(offer.transfer_id, offer.sha256);
                    let _ = self.assembler.observe(ClipboardMessage::Offer(offer));
                }
                ClipboardMessage::Cancel { transfer_id, .. } => {
                    self.cancels.push(transfer_id);
                    if let Some(hash) = self.active.remove(&transfer_id) {
                        self.dedupe.forget_echo_for_transfer(transfer_id, hash);
                    }
                }
                ClipboardMessage::Chunk(chunk) => {
                    if !self.active.contains_key(&chunk.transfer_id) {
                        return;
                    }
                    if let Some(payload) = self.assembler.observe(ClipboardMessage::Chunk(chunk)) {
                        self.payload = Some(payload);
                    }
                }
                ClipboardMessage::Complete { transfer_id } => {
                    if self.active.remove(&transfer_id).is_none() {
                        return;
                    }
                    if let Some(payload) = self
                        .assembler
                        .observe(ClipboardMessage::Complete { transfer_id })
                    {
                        self.payload = Some(payload);
                    }
                }
            }
        }
    }

    #[derive(Default)]
    struct DedupeRetryState {
        node: DedupeRetryNode,
        payload_attempts: usize,
        cancel_send_attempts: usize,
        cancel_failures_remaining: usize,
        timeout_after_first_offer: bool,
    }

    impl DedupeRetryState {
        #[expect(
            clippy::panic_in_result_fn,
            reason = "test double asserts protocol invariant before returning simulated failure"
        )]
        fn send(&mut self, messages: Vec<ClipboardMessage>) -> Result<(), LocalSendFailure> {
            if messages.len() == 1 && matches!(messages[0], ClipboardMessage::Cancel { .. }) {
                self.cancel_send_attempts += 1;
                if self.cancel_failures_remaining > 0 {
                    self.cancel_failures_remaining -= 1;
                    return Err(LocalSendFailure {
                        error: io::Error::other("injected cancel send failure"),
                        offer_sent: false,
                    });
                }
                self.node
                    .apply(messages.into_iter().next().expect("cancel message"));
                return Ok(());
            }
            self.payload_attempts += 1;
            if self.timeout_after_first_offer && self.payload_attempts == 1 {
                let offer = messages.into_iter().next().expect("offer message");
                assert!(matches!(offer, ClipboardMessage::Offer(_)));
                // Delivered to the node, but the client-side write reported a
                // timeout before seeing the reply.
                self.node.apply(offer);
                return Err(LocalSendFailure {
                    error: io::Error::new(
                        io::ErrorKind::TimedOut,
                        "injected offer write timeout after delivery",
                    ),
                    offer_sent: true,
                });
            }
            for message in messages {
                self.node.apply(message);
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn offer_write_timeout_after_delivery_cancels_and_retries_same_hash() {
        let state = std::sync::Arc::new(std::sync::Mutex::new(DedupeRetryState {
            timeout_after_first_offer: true,
            ..Default::default()
        }));
        let mut ids = [[0x31u8; 16], [0x32u8; 16]].into_iter();
        let payload = ClipboardPayload::Text("uncertain offer".to_owned());
        let result = send_local_payload_attempts(
            payload.clone(),
            2,
            Duration::ZERO,
            || Ok::<_, io::Error>(ids.next().expect("transfer id")),
            {
                let state = state.clone();
                move |messages: Vec<ClipboardMessage>| {
                    let state = state.clone();
                    async move {
                        let mut state = state.lock().expect("transport state");
                        state.send(messages)
                    }
                }
            },
        )
        .await;
        assert!(result.is_ok(), "retry after cancel must succeed");
        let state = state.lock().expect("transport state");
        assert_eq!(state.payload_attempts, 2);
        assert_eq!(state.cancel_send_attempts, 1);
        assert_eq!(state.node.offers, vec![[0x31; 16], [0x32; 16]]);
        assert_eq!(state.node.cancels, vec![[0x31; 16]]);
        assert_eq!(state.node.payload, Some(payload));
        assert!(!state.node.active.contains_key(&[0x32; 16]));
    }

    #[tokio::test]
    async fn cancel_send_failure_retries_cancel_before_retry() {
        let state = std::sync::Arc::new(std::sync::Mutex::new(DedupeRetryState {
            timeout_after_first_offer: true,
            cancel_failures_remaining: 1,
            ..Default::default()
        }));
        let mut ids = [[0x41u8; 16], [0x42u8; 16]].into_iter();
        let payload = ClipboardPayload::Text("cancel retry".to_owned());
        let result = send_local_payload_attempts(
            payload.clone(),
            2,
            Duration::ZERO,
            || Ok::<_, io::Error>(ids.next().expect("transfer id")),
            {
                let state = state.clone();
                move |messages: Vec<ClipboardMessage>| {
                    let state = state.clone();
                    async move {
                        let mut state = state.lock().expect("transport state");
                        state.send(messages)
                    }
                }
            },
        )
        .await;
        assert!(result.is_ok(), "retried cancel must allow the retry offer");
        let state = state.lock().expect("transport state");
        assert_eq!(state.payload_attempts, 2);
        assert_eq!(state.cancel_send_attempts, 2);
        assert_eq!(state.node.offers, vec![[0x41; 16], [0x42; 16]]);
        assert_eq!(state.node.cancels, vec![[0x41; 16]]);
        assert_eq!(state.node.payload, Some(payload));
    }

    #[tokio::test]
    async fn persistent_cancel_failure_waits_past_echo_ttl_before_retry() {
        let echo_ttl = Duration::from_millis(100);
        let state = std::sync::Arc::new(std::sync::Mutex::new(DedupeRetryState {
            timeout_after_first_offer: true,
            cancel_failures_remaining: CLIPBOARD_CANCEL_ATTEMPTS,
            node: DedupeRetryNode {
                dedupe_window: Some(echo_ttl),
                ..Default::default()
            },
            ..Default::default()
        }));
        let mut ids = [[0x51u8; 16], [0x52u8; 16]].into_iter();
        let payload = ClipboardPayload::Text("echo expiry retry".to_owned());
        let started = std::time::Instant::now();
        let result = send_local_payload_attempts_with_echo_ttl(
            payload.clone(),
            2,
            Duration::ZERO,
            echo_ttl,
            || Ok::<_, io::Error>(ids.next().expect("transfer id")),
            {
                let state = state.clone();
                move |messages: Vec<ClipboardMessage>| {
                    let state = state.clone();
                    async move {
                        let mut state = state.lock().expect("transport state");
                        state.send(messages)
                    }
                }
            },
        )
        .await;
        assert!(
            result.is_ok(),
            "retry after waiting past the echo window must succeed"
        );
        assert!(
            started.elapsed() >= echo_ttl,
            "retry must wait past the echo suppression window"
        );
        let state = state.lock().expect("transport state");
        assert_eq!(state.payload_attempts, 2);
        assert_eq!(state.cancel_send_attempts, CLIPBOARD_CANCEL_ATTEMPTS);
        assert!(state.node.cancels.is_empty());
        assert_eq!(state.node.offers, vec![[0x51; 16], [0x52; 16]]);
        assert_eq!(state.node.payload, Some(payload));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn offer_write_failure_is_conservatively_marked_offer_sent() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("offer-write.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut byte = [0u8; 1];
            loop {
                stream.read_exact(&mut byte).await.expect("read hello");
                if byte[0] == b'\n' {
                    break;
                }
            }
            let reply =
                serde_json::to_string(&limina_ipc::Reply::ok("hello", None)).expect("hello reply");
            stream
                .write_all(reply.as_bytes())
                .await
                .expect("write hello reply");
            stream.write_all(b"\n").await.expect("write hello newline");
            stream.flush().await.expect("flush hello reply");
            let mut partial = [0u8; 32];
            let _ = stream.read(&mut partial).await;
            drop(stream);
        });
        let mut messages = local_text_messages("x", [0x61; 16]).expect("messages");
        if let ClipboardMessage::Offer(offer) = &mut messages[0] {
            offer.mime = "x".repeat(1024 * 1024);
        }
        let failure =
            send_local_messages_tracked(&path, &messages[..1], Duration::from_millis(500))
                .await
                .expect_err("closed reader must fail the Offer write");
        assert!(
            failure.offer_sent,
            "a failed Offer write attempt must conservatively mark offer_sent"
        );
        server.abort();
    }

    #[test]
    fn transfer_id_generation_never_reuses_previous_attempt_id() {
        let mut ids = [[7u8; 16], [7; 16], [8; 16]].into_iter();
        let mut next = || Ok::<_, io::Error>(ids.next().expect("transfer id"));
        let first = next_distinct_transfer_id(&mut next, None).expect("first id");
        let second = next_distinct_transfer_id(&mut next, Some(first)).expect("second id");
        assert_eq!(first, [7; 16]);
        assert_eq!(second, [8; 16]);
    }

    #[tokio::test]
    async fn local_send_retry_cancels_old_offer_and_reassembles_with_fresh_id() {
        let mut png = fake_png_header(1, 1);
        png.resize(png.len() + CLIPBOARD_CHUNK_BYTES, 0);
        let original = png.clone();
        let state = std::sync::Arc::new(std::sync::Mutex::new(RetryTestTransport::default()));
        let mut ids = [[0x11u8; 16], [0x22u8; 16]].into_iter();
        let result = send_local_payload_attempts(
            ClipboardPayload::ImagePng(png),
            2,
            Duration::ZERO,
            || Ok::<_, io::Error>(ids.next().expect("transfer id")),
            {
                let state = state.clone();
                move |messages: Vec<ClipboardMessage>| {
                    let state = state.clone();
                    async move {
                        let mut state = state.lock().expect("transport state");
                        if messages.len() == 1
                            && matches!(messages[0], ClipboardMessage::Cancel { .. })
                        {
                            let cancel = messages[0].clone();
                            state.received.push(cancel.clone());
                            let _ = state.assembler.observe(cancel);
                            return Ok(());
                        }
                        state.attempts += 1;
                        let mut offer_sent = false;
                        for (index, message) in messages.into_iter().enumerate() {
                            if state.attempts == 1 && index == 2 {
                                return Err(LocalSendFailure {
                                    error: io::Error::other("injected chunk failure"),
                                    offer_sent,
                                });
                            }
                            if matches!(message, ClipboardMessage::Offer(_)) {
                                offer_sent = true;
                            }
                            state.received.push(message.clone());
                            if let Some(payload) = state.assembler.observe(message) {
                                state.payload = Some(payload);
                            }
                        }
                        Ok(())
                    }
                }
            },
        )
        .await;
        assert!(result.is_ok(), "retry must succeed");
        let state = state.lock().expect("transport state");
        assert_eq!(state.attempts, 2);
        assert_eq!(state.payload, Some(ClipboardPayload::ImagePng(original)));
        let offer_ids: Vec<_> = state
            .received
            .iter()
            .filter_map(|message| match message {
                ClipboardMessage::Offer(offer) => Some(offer.transfer_id),
                _ => None,
            })
            .collect();
        assert_eq!(offer_ids, vec![[0x11; 16], [0x22; 16]]);
        assert_ne!(offer_ids[0], offer_ids[1]);
        assert!(matches!(
            state.received.get(2),
            Some(ClipboardMessage::Cancel { transfer_id, .. }) if *transfer_id == [0x11; 16]
        ));
        assert!(
            state.received[3..]
                .iter()
                .all(|message| message.transfer_id() == [0x22; 16])
        );
        assert!(state.assembler.pending.is_empty());
    }

    #[tokio::test]
    async fn local_send_retry_without_offer_uses_fresh_id_and_skips_cancel() {
        let state = std::sync::Arc::new(std::sync::Mutex::new(RetryTestTransport::default()));
        let mut ids = [[0xaau8; 16], [0xbb; 16]].into_iter();
        let result = send_local_payload_attempts(
            ClipboardPayload::Text("retry payload".to_owned()),
            2,
            Duration::ZERO,
            || Ok::<_, io::Error>(ids.next().expect("transfer id")),
            {
                let state = state.clone();
                move |messages: Vec<ClipboardMessage>| {
                    let state = state.clone();
                    async move {
                        let mut state = state.lock().expect("transport state");
                        assert!(
                            !messages
                                .iter()
                                .any(|message| matches!(message, ClipboardMessage::Cancel { .. })),
                            "retry without a sent offer must not cancel"
                        );
                        state.attempts += 1;
                        if state.attempts == 1 {
                            return Err(LocalSendFailure {
                                error: io::Error::other("injected connect failure"),
                                offer_sent: false,
                            });
                        }
                        for message in messages {
                            state.received.push(message.clone());
                            if let Some(payload) = state.assembler.observe(message) {
                                state.payload = Some(payload);
                            }
                        }
                        Ok(())
                    }
                }
            },
        )
        .await;
        assert!(result.is_ok());
        let state = state.lock().expect("transport state");
        assert_eq!(state.attempts, 2);
        assert_eq!(
            state.payload,
            Some(ClipboardPayload::Text("retry payload".to_owned()))
        );
        let offers: Vec<_> = state
            .received
            .iter()
            .filter_map(|message| match message {
                ClipboardMessage::Offer(offer) => Some(offer.transfer_id),
                _ => None,
            })
            .collect();
        assert_eq!(offers, vec![[0xbb; 16]]);
        assert!(
            state
                .received
                .iter()
                .all(|message| message.transfer_id() == [0xbb; 16])
        );
    }

    #[test]
    fn latest_slot_coalesces_remote_writes_while_writer_is_busy() {
        let slot = LatestSlot::default();
        slot.replace(ClipboardPayload::Text("first".to_owned()));
        assert_eq!(
            slot.take(),
            Some(ClipboardPayload::Text("first".to_owned()))
        );
        slot.replace(ClipboardPayload::Text("second".to_owned()));
        slot.replace(ClipboardPayload::Text("third".to_owned()));
        assert_eq!(
            slot.take(),
            Some(ClipboardPayload::Text("third".to_owned())),
            "latest remote text must survive while the writer is busy"
        );
        assert_eq!(slot.take(), None);
    }

    #[tokio::test]
    async fn local_event_channel_coalesces_to_latest_text() {
        let (tx, mut rx) = tokio::sync::watch::channel::<Option<ClipboardPayload>>(None);
        tx.send_replace(Some(ClipboardPayload::Text("first".to_owned())));
        tx.send_replace(Some(ClipboardPayload::Text("second".to_owned())));
        assert_eq!(
            next_local_event(&mut rx).await,
            Some(ClipboardPayload::Text("second".to_owned()))
        );
        tx.send_replace(Some(ClipboardPayload::Text("third".to_owned())));
        assert_eq!(
            next_local_event(&mut rx).await,
            Some(ClipboardPayload::Text("third".to_owned()))
        );
        drop(tx);
        assert_eq!(next_local_event(&mut rx).await, None);
    }

    #[tokio::test]
    async fn timeout_helper_bounds_a_stalled_exchange() {
        let started = std::time::Instant::now();
        let err = with_timeout(
            Duration::from_millis(20),
            std::future::pending::<io::Result<()>>(),
        )
        .await
        .expect_err("pending exchange must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_control_endpoint_times_out_send_local_messages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("stalled.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let server = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.expect("accept");
            std::future::pending::<()>().await;
        });
        let messages = local_text_messages("hello", [7; 16]).expect("messages");
        let started = std::time::Instant::now();
        let err = send_local_messages(&path, &messages, Duration::from_millis(50))
            .await
            .expect_err("stalled node must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stalled_subscription_event_stream_times_out() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("subscribe.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut buffer = [0u8; 512];
            let _ = stream.read(&mut buffer).await.expect("read subscribe");
            stream
                .write_all(b"{\"ok\":true,\"message\":\"clipboard subscribed\"}\n")
                .await
                .expect("write ack");
            stream.flush().await.expect("flush");
            std::future::pending::<()>().await;
        });
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let started = std::time::Instant::now();
        let err = subscribe_once(
            &path,
            &tx,
            Duration::from_millis(50),
            Duration::from_millis(50),
        )
        .await
        .expect_err("stalled event stream must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn status_query_reads_clipboard_enabled_flag() {
        for enabled in [false, true] {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = dir.path().join("control.sock");
            let mut listener = limina_ipc::bind(&path).await.expect("bind");
            let server = tokio::spawn(async move {
                let mut connection = listener.accept().await.expect("accept");
                let mut line = String::new();
                let _ = connection.read_line(&mut line).await.expect("read hello");
                connection
                    .write_json_line(&limina_ipc::Reply::ok("hello", None))
                    .await
                    .expect("write hello");
                line.clear();
                let _ = connection.read_line(&mut line).await.expect("read status");
                let reply = limina_ipc::Reply::ok(
                    "status",
                    Some(limina_ipc::Status {
                        clipboard_enabled: enabled,
                        ..Default::default()
                    }),
                );
                connection
                    .write_json_line(&reply)
                    .await
                    .expect("write status");
            });
            assert_eq!(
                query_clipboard_enabled(&path).await.expect("query status"),
                enabled
            );
            server.await.expect("status server");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clipboard_gate_waits_until_status_reports_enabled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("gate.sock");
        let mut listener = limina_ipc::bind(&path).await.expect("bind");
        let server = tokio::spawn(async move {
            for enabled in [false, true] {
                let mut connection = listener.accept().await.expect("accept");
                let mut line = String::new();
                let _ = connection.read_line(&mut line).await.expect("read hello");
                connection
                    .write_json_line(&limina_ipc::Reply::ok("hello", None))
                    .await
                    .expect("write hello");
                line.clear();
                let _ = connection.read_line(&mut line).await.expect("read status");
                let reply = limina_ipc::Reply::ok(
                    "status",
                    Some(limina_ipc::Status {
                        clipboard_enabled: enabled,
                        ..Default::default()
                    }),
                );
                connection
                    .write_json_line(&reply)
                    .await
                    .expect("write status");
            }
        });
        let started = std::time::Instant::now();
        wait_until_clipboard_enabled(&path, Duration::from_millis(10)).await;
        assert!(
            started.elapsed() >= Duration::from_millis(10),
            "disabled status must delay starting the clipboard listener"
        );
        let served = tokio::time::timeout(Duration::from_secs(1), server).await;
        assert!(
            served.is_ok(),
            "gate must query again after a disabled status"
        );
        served
            .expect("gate server timeout")
            .expect("gate server task");
    }
}
