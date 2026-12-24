//! Pure clipboard format conversions: CF_HTML, UTF-16 text, PNG, and CF_DIB.
//!
//! This module has no Win32 dependencies so every conversion can be tested
//! on any host. Windows clipboard code calls these functions only with
//! bounded, already-read byte buffers.

#![deny(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::string_slice,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::wildcard_enum_match_arm,
    clippy::multiple_unsafe_ops_per_block,
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason
)]

use std::io::{self, Cursor, Write};
use std::sync::Mutex;

use limina_proto::CLIPBOARD_CONTENT_MAX_BYTES;

pub const MAX_IMAGE_DIMENSION: u32 = 8192;
pub const MAX_IMAGE_PIXELS: usize = 16 * 1024 * 1024;
pub const MAX_DIB_BYTES: usize = MAX_IMAGE_PIXELS * 4 + 64 * 1024;

const PNG_SIGNATURE: [u8; 8] = *b"\x89PNG\r\n\x1a\n";
static IMAGE_DECODE_LOCK: Mutex<()> = Mutex::new(());
const DIB_HEADER_MIN_BYTES: usize = 40;
const DIB_HEADER_V4_BYTES: usize = 108;
const DIB_HEADER_V5_BYTES: usize = 124;
const DIB_BI_RGB: u32 = 0;
const DIB_BI_BITFIELDS: u32 = 3;

/// Decode a UTF-16LE clipboard text payload into a strict UTF-8 string.
/// Embedded NUL code units before the terminator are rejected.
pub fn decode_utf16_text(bytes: &[u8]) -> Result<String, &'static str> {
    if !bytes.len().is_multiple_of(2) {
        return Err("UTF-16 clipboard text has an odd byte length");
    }
    let mut units = Vec::with_capacity(bytes.len() / 2);
    let mut offset = 0usize;
    while offset < bytes.len() {
        let end = offset.checked_add(2).ok_or("UTF-16 text is too large")?;
        let pair = bytes.get(offset..end).ok_or("UTF-16 text is truncated")?;
        let chunk: [u8; 2] = pair.try_into().map_err(|_| "UTF-16 text is truncated")?;
        units.push(u16::from_le_bytes(chunk));
        offset = end;
    }
    let terminator = units.iter().position(|unit| *unit == 0);
    let code_units = match terminator {
        Some(index) => {
            if units
                .iter()
                .skip(index.saturating_add(1))
                .any(|unit| *unit != 0)
            {
                return Err("UTF-16 clipboard text contains an embedded NUL");
            }
            units.get(..index).ok_or("UTF-16 text is malformed")?
        }
        None => units.as_slice(),
    };
    let text = String::from_utf16(code_units).map_err(|_| "UTF-16 text is malformed")?;
    if text.len() > CLIPBOARD_CONTENT_MAX_BYTES {
        return Err("clipboard text exceeds the size limit");
    }
    Ok(text)
}

/// Encode UTF-8 text as a NUL-terminated UTF-16LE clipboard payload.
pub fn encode_utf16_text(text: &str) -> Result<Vec<u8>, &'static str> {
    if text.contains('\0') {
        return Err("clipboard text contains an embedded NUL");
    }
    if text.len() > CLIPBOARD_CONTENT_MAX_BYTES {
        return Err("clipboard text exceeds the size limit");
    }
    let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = units
        .len()
        .checked_mul(2)
        .ok_or("clipboard text is too large")?;
    let mut out = Vec::with_capacity(byte_len);
    for unit in units {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(out)
}

/// Parsed CF_HTML clipboard payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CfHtml {
    pub(crate) fragment: String,
    pub(crate) source_url: Option<String>,
}

#[derive(Default)]
struct CfHtmlHeader {
    start_html: Option<usize>,
    end_html: Option<usize>,
    start_fragment: Option<usize>,
    end_fragment: Option<usize>,
    source_url: Option<String>,
}

fn parse_offset(value: &str) -> Result<Option<usize>, &'static str> {
    let trimmed = value.trim();
    let signed: i64 = trimmed
        .parse()
        .map_err(|_| "invalid HTML clipboard offset")?;
    if signed < 0 {
        return Ok(None);
    }
    usize::try_from(signed)
        .map(Some)
        .map_err(|_| "HTML clipboard offset is too large")
}

fn parse_cf_html_header(text: &str) -> Result<(usize, CfHtmlHeader), &'static str> {
    let mut header = CfHtmlHeader::default();
    let mut position = 0usize;
    loop {
        let rest = text
            .get(position..)
            .ok_or("HTML clipboard header is truncated")?;
        if rest.starts_with("\r\n") {
            return Ok((position.saturating_add(2), header));
        }
        if rest.starts_with('\n') {
            return Ok((position.saturating_add(1), header));
        }
        if rest.is_empty() {
            return Err("HTML clipboard header is missing its terminator");
        }
        let line_end = rest
            .find(['\r', '\n'])
            .ok_or("HTML clipboard header is malformed")?;
        let line = rest
            .get(..line_end)
            .ok_or("HTML clipboard header is malformed")?;
        let after = rest
            .get(line_end..)
            .ok_or("HTML clipboard header is malformed")?;
        let advance = if after.starts_with("\r\n") {
            line_end.saturating_add(2)
        } else if after.starts_with('\n') || after.starts_with('\r') {
            line_end.saturating_add(1)
        } else {
            line_end
        };
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            match key.as_str() {
                "starthtml" => header.start_html = parse_offset(value)?,
                "endhtml" => header.end_html = parse_offset(value)?,
                "startfragment" => header.start_fragment = parse_offset(value)?,
                "endfragment" => header.end_fragment = parse_offset(value)?,
                "startselection" | "endselection" => {
                    // Selection offsets may be -1; parse them for validation
                    // and ignore their value for fragment extraction.
                    let _ = parse_offset(value)?;
                }
                "sourceurl" => {
                    let trimmed = value.trim();
                    if !trimmed.is_empty() {
                        header.source_url = Some(trimmed.to_owned());
                    }
                }
                _ => {}
            }
        }
        position = position
            .checked_add(advance)
            .ok_or("HTML clipboard header is malformed")?;
    }
}

fn slice_checked(
    text: &str,
    start: Option<usize>,
    end: Option<usize>,
) -> Result<Option<&str>, &'static str> {
    let (Some(start), Some(end)) = (start, end) else {
        return Ok(None);
    };
    if start >= end || end > text.len() {
        return Err("HTML clipboard range is out of bounds");
    }
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return Err("HTML clipboard range splits a UTF-8 character");
    }
    text.get(start..end)
        .map(Some)
        .ok_or("HTML clipboard range is invalid")
}

fn extract_marked_fragment(text: &str, body_start: usize) -> Option<&str> {
    const OPEN: &str = "<!--StartFragment-->";
    const CLOSE: &str = "<!--EndFragment-->";
    let body = text.get(body_start..)?;
    let open = body.find(OPEN)?;
    let fragment_start = body_start.checked_add(open)?.checked_add(OPEN.len())?;
    let rest = text.get(fragment_start..)?;
    let close = rest.find(CLOSE)?;
    let fragment_end = fragment_start.checked_add(close)?;
    text.get(fragment_start..fragment_end)
}

/// Parse a Windows `HTML Format` (CF_HTML) payload. Offsets are UTF-8 byte
/// offsets; both CRLF and LF headers are accepted, `-1` selection offsets are
/// tolerated, and `SourceURL` is optional.
pub fn parse_cf_html(data: &[u8]) -> Result<CfHtml, &'static str> {
    if data.len() > CLIPBOARD_CONTENT_MAX_BYTES.saturating_add(64 * 1024) {
        return Err("HTML clipboard payload exceeds the size limit");
    }
    let text =
        std::str::from_utf8(data).map_err(|_| "HTML clipboard payload is not valid UTF-8")?;
    let (header_end, header) = parse_cf_html_header(text)?;
    let fragment =
        if let Some(slice) = slice_checked(text, header.start_fragment, header.end_fragment)? {
            slice.to_owned()
        } else if let Some(slice) = slice_checked(text, header.start_html, header.end_html)? {
            slice.to_owned()
        } else if let Some(slice) = extract_marked_fragment(text, header_end) {
            slice.to_owned()
        } else {
            let body = text
                .get(header_end..)
                .ok_or("HTML clipboard body is missing")?;
            body.to_owned()
        };
    Ok(CfHtml {
        fragment,
        source_url: header.source_url,
    })
}

fn sanitize_source_url(url: &str) -> String {
    url.chars()
        .filter(|character| !matches!(character, '\r' | '\n' | '\0'))
        .collect()
}

/// Encode an HTML fragment as a Windows CF_HTML payload with UTF-8 byte
/// offsets. All offsets point at valid character boundaries.
pub fn encode_cf_html(fragment: &str, source_url: Option<&str>) -> Vec<u8> {
    const PREFIX: &str = "<html><body><!--StartFragment-->";
    const SUFFIX: &str = "<!--EndFragment--></body></html>";
    let source_line = source_url
        .filter(|url| !url.is_empty())
        .map(|url| format!("SourceURL:{}\r\n", sanitize_source_url(url)))
        .unwrap_or_default();
    let zero_header = format!(
        "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\nStartSelection:{:010}\r\nEndSelection:{:010}\r\n{source_line}\r\n",
        "0000000000", "0000000000", "0000000000", "0000000000", "0000000000", "0000000000"
    );
    let header_len = zero_header.len();
    let start_html = header_len;
    let start_fragment = start_html.saturating_add(PREFIX.len());
    let end_fragment = start_fragment.saturating_add(fragment.len());
    let end_html = end_fragment.saturating_add(SUFFIX.len());
    let header = format!(
        "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\nStartSelection:{:010}\r\nEndSelection:{:010}\r\n{source_line}\r\n",
        start_html, end_html, start_fragment, end_fragment, start_fragment, end_fragment
    );
    let mut out = Vec::with_capacity(header.len().saturating_add(end_html - header_len));
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(PREFIX.as_bytes());
    out.extend_from_slice(fragment.as_bytes());
    out.extend_from_slice(SUFFIX.as_bytes());
    out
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
    Ok((
        usize::try_from(width).map_err(|_| "image dimensions are out of bounds")?,
        usize::try_from(height).map_err(|_| "image dimensions are out of bounds")?,
    ))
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

fn read_i32_le(data: &[u8], offset: usize) -> Option<i32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    Some(i32::from_le_bytes(bytes))
}

fn read_u32_be(data: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = data.get(offset..end)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

/// Validate the PNG signature and IHDR header without allocating or decoding.
/// All bounds are checked before the decoder is allowed to allocate.
pub fn validate_png_bounds(data: &[u8]) -> Result<(u32, u32), &'static str> {
    if data.len() < 33 {
        return Err("PNG header is truncated");
    }
    if data.len() > CLIPBOARD_CONTENT_MAX_BYTES {
        return Err("PNG image exceeds the size limit");
    }
    let signature = data
        .get(..PNG_SIGNATURE.len())
        .ok_or("PNG header is truncated")?;
    if signature != PNG_SIGNATURE {
        return Err("PNG signature is invalid");
    }
    if read_u32_be(data, 8) != Some(13) {
        return Err("PNG IHDR header is malformed");
    }
    let chunk_type = data.get(12..16).ok_or("PNG IHDR header is malformed")?;
    if chunk_type != b"IHDR" {
        return Err("PNG IHDR header is malformed");
    }
    let width = read_u32_be(data, 16).ok_or("PNG IHDR header is malformed")?;
    let height = read_u32_be(data, 20).ok_or("PNG IHDR header is malformed")?;
    let bit_depth = *data.get(24).ok_or("PNG IHDR header is malformed")?;
    let color_type = *data.get(25).ok_or("PNG IHDR header is malformed")?;
    let valid_depth = matches!(bit_depth, 1 | 2 | 4 | 8 | 16);
    let valid_color = matches!(color_type, 0 | 2 | 3 | 4 | 6);
    if !valid_depth || !valid_color {
        return Err("PNG IHDR header is malformed");
    }
    let compression = *data.get(26).ok_or("PNG IHDR header is malformed")?;
    let filter = *data.get(27).ok_or("PNG IHDR header is malformed")?;
    let interlace = *data.get(28).ok_or("PNG IHDR header is malformed")?;
    if compression != 0 || filter != 0 || !matches!(interlace, 0 | 1) {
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

pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, &'static str> {
    checked_image_pixels(width, height)?;
    let expected = checked_rgba_len(
        usize::try_from(width).map_err(|_| "image dimensions are out of bounds")?,
        usize::try_from(height).map_err(|_| "image dimensions are out of bounds")?,
    )?;
    if rgba.len() != expected {
        return Err("RGBA buffer size does not match image dimensions");
    }
    let mut output = LimitedWriter {
        buffer: Vec::new(),
        limit: CLIPBOARD_CONTENT_MAX_BYTES,
    };
    {
        let mut encoder = png::Encoder::new(&mut output, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Balanced);
        let mut writer = encoder.write_header().map_err(|_| "PNG encoding failed")?;
        writer
            .write_image_data(rgba)
            .map_err(|_| "PNG encoding failed")?;
        writer.finish().map_err(|_| "PNG encoding failed")?;
    }
    if output.buffer.len() > CLIPBOARD_CONTENT_MAX_BYTES {
        return Err("PNG image exceeds the size limit");
    }
    Ok(output.buffer)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

fn png_pixels_to_rgba(
    color_type: png::ColorType,
    pixels: Vec<u8>,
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
            if pixels.len() != pixel_count.checked_mul(3).ok_or("image too large")? {
                return Err("decoded PNG pixel buffer is malformed");
            }
            let mut rgba = Vec::with_capacity(expected);
            for pixel in pixels.as_chunks::<3>().0 {
                rgba.extend_from_slice(pixel);
                rgba.push(255);
            }
            Ok(rgba)
        }
        png::ColorType::GrayscaleAlpha => {
            if pixels.len() != pixel_count.checked_mul(2).ok_or("image too large")? {
                return Err("decoded PNG pixel buffer is malformed");
            }
            let mut rgba = Vec::with_capacity(expected);
            for pixel in pixels.as_chunks::<2>().0 {
                let [gray, alpha] = *pixel;
                rgba.extend_from_slice(&[gray, gray, gray, alpha]);
            }
            Ok(rgba)
        }
        png::ColorType::Grayscale => {
            if pixels.len() != pixel_count {
                return Err("decoded PNG pixel buffer is malformed");
            }
            let mut rgba = Vec::with_capacity(expected);
            for gray in pixels {
                rgba.extend_from_slice(&[gray, gray, gray, 255]);
            }
            Ok(rgba)
        }
        png::ColorType::Indexed => Err("decoded PNG uses an unsupported color type"),
    }
}

pub fn decode_png_rgba(data: &[u8]) -> Result<DecodedImage, &'static str> {
    let _decode_guard = IMAGE_DECODE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if data.is_empty() || data.len() > CLIPBOARD_CONTENT_MAX_BYTES {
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
    let output_width = usize::try_from(output.width).map_err(|_| "PNG dimensions invalid")?;
    let output_height = usize::try_from(output.height).map_err(|_| "PNG dimensions invalid")?;
    if output_width != width || output_height != height {
        return Err("PNG image dimensions changed while decoding");
    }
    if output.bit_depth != png::BitDepth::Eight {
        return Err("PNG bit depth is unsupported");
    }
    raw.truncate(output.buffer_size());
    let rgba = png_pixels_to_rgba(output.color_type, raw, width, height)?;
    Ok(DecodedImage {
        width: output.width,
        height: output.height,
        rgba,
    })
}

fn masked_component(value: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let bits = mask.count_ones();
    let raw = (value & mask) >> shift;
    let max = if bits >= 32 {
        u32::MAX
    } else {
        (1u32 << bits).saturating_sub(1)
    };
    if max == 0 {
        return 0;
    }
    let scaled = (u64::from(raw) * 255 + u64::from(max) / 2) / u64::from(max);
    u8::try_from(scaled).unwrap_or(255)
}

fn write_rgba_pixel(
    rgba: &mut [u8],
    pixel_index: usize,
    red: u8,
    green: u8,
    blue: u8,
    alpha: u8,
) -> Result<(), &'static str> {
    let start = pixel_index
        .checked_mul(4)
        .ok_or("image dimensions are out of bounds")?;
    let end = start
        .checked_add(4)
        .ok_or("image dimensions are out of bounds")?;
    let target = rgba
        .get_mut(start..end)
        .ok_or("image dimensions are out of bounds")?;
    target.copy_from_slice(&[red, green, blue, alpha]);
    Ok(())
}

/// Decode a CF_DIB payload into RGBA pixels.
///
/// Supported layouts include:
/// - 24/32-bit `BITMAPINFOHEADER` with `BI_RGB`;
/// - 16/32-bit `BITMAPINFOHEADER` with `BI_BITFIELDS` (masks immediately
///   after the 40-byte header, so pixel data starts at byte 52);
/// - `BITMAPV4HEADER` and `BITMAPV5HEADER` with embedded channel masks and
///   `pixel_start = header_size + biClrUsed * 4`;
/// - `bV4AlphaMask`/`bV5AlphaMask == 0` treated as fully opaque.
pub fn decode_dib_to_rgba(data: &[u8]) -> Result<DecodedImage, &'static str> {
    let _decode_guard = IMAGE_DECODE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if data.len() > MAX_DIB_BYTES {
        return Err("DIB exceeds the size limit");
    }
    if data.len() < DIB_HEADER_MIN_BYTES {
        return Err("DIB header is truncated");
    }
    let header_size_u32 = read_u32_le(data, 0).ok_or("DIB header is malformed")?;
    let header_size = usize::try_from(header_size_u32).map_err(|_| "DIB header is malformed")?;
    if header_size < DIB_HEADER_MIN_BYTES || header_size > data.len() {
        return Err("DIB header is malformed");
    }
    let width_i = read_i32_le(data, 4).ok_or("DIB header is malformed")?;
    let height_i = read_i32_le(data, 8).ok_or("DIB header is malformed")?;
    let planes = read_u16_le(data, 12).ok_or("DIB header is malformed")?;
    let bit_count = read_u16_le(data, 14).ok_or("DIB header is malformed")?;
    let compression = read_u32_le(data, 16).ok_or("DIB header is malformed")?;
    let color_used = read_u32_le(data, 32).ok_or("DIB header is malformed")?;
    if width_i <= 0 || height_i == 0 {
        return Err("DIB dimensions are invalid");
    }
    if planes != 1 {
        return Err("DIB plane count is unsupported");
    }
    if !matches!(bit_count, 16 | 24 | 32) {
        return Err("DIB bit depth is unsupported");
    }
    let width = u32::try_from(width_i).map_err(|_| "DIB dimensions are invalid")?;
    let height_u = height_i.unsigned_abs();
    let (width_usize, height_usize) = checked_image_pixels(width, height_u)?;

    let mut red_mask = 0u32;
    let mut green_mask = 0u32;
    let mut blue_mask = 0u32;
    let mut alpha_mask = 0u32;
    let mut masked = false;
    let mut force_opaque_alpha = false;
    let pixel_start = match header_size {
        DIB_HEADER_MIN_BYTES => match compression {
            DIB_BI_RGB => {
                if bit_count == 16 {
                    return Err("16-bit BI_RGB DIB is unsupported");
                }
                let used = usize::try_from(color_used).map_err(|_| "DIB header is malformed")?;
                let entries = used.checked_mul(4).ok_or("DIB header is malformed")?;
                header_size
                    .checked_add(entries)
                    .ok_or("DIB header is malformed")?
            }
            DIB_BI_BITFIELDS => {
                if bit_count == 24 {
                    return Err("24-bit BI_BITFIELDS DIB is unsupported");
                }
                red_mask = read_u32_le(data, 40).ok_or("DIB masks are truncated")?;
                green_mask = read_u32_le(data, 44).ok_or("DIB masks are truncated")?;
                blue_mask = read_u32_le(data, 48).ok_or("DIB masks are truncated")?;
                if red_mask == 0 || green_mask == 0 || blue_mask == 0 {
                    return Err("DIB color masks are invalid");
                }
                masked = true;
                header_size
                    .checked_add(12)
                    .ok_or("DIB header is malformed")?
            }
            _ => return Err("DIB compression is unsupported"),
        },
        DIB_HEADER_V4_BYTES | DIB_HEADER_V5_BYTES => {
            if compression != DIB_BI_RGB && compression != DIB_BI_BITFIELDS {
                return Err("DIB compression is unsupported");
            }
            red_mask = read_u32_le(data, 40).ok_or("DIB masks are truncated")?;
            green_mask = read_u32_le(data, 44).ok_or("DIB masks are truncated")?;
            blue_mask = read_u32_le(data, 48).ok_or("DIB masks are truncated")?;
            alpha_mask = read_u32_le(data, 52).ok_or("DIB masks are truncated")?;
            if (compression == DIB_BI_BITFIELDS || alpha_mask != 0)
                && (red_mask == 0 || green_mask == 0 || blue_mask == 0)
            {
                return Err("DIB color masks are invalid");
            }
            masked = compression == DIB_BI_BITFIELDS || alpha_mask != 0;
            force_opaque_alpha = alpha_mask == 0;
            if bit_count == 16 && compression != DIB_BI_BITFIELDS {
                return Err("16-bit DIB is unsupported");
            }
            let used = usize::try_from(color_used).map_err(|_| "DIB header is malformed")?;
            let entries = used.checked_mul(4).ok_or("DIB header is malformed")?;
            header_size
                .checked_add(entries)
                .ok_or("DIB header is malformed")?
        }
        _ => return Err("DIB header size is unsupported"),
    };

    if pixel_start < DIB_HEADER_MIN_BYTES || pixel_start > data.len() {
        return Err("DIB pixel offset is invalid");
    }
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
        let source_y = if bottom_up {
            height_usize.saturating_sub(1).saturating_sub(y)
        } else {
            y
        };
        let row_offset = source_y
            .checked_mul(row_stride)
            .and_then(|offset| offset.checked_add(pixel_start))
            .ok_or("DIB pixel offset is invalid")?;
        for x in 0..width_usize {
            let pixel_offset = x
                .checked_mul(bytes_per_pixel)
                .and_then(|offset| offset.checked_add(row_offset))
                .ok_or("DIB pixel offset is invalid")?;
            let (red, green, blue, alpha) = if masked {
                let value = match bit_count {
                    16 => u32::from(
                        read_u16_le(data, pixel_offset).ok_or("DIB pixel data is truncated")?,
                    ),
                    32 => read_u32_le(data, pixel_offset).ok_or("DIB pixel data is truncated")?,
                    _ => return Err("DIB bit depth is unsupported"),
                };
                let alpha = if alpha_mask == 0 {
                    255
                } else {
                    masked_component(value, alpha_mask)
                };
                (
                    masked_component(value, red_mask),
                    masked_component(value, green_mask),
                    masked_component(value, blue_mask),
                    alpha,
                )
            } else {
                match bit_count {
                    24 => {
                        let end = pixel_offset.saturating_add(3);
                        let pixel = data
                            .get(pixel_offset..end)
                            .ok_or("DIB pixel data is truncated")?;
                        let blue = *pixel.first().ok_or("DIB pixel is truncated")?;
                        let green = *pixel.get(1).ok_or("DIB pixel is truncated")?;
                        let red = *pixel.get(2).ok_or("DIB pixel is truncated")?;
                        (red, green, blue, 255)
                    }
                    32 => {
                        let end = pixel_offset.saturating_add(4);
                        let pixel = data
                            .get(pixel_offset..end)
                            .ok_or("DIB pixel data is truncated")?;
                        let blue = *pixel.first().ok_or("DIB pixel is truncated")?;
                        let green = *pixel.get(1).ok_or("DIB pixel is truncated")?;
                        let red = *pixel.get(2).ok_or("DIB pixel is truncated")?;
                        let alpha = *pixel.get(3).ok_or("DIB pixel is truncated")?;
                        any_alpha_nonzero |= alpha != 0;
                        (red, green, blue, alpha)
                    }
                    _ => return Err("DIB bit depth is unsupported"),
                }
            };
            let pixel_index = y
                .checked_mul(width_usize)
                .and_then(|offset| offset.checked_add(x))
                .ok_or("DIB dimensions are out of bounds")?;
            write_rgba_pixel(&mut rgba, pixel_index, red, green, blue, alpha)?;
        }
    }
    if force_opaque_alpha || (bit_count == 32 && !masked && !any_alpha_nonzero) {
        // A 32-bit BI_RGB DIB reserves the fourth byte, and V4/V5 headers
        // with a zero alpha mask explicitly describe opaque pixels.
        for pixel in rgba.as_chunks_mut::<4>().0 {
            if let Some(alpha) = pixel.get_mut(3) {
                *alpha = 255;
            }
        }
    }
    Ok(DecodedImage {
        width,
        height: height_u,
        rgba,
    })
}

pub fn dib_to_png(data: &[u8]) -> Result<Vec<u8>, &'static str> {
    let image = decode_dib_to_rgba(data)?;
    encode_png_rgba(image.width, image.height, &image.rgba)
}

fn write_le_bytes(buf: &mut [u8], offset: usize, bytes: &[u8]) -> Result<(), &'static str> {
    let end = offset
        .checked_add(bytes.len())
        .ok_or("DIB buffer is too small")?;
    let target = buf.get_mut(offset..end).ok_or("DIB buffer is too small")?;
    target.copy_from_slice(bytes);
    Ok(())
}

/// Produce a valid 32-bit bottom-up BI_RGB CF_DIB from RGBA pixels.
pub fn encode_dib_from_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, &'static str> {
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
    let header_size = u32::try_from(DIB_HEADER_MIN_BYTES).map_err(|_| "DIB header invalid")?;
    let width_i = i32::try_from(width).map_err(|_| "DIB width is too large")?;
    let height_i = i32::try_from(height).map_err(|_| "DIB height is too large")?;
    let image_size = u32::try_from(pixel_bytes).map_err(|_| "DIB exceeds the size limit")?;
    write_le_bytes(&mut dib, 0, &header_size.to_le_bytes())?;
    write_le_bytes(&mut dib, 4, &width_i.to_le_bytes())?;
    write_le_bytes(&mut dib, 8, &height_i.to_le_bytes())?;
    write_le_bytes(&mut dib, 12, &1u16.to_le_bytes())?;
    write_le_bytes(&mut dib, 14, &32u16.to_le_bytes())?;
    write_le_bytes(&mut dib, 16, &DIB_BI_RGB.to_le_bytes())?;
    write_le_bytes(&mut dib, 20, &image_size.to_le_bytes())?;
    let row_bytes = width_usize
        .checked_mul(4)
        .ok_or("DIB dimensions are out of bounds")?;
    for y in 0..height_usize {
        let source_start = y
            .checked_mul(row_bytes)
            .ok_or("DIB dimensions are out of bounds")?;
        let source_end = source_start
            .checked_add(row_bytes)
            .ok_or("DIB dimensions are out of bounds")?;
        let source_row = rgba
            .get(source_start..source_end)
            .ok_or("RGBA buffer size does not match image dimensions")?;
        let destination_row_index = height_usize.saturating_sub(1).saturating_sub(y);
        let destination_start = destination_row_index
            .checked_mul(row_bytes)
            .and_then(|offset| offset.checked_add(DIB_HEADER_MIN_BYTES))
            .ok_or("DIB dimensions are out of bounds")?;
        let destination_end = destination_start
            .checked_add(row_bytes)
            .ok_or("DIB dimensions are out of bounds")?;
        let destination_row = dib
            .get_mut(destination_start..destination_end)
            .ok_or("DIB buffer is too small")?;
        for (source_pixel, destination_pixel) in source_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(destination_row.as_chunks_mut::<4>().0.iter_mut())
        {
            let red = *source_pixel.first().ok_or("RGBA pixel is truncated")?;
            let green = *source_pixel.get(1).ok_or("RGBA pixel is truncated")?;
            let blue = *source_pixel.get(2).ok_or("RGBA pixel is truncated")?;
            let alpha = *source_pixel.get(3).ok_or("RGBA pixel is truncated")?;
            if let Some(blue_out) = destination_pixel.get_mut(0) {
                *blue_out = blue;
            }
            if let Some(green_out) = destination_pixel.get_mut(1) {
                *green_out = green;
            }
            if let Some(red_out) = destination_pixel.get_mut(2) {
                *red_out = red;
            }
            if let Some(alpha_out) = destination_pixel.get_mut(3) {
                *alpha_out = alpha;
            }
        }
    }
    Ok(dib)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_test_u32(data: &[u8], offset: usize) -> u32 {
        read_u32_le(data, offset).unwrap_or(0)
    }

    #[test]
    fn utf16_text_round_trips_and_rejects_embedded_nul() {
        let encoded = encode_utf16_text("你好, limina").expect("encode text");
        let decoded = decode_utf16_text(&encoded).expect("decode text");
        assert_eq!(decoded, "你好, limina");
        assert!(encode_utf16_text("bad\0text").is_err());
        let mut raw = Vec::new();
        for unit in [b'A' as u16, 0u16, b'B' as u16, 0u16] {
            raw.extend_from_slice(&unit.to_le_bytes());
        }
        assert!(decode_utf16_text(&raw).is_err());
    }

    #[test]
    fn cf_html_round_trips_utf8_chinese_offsets() {
        let fragment = "<p>你好，世界</p>";
        let encoded = encode_cf_html(fragment, Some("https://example.test/page"));
        let parsed = parse_cf_html(&encoded).expect("parse cf_html");
        assert_eq!(parsed.fragment, fragment);
        assert_eq!(
            parsed.source_url.as_deref(),
            Some("https://example.test/page")
        );
    }

    #[test]
    fn cf_html_accepts_lf_minus_one_selection_and_missing_source_url() {
        let fragment = "<b>中文</b>";
        let prefix = "<html><body><!--StartFragment-->";
        let suffix = "<!--EndFragment--></body></html>";
        let zero_header = "Version:0.9\nStartHTML:{:010}\nEndHTML:{:010}\nStartFragment:{:010}\nEndFragment:{:010}\nStartSelection:-1\nEndSelection:-1\n\n";
        let header_len = zero_header.replace("{:010}", "0000000000").len();
        let start_fragment = header_len + prefix.len();
        let end_fragment = start_fragment + fragment.len();
        let end_html = end_fragment + suffix.len();
        let header = zero_header
            .replace("{:010}", "0000000000")
            .replace(
                "StartHTML:0000000000",
                &format!("StartHTML:{header_len:010}"),
            )
            .replace("EndHTML:0000000000", &format!("EndHTML:{end_html:010}"))
            .replace(
                "StartFragment:0000000000",
                &format!("StartFragment:{start_fragment:010}"),
            )
            .replace(
                "EndFragment:0000000000",
                &format!("EndFragment:{end_fragment:010}"),
            );
        let mut payload = header.into_bytes();
        payload.extend_from_slice(prefix.as_bytes());
        payload.extend_from_slice(fragment.as_bytes());
        payload.extend_from_slice(suffix.as_bytes());
        let parsed = parse_cf_html(&payload).expect("parse lf cf_html");
        assert_eq!(parsed.fragment, fragment);
        assert_eq!(parsed.source_url, None);
    }

    #[test]
    fn cf_html_rejects_offset_inside_multibyte_character() {
        let fragment = "中文";
        let prefix = "<html><body><!--StartFragment-->";
        let suffix = "<!--EndFragment--></body></html>";
        let zero_header = "Version:0.9\r\nStartHTML:{:010}\r\nEndHTML:{:010}\r\nStartFragment:{:010}\r\nEndFragment:{:010}\r\nStartSelection:-1\r\nEndSelection:-1\r\n\r\n";
        let header_len = zero_header.replace("{:010}", "0000000000").len();
        let valid_start = header_len + prefix.len();
        let bad_start = valid_start + 1;
        let valid_end = valid_start + fragment.len();
        let end_html = valid_end + suffix.len();
        let header = zero_header
            .replace("{:010}", "0000000000")
            .replace(
                "StartHTML:0000000000",
                &format!("StartHTML:{header_len:010}"),
            )
            .replace("EndHTML:0000000000", &format!("EndHTML:{end_html:010}"))
            .replace(
                "StartFragment:0000000000",
                &format!("StartFragment:{bad_start:010}"),
            )
            .replace(
                "EndFragment:0000000000",
                &format!("EndFragment:{valid_end:010}"),
            );
        let mut payload = header.into_bytes();
        payload.extend_from_slice(prefix.as_bytes());
        payload.extend_from_slice(fragment.as_bytes());
        payload.extend_from_slice(suffix.as_bytes());
        assert!(parse_cf_html(&payload).is_err());
    }

    fn make_dib(
        header_size: usize,
        width: i32,
        height: i32,
        bit_count: u16,
        compression: u32,
        masks: Option<(u32, u32, u32, u32)>,
        pixels: &[u8],
    ) -> Vec<u8> {
        let mut dib = vec![0u8; header_size.max(40)];
        let header_u32 = u32::try_from(header_size).unwrap_or(40);
        write_le_bytes(&mut dib, 0, &header_u32.to_le_bytes()).expect("header size");
        write_le_bytes(&mut dib, 4, &width.to_le_bytes()).expect("width");
        write_le_bytes(&mut dib, 8, &height.to_le_bytes()).expect("height");
        write_le_bytes(&mut dib, 12, &1u16.to_le_bytes()).expect("planes");
        write_le_bytes(&mut dib, 14, &bit_count.to_le_bytes()).expect("bits");
        write_le_bytes(&mut dib, 16, &compression.to_le_bytes()).expect("compression");
        if let Some((red, green, blue, alpha)) = masks {
            if header_size == 40 {
                dib.resize(52, 0);
            }
            write_le_bytes(&mut dib, 40, &red.to_le_bytes()).expect("red mask");
            write_le_bytes(&mut dib, 44, &green.to_le_bytes()).expect("green mask");
            write_le_bytes(&mut dib, 48, &blue.to_le_bytes()).expect("blue mask");
            if header_size >= 108 {
                write_le_bytes(&mut dib, 52, &alpha.to_le_bytes()).expect("alpha mask");
            }
        }
        dib.extend_from_slice(pixels);
        dib
    }

    #[test]
    fn bitfields_header_starts_pixels_at_52_and_decodes_masks() {
        let red = 0x00ff_0000u32;
        let green = 0x0000_ff00u32;
        let blue = 0x0000_00ffu32;
        let pixel = 0x0012_3456u32.to_le_bytes();
        let dib = make_dib(
            40,
            1,
            1,
            32,
            DIB_BI_BITFIELDS,
            Some((red, green, blue, 0)),
            &pixel,
        );
        assert_eq!(dib.len(), 56);
        assert_eq!(read_test_u32(&dib, 40), red);
        assert_eq!(read_test_u32(&dib, 44), green);
        assert_eq!(read_test_u32(&dib, 48), blue);
        let image = decode_dib_to_rgba(&dib).expect("decode bitfields");
        assert_eq!(image.width, 1);
        assert_eq!(image.height, 1);
        assert_eq!(image.rgba, vec![0x12, 0x34, 0x56, 255]);
    }

    #[test]
    fn v4_and_v5_headers_use_embedded_masks_and_opaque_zero_alpha_mask() {
        let red = 0x00ff_0000u32;
        let green = 0x0000_ff00u32;
        let blue = 0x0000_00ffu32;
        let opaque_pixel = 0xffaa_bbccu32.to_le_bytes();
        for header_size in [DIB_HEADER_V4_BYTES, DIB_HEADER_V5_BYTES] {
            let dib = make_dib(
                header_size,
                1,
                1,
                32,
                DIB_BI_BITFIELDS,
                Some((red, green, blue, 0)),
                &opaque_pixel,
            );
            let image = decode_dib_to_rgba(&dib).expect("decode v4/v5");
            assert_eq!(image.rgba, vec![0xaa, 0xbb, 0xcc, 255]);

            let alpha_mask = 0xff00_0000u32;
            let alpha_pixel = 0x80aa_bbccu32.to_le_bytes();
            let dib = make_dib(
                header_size,
                1,
                1,
                32,
                DIB_BI_BITFIELDS,
                Some((red, green, blue, alpha_mask)),
                &alpha_pixel,
            );
            let image = decode_dib_to_rgba(&dib).expect("decode alpha");
            assert_eq!(image.rgba, vec![0xaa, 0xbb, 0xcc, 0x80]);
        }
    }

    #[test]
    fn v5_bi_rgb_zero_alpha_mask_forces_opaque_alpha() {
        let pixel = [0x33u8, 0x22, 0x11, 0x00];
        let dib = make_dib(DIB_HEADER_V5_BYTES, 1, 1, 32, DIB_BI_RGB, None, &pixel);
        let image = decode_dib_to_rgba(&dib).expect("decode v5 BI_RGB");
        assert_eq!(image.rgba, vec![0x11, 0x22, 0x33, 255]);
    }

    #[test]
    fn png_round_trips_through_dib() {
        let rgba = vec![255, 0, 0, 255, 0, 255, 0, 128];
        let png = encode_png_rgba(2, 1, &rgba).expect("encode png");
        let decoded = decode_png_rgba(&png).expect("decode png");
        assert_eq!(decoded.rgba, rgba);
        let dib = encode_dib_from_rgba(2, 1, &rgba).expect("encode dib");
        let from_dib = decode_dib_to_rgba(&dib).expect("decode dib");
        assert_eq!(from_dib.rgba, rgba);
        let png_again = dib_to_png(&dib).expect("dib to png");
        assert_eq!(
            decode_png_rgba(&png_again).expect("decode again").rgba,
            rgba
        );
    }

    #[test]
    fn rejects_oversized_or_malformed_image_headers() {
        assert!(decode_png_rgba(b"not a png").is_err());
        assert!(decode_dib_to_rgba(&[0u8; 10]).is_err());
        let tiny = make_dib(40, 0, 1, 32, DIB_BI_RGB, None, &[]);
        assert!(decode_dib_to_rgba(&tiny).is_err());
    }
}
