// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform PNG / JPEG / crosshair / resize helpers.
//!
//! These functions are pure consumers of the [`image`] crate with no
//! platform-specific dependencies, so they were perfect candidates for
//! deduplication. Until 2026-05 they lived as near-identical copies in
//! `platform-{macos,windows,linux}/src/capture.rs` — see
//! [`CUA_DRIVER_RS_DEDUP_AUDIT.md`] for the full audit trail.
//!
//! Each platform's `capture.rs` still owns its own
//! `screenshot_window_bytes` / `screenshot_display_bytes` (CGImage on
//! macOS, BitBlt+PrintWindow on Windows, XGetImage / ImageMagick
//! `import` on Linux). Everything downstream of "I have RGBA pixels" —
//! PNG encoding, JPEG encoding, downscaling to a max long edge, drawing
//! a crosshair, reading width/height from an IHDR — is here.
//!
//! No public API removed: the platform `capture.rs` modules re-export
//! the same function names so existing callers keep compiling.

use anyhow::{anyhow, bail, Result};
use image::{ColorType, DynamicImage, ImageBuffer, ImageDecoder, ImageEncoder, ImageFormat};

// ── PNG → JPEG ────────────────────────────────────────────────────────────

/// Convert raw PNG bytes to JPEG at the given quality (1-95).
///
/// Strips alpha (RGBA → RGB) since JPEG doesn't carry alpha. Quality is
/// clamped to the encoder's accepted range by the underlying `image`
/// crate.
pub fn png_bytes_to_jpeg(png_bytes: &[u8], quality: u8) -> Result<Vec<u8>> {
    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    // RGBA → RGB if needed (drop the alpha channel — JPEG can't store it).
    let rgb_buf: Vec<u8> = if color == ColorType::Rgba8 {
        buf.chunks_exact(4)
            .flat_map(|px| [px[0], px[1], px[2]])
            .collect()
    } else {
        buf
    };

    let mut jpeg_bytes = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, quality);
    enc.encode(&rgb_buf, w, h, ColorType::Rgb8.into())?;
    Ok(jpeg_bytes)
}

// ── Screenshot encoding ───────────────────────────────────────────────────

/// Default JPEG quality for a screenshot requested as `jpeg`.
pub const DEFAULT_JPEG_QUALITY: u8 = 85;

/// Highest accepted JPEG quality.
pub const MAX_JPEG_QUALITY: u8 = 95;

/// How a screenshot is encoded for the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenshotEncoding {
    /// Lossless PNG with alpha (the default).
    Png,
    /// Baseline JPEG at `quality` (1 to [`MAX_JPEG_QUALITY`]); alpha is dropped.
    Jpeg { quality: u8 },
}

impl ScreenshotEncoding {
    /// The image's MIME type.
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg { .. } => "image/jpeg",
        }
    }

    /// Resolve the encoding from a `format` (`"png"` or `"jpeg"`) and a JPEG
    /// `quality` argument. Both omitted (or `null`) is PNG; a quality without
    /// `"jpeg"` is refused rather than ignored. `Err` names the problem.
    pub fn from_args(
        format_name: &str,
        format: Option<&serde_json::Value>,
        quality_name: &str,
        quality: Option<&serde_json::Value>,
    ) -> std::result::Result<Self, String> {
        use serde_json::Value;
        let format = match format {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s == "png" => Some(false),
            Some(Value::String(s)) if s == "jpeg" => Some(true),
            Some(other) => {
                return Err(format!(
                    "{format_name} must be \"png\" or \"jpeg\", got {other}"
                ))
            }
        };
        let quality = match quality {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(q) if (1..=u64::from(MAX_JPEG_QUALITY)).contains(&q) => Some(q as u8),
                _ => {
                    return Err(format!(
                    "{quality_name} must be an integer from 1 to {MAX_JPEG_QUALITY}, got {value}"
                ))
                }
            },
        };
        match (format, quality) {
            (Some(true), quality) => Ok(Self::Jpeg {
                quality: quality.unwrap_or(DEFAULT_JPEG_QUALITY),
            }),
            (_, Some(_)) => Err(format!(
                "{quality_name} applies only with {format_name}: \"jpeg\""
            )),
            (_, None) => Ok(Self::Png),
        }
    }
}

/// Straight-alpha RGBA8 pixels, top-down and row-major.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A capture as a backend produced it: raw pixels from an in-process
/// capture, or PNG bytes from one that only writes files.
///
/// Keeping the pixels lets [`CapturedImage::encode`] resize and encode once,
/// instead of encoding a PNG, decoding it again and re-encoding it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapturedImage {
    Png(Vec<u8>),
    Rgba(RgbaFrame),
}

impl CapturedImage {
    /// True when the backend produced no image data.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Png(bytes) => bytes.is_empty(),
            Self::Rgba(frame) => frame.rgba.is_empty(),
        }
    }

    /// Pixel dimensions of the capture.
    pub fn dimensions(&self) -> Result<(u32, u32)> {
        match self {
            Self::Png(bytes) => png_dimensions(bytes),
            Self::Rgba(frame) => Ok((frame.width, frame.height)),
        }
    }

    /// The capture as PNG bytes, identical to what the backend used to return.
    pub fn into_png(self) -> Result<Vec<u8>> {
        match self {
            Self::Png(bytes) => Ok(bytes),
            Self::Rgba(frame) => encode_rgba_to_png(&frame.rgba, frame.width, frame.height),
        }
    }

    /// Downscale so neither edge exceeds `max_dim` (`0`: no cap) and encode.
    /// Returns the bytes and their dimensions.
    ///
    /// With [`ScreenshotEncoding::Png`] the bytes are identical to
    /// `resize_png_if_needed(&self.into_png()?, max_dim)`: PNG is lossless, so
    /// resizing the raw pixels gives the same image as resizing the decoded
    /// PNG, and both encode through the same encoder.
    pub fn encode(self, max_dim: u32, encoding: ScreenshotEncoding) -> Result<(Vec<u8>, u32, u32)> {
        let RgbaFrame {
            width: w,
            height: h,
            rgba,
        } = match self {
            Self::Png(bytes) => {
                let (w, h) = png_dimensions(&bytes)?;
                if encoding == ScreenshotEncoding::Png && !needs_resize(w, h, max_dim) {
                    return Ok((bytes, w, h));
                }
                let png = resize_png_if_needed(&bytes, max_dim)?;
                let (w, h) = png_dimensions(&png)?;
                let out = match encoding {
                    ScreenshotEncoding::Png => png,
                    ScreenshotEncoding::Jpeg { quality } => png_bytes_to_jpeg(&png, quality)?,
                };
                return Ok((out, w, h));
            }
            Self::Rgba(frame) => frame,
        };
        if encoding == ScreenshotEncoding::Png && !needs_resize(w, h, max_dim) {
            return Ok((encode_rgba_to_png(&rgba, w, h)?, w, h));
        }
        let buffer: ImageBuffer<image::Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(w, h, rgba)
            .ok_or_else(|| anyhow!("invalid RGBA buffer for w={w} h={h}"))?;
        let mut img = DynamicImage::ImageRgba8(buffer);
        if needs_resize(w, h, max_dim) {
            let (new_w, new_h) = resized_dimensions(w, h, max_dim);
            img = img.resize(new_w, new_h, image::imageops::FilterType::CatmullRom);
        }
        let (out_w, out_h) = (img.width(), img.height());
        let out = match encoding {
            ScreenshotEncoding::Png => {
                let buf = img.into_rgba8();
                encode_png_fast(buf.as_raw(), out_w, out_h, ColorType::Rgba8)?
            }
            ScreenshotEncoding::Jpeg { quality } => {
                let mut out = Vec::new();
                let rgb = img.to_rgb8();
                let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
                enc.encode(rgb.as_raw(), out_w, out_h, ColorType::Rgb8.into())?;
                out
            }
        };
        Ok((out, out_w, out_h))
    }
}

/// Whether a `w`×`h` image exceeds a `max_dim` long edge (`0`: no cap).
fn needs_resize(w: u32, h: u32, max_dim: u32) -> bool {
    max_dim != 0 && (w > max_dim || h > max_dim)
}

/// Dimensions after scaling the long edge down to `max_dim`, aspect kept.
fn resized_dimensions(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    let scale = (max_dim as f64) / (w.max(h) as f64);
    (
        (w as f64 * scale).round() as u32,
        (h as f64 * scale).round() as u32,
    )
}

// ── Downscale ─────────────────────────────────────────────────────────────

/// The screenshot long-edge limits that apply to one capture.
///
/// Fields are named because every source is a `u32` or `Option<u32>`, and
/// positional arguments invite swapping the per-call override with the legacy
/// cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageDimensionLimits {
    /// The session or global `max_image_dimension` ceiling. `0` means no limit.
    pub configured: u32,
    /// The legacy per-call `max_dimension` cap.
    pub legacy_max_dimension: Option<u32>,
    /// The canonical per-call `max_image_dimension` override.
    pub max_image_dimension: Option<u32>,
}

impl ImageDimensionLimits {
    /// Resolve the `max_dim` to pass to [`resize_png_if_needed`].
    ///
    /// The canonical per-call override wins outright, including `0` for native
    /// resolution. Without it, the legacy cap folds with the configured
    /// ceiling: an unlimited (`0`) ceiling defers to the cap, otherwise the
    /// tighter of the two wins. Returns `0` only when nothing imposes a limit.
    pub fn resolve(self) -> u32 {
        self.max_image_dimension
            .unwrap_or(match self.legacy_max_dimension {
                Some(cap) if self.configured == 0 => cap,
                Some(cap) => self.configured.min(cap),
                None => self.configured,
            })
    }
}

/// Downscale `png_bytes` so neither dimension exceeds `max_dim`.
///
/// `max_dim == 0` is treated as "no cap"; the original bytes are
/// returned unchanged. Aspect ratio is preserved. The resampler is
/// Lanczos3 — same choice the platform crates made before extraction.
pub fn resize_png_if_needed(png_bytes: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    if max_dim == 0 {
        return Ok(png_bytes.to_vec());
    }
    let (w, h) = png_dimensions(png_bytes)?;
    if !needs_resize(w, h, max_dim) {
        return Ok(png_bytes.to_vec());
    }
    let (new_w, new_h) = resized_dimensions(w, h, max_dim);

    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    let img = match color {
        ColorType::Rgba8 => DynamicImage::ImageRgba8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGBA buffer"))?,
        ),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGB buffer"))?,
        ),
        _ => bail!("unsupported color type for resize: {color:?}"),
    };

    let resized = img.resize(new_w, new_h, image::imageops::FilterType::CatmullRom);
    let out = match resized {
        DynamicImage::ImageRgba8(buf) => {
            encode_png_fast(buf.as_raw(), buf.width(), buf.height(), ColorType::Rgba8)?
        }
        DynamicImage::ImageRgb8(buf) => {
            encode_png_fast(buf.as_raw(), buf.width(), buf.height(), ColorType::Rgb8)?
        }
        other => {
            let buf = other.to_rgba8();
            encode_png_fast(buf.as_raw(), buf.width(), buf.height(), ColorType::Rgba8)?
        }
    };
    Ok(out)
}

// ── Crosshair ─────────────────────────────────────────────────────────────

/// Draw a red crosshair at pixel (cx, cy) on a PNG and write it to `path`.
/// Used by `click`'s `debug_image_out` param to verify coordinate spaces.
/// The crosshair uses top-left-origin coords matching the click tool's
/// convention.
///
/// Tilde-expands `~` in `path` to `$HOME` (or `%USERPROFILE%` via the same
/// env-var name on Windows).
pub fn write_crosshair_png(png_bytes: &[u8], cx: f64, cy: f64, path: &str) -> Result<()> {
    let mut img = decode_png_to_rgba8(png_bytes)?;
    validate_crosshair_point(&img, cx, cy)?;
    draw_crosshair(&mut img, cx, cy);

    let path = if let Some(rest) = path.strip_prefix('~') {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .map_err(|_| {
                anyhow::anyhow!(
                    "Cannot expand `~` in path {path:?}: neither HOME nor USERPROFILE is set"
                )
            })?;
        if home.is_empty() {
            anyhow::bail!("Cannot expand `~` in path {path:?}: HOME/USERPROFILE is empty");
        }
        format!("{home}{rest}")
    } else {
        path.to_owned()
    };
    img.save_with_format(&path, ImageFormat::Png)?;
    Ok(())
}

/// Draw a red crosshair at pixel (cx, cy) and return the modified PNG bytes.
/// Used by the recording subsystem's click-marker callback to produce
/// `click.png` without a temp file.
pub fn crosshair_png_bytes(png_bytes: &[u8], cx: f64, cy: f64) -> Result<Vec<u8>> {
    let mut img = decode_png_to_rgba8(png_bytes)?;
    validate_crosshair_point(&img, cx, cy)?;
    draw_crosshair(&mut img, cx, cy);

    let mut out = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

fn validate_crosshair_point(
    img: &ImageBuffer<image::Rgba<u8>, Vec<u8>>,
    cx: f64,
    cy: f64,
) -> Result<()> {
    if !cx.is_finite()
        || !cy.is_finite()
        || cx < 0.0
        || cy < 0.0
        || cx >= f64::from(img.width())
        || cy >= f64::from(img.height())
    {
        bail!("click point is outside the retained image");
    }
    Ok(())
}

/// Internal: decode PNG to a mutable RGBA8 image buffer.
fn decode_png_to_rgba8(png_bytes: &[u8]) -> Result<ImageBuffer<image::Rgba<u8>, Vec<u8>>> {
    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    let img: DynamicImage = match color {
        ColorType::Rgba8 => DynamicImage::ImageRgba8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGBA buffer"))?,
        ),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGB buffer"))?,
        ),
        _ => bail!("unsupported color type for crosshair: {color:?}"),
    };
    Ok(img.to_rgba8())
}

/// Internal: draw the red ring + horizontal + vertical arms in place.
fn draw_crosshair(img: &mut ImageBuffer<image::Rgba<u8>, Vec<u8>>, cx: f64, cy: f64) {
    let w = img.width();
    let h = img.height();

    let ring_r = (w as f64 / 80.0).max(6.0) as i32;
    let arm_len = (w as f64 / 40.0).max(12.0) as i32;
    let line_w = ((w as f64 / 400.0).max(1.5)) as i32;
    let red = image::Rgba([255u8, 26, 26, 242]);
    let cx = cx as i32;
    let cy = cy as i32;

    // Horizontal + vertical arms.
    for lw in 0..=line_w {
        let off = lw - line_w / 2;
        for dx in -arm_len..=arm_len {
            if let Some(p) = img.get_pixel_mut_checked(
                (cx + dx).clamp(0, w as i32 - 1) as u32,
                (cy + off).clamp(0, h as i32 - 1) as u32,
            ) {
                *p = red;
            }
        }
        for dy in -arm_len..=arm_len {
            if let Some(p) = img.get_pixel_mut_checked(
                (cx + off).clamp(0, w as i32 - 1) as u32,
                (cy + dy).clamp(0, h as i32 - 1) as u32,
            ) {
                *p = red;
            }
        }
    }

    // Stroked ring.
    let steps = (ring_r * 12).max(48) as usize;
    for i in 0..steps {
        let theta = 2.0 * std::f64::consts::PI * i as f64 / steps as f64;
        let rx = (cx as f64 + ring_r as f64 * theta.cos()) as i32;
        let ry = (cy as f64 + ring_r as f64 * theta.sin()) as i32;
        for lw in 0..=line_w {
            let off = lw - line_w / 2;
            for dx in 0..=1 {
                let fx = (rx + off + dx).clamp(0, w as i32 - 1) as u32;
                let fy = (ry + off).clamp(0, h as i32 - 1) as u32;
                *img.get_pixel_mut(fx, fy) = red;
            }
        }
    }
}

// ── PNG dimensions ────────────────────────────────────────────────────────

/// Parse width and height from a PNG file's IHDR chunk.
///
/// Pure byte-slice parsing — does not depend on the `image` crate's
/// decoder. Used by `resize_png_if_needed`'s fast-path size check.
pub fn png_dimensions(data: &[u8]) -> Result<(u32, u32)> {
    // PNG signature: 8 bytes.
    // Then IHDR chunk: 4-byte length, 4-byte "IHDR", 4-byte width, 4-byte height.
    if data.len() < 24 {
        bail!("PNG data too small");
    }
    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if data[..8] != PNG_SIG {
        bail!("not a PNG: signature mismatch");
    }
    if &data[12..16] != b"IHDR" {
        bail!("not a PNG: missing IHDR chunk");
    }
    let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    Ok((w, h))
}

// ── Raw RGBA → PNG (used by Windows + Linux capture paths) ────────────────

fn encode_png_fast(bytes: &[u8], w: u32, h: u32, color: ColorType) -> Result<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType as PngFilterType, PngEncoder};
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, PngFilterType::Adaptive)
        .write_image(bytes, w, h, color.into())?;
    Ok(out)
}

/// Convert a tightly packed BGRA8 pixel buffer into an [`RgbaFrame`] in place
/// without allocating a second full-frame buffer.
pub fn bgra_to_rgba_frame(mut bgra: Vec<u8>, width: u32, height: u32) -> Result<RgbaFrame> {
    if bgra.len() as u64 != u64::from(width) * u64::from(height) * 4 {
        bail!(
            "bgra_to_rgba_frame: buffer size {} != w({width}) * h({height}) * 4",
            bgra.len()
        );
    }
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2); // B ↔ R
    }
    Ok(RgbaFrame {
        width,
        height,
        rgba: bgra,
    })
}

/// Encode raw RGBA bytes (top-down, row-major) as a PNG.
///
/// Uses the `image` crate's PNG encoder with fast compression and adaptive
/// filtering (matching `PngEncoder::new`) to balance speed and output size.
///
/// Caller guarantees `rgba.len() == w * h * 4`.
pub fn encode_rgba_to_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    if rgba.len() as u64 != (w as u64) * (h as u64) * 4 {
        bail!(
            "encode_rgba_to_png: buffer size {} != w({w}) * h({h}) * 4",
            rgba.len()
        );
    }
    // Encode the caller's slice directly instead of allocating a second
    // full-size pixel buffer for DynamicImage.
    encode_png_fast(rgba, w, h, ColorType::Rgba8)
}

/// Encode raw BGRA bytes (top-down, row-major) as a PNG.
///
/// Windows GDI gives us BGRA; we swap channels in-place then defer to
/// [`encode_rgba_to_png`]. Caller guarantees the buffer's size invariant.
pub fn encode_bgra_to_png(bgra: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    let mut rgba = bgra.to_vec();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2); // B ↔ R
    }
    encode_rgba_to_png(&rgba, w, h)
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame with varied pixels and partial alpha, so resampling and
    /// encoding differences would show.
    fn gradient_frame(width: u32, height: u32) -> RgbaFrame {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    (x * 7 % 256) as u8,
                    (y * 13 % 256) as u8,
                    ((x + y) * 3 % 256) as u8,
                    if (x + y) % 5 == 0 { 128 } else { 255 },
                ]);
            }
        }
        RgbaFrame {
            width,
            height,
            rgba,
        }
    }

    #[test]
    fn bgra_to_rgba_frame_swaps_channels_in_place_and_validates_size() {
        let frame = bgra_to_rgba_frame(vec![10, 20, 30, 255, 1, 2, 3, 128], 2, 1).unwrap();
        assert_eq!(frame.width, 2);
        assert_eq!(frame.height, 1);
        assert_eq!(frame.rgba, vec![30, 20, 10, 255, 3, 2, 1, 128]);
        assert!(bgra_to_rgba_frame(vec![0; 7], 2, 1).is_err());
    }

    #[test]
    fn png_from_raw_pixels_is_byte_identical_to_the_png_round_trip() {
        let frame = CapturedImage::Rgba(gradient_frame(300, 200));
        let png = frame.clone().into_png().unwrap();
        for max_dim in [0, 300, 1366, 120, 77] {
            let (bytes, w, h) = frame
                .clone()
                .encode(max_dim, ScreenshotEncoding::Png)
                .unwrap();
            let expected = resize_png_if_needed(&png, max_dim).unwrap();
            assert_eq!(bytes, expected, "max_dim {max_dim}");
            assert_eq!((w, h), png_dimensions(&expected).unwrap());
        }
    }

    #[test]
    fn jpeg_keeps_the_resized_dimensions() {
        for image in [
            CapturedImage::Rgba(gradient_frame(300, 200)),
            CapturedImage::Png(
                CapturedImage::Rgba(gradient_frame(300, 200))
                    .into_png()
                    .unwrap(),
            ),
        ] {
            let (bytes, w, h) = image
                .encode(150, ScreenshotEncoding::Jpeg { quality: 80 })
                .unwrap();
            assert_eq!((w, h), (150, 100));
            assert_eq!(&bytes[..3], &[0xFF, 0xD8, 0xFF], "JPEG SOI marker");
            let decoded = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (150, 100));
        }
    }

    #[test]
    fn screenshot_encoding_defaults_to_png_and_validates_quality() {
        use serde_json::json;
        let parse = |format: Option<serde_json::Value>, quality: Option<serde_json::Value>| {
            ScreenshotEncoding::from_args("f", format.as_ref(), "q", quality.as_ref())
        };
        assert_eq!(parse(None, None), Ok(ScreenshotEncoding::Png));
        assert_eq!(parse(Some(json!("png")), None), Ok(ScreenshotEncoding::Png));
        assert_eq!(
            parse(Some(json!("jpeg")), None),
            Ok(ScreenshotEncoding::Jpeg {
                quality: DEFAULT_JPEG_QUALITY
            })
        );
        assert_eq!(
            parse(Some(json!("jpeg")), Some(json!(60))),
            Ok(ScreenshotEncoding::Jpeg { quality: 60 })
        );
        assert_eq!(
            parse(Some(json!("webp")), None),
            Err("f must be \"png\" or \"jpeg\", got \"webp\"".to_string())
        );
        assert_eq!(
            parse(Some(json!("jpeg")), Some(json!(0))),
            Err("q must be an integer from 1 to 95, got 0".to_string())
        );
        assert_eq!(
            parse(Some(json!("jpeg")), Some(json!(96))),
            Err("q must be an integer from 1 to 95, got 96".to_string())
        );
        let only_jpeg = Err("q applies only with f: \"jpeg\"".to_string());
        assert_eq!(parse(None, Some(json!(60))), only_jpeg);
        assert_eq!(parse(Some(json!("png")), Some(json!(60))), only_jpeg);
    }

    #[test]
    fn image_dimension_override_wins_and_legacy_cap_folds_with_ceiling() {
        // (configured, legacy max_dimension, max_image_dimension) -> max_dim
        for (configured, legacy, canonical, expected) in [
            // The canonical override wins outright, including 0 = native.
            (1568, None, Some(800), 800),
            (800, None, Some(1568), 1568),
            (1568, None, Some(0), 0),
            (1568, Some(400), Some(1200), 1200),
            (1024, Some(512), Some(2048), 2048),
            (1024, Some(512), Some(0), 0),
            // Without it, the tighter non-zero cap wins.
            (1024, Some(2048), None, 1024),
            (4096, Some(512), None, 512),
            (800, Some(1568), None, 800),
            (1568, Some(800), None, 800),
            // An unlimited (0) ceiling defers to the legacy cap.
            (0, Some(768), None, 768),
            // No per-call limit passes the ceiling through.
            (1600, None, None, 1600),
            (0, None, None, 0),
        ] {
            let limits = ImageDimensionLimits {
                configured,
                legacy_max_dimension: legacy,
                max_image_dimension: canonical,
            };
            assert_eq!(limits.resolve(), expected, "{limits:?}");
        }
    }

    #[test]
    fn png_dimensions_rejects_non_png() {
        assert!(png_dimensions(&[0; 100]).is_err());
        assert!(png_dimensions(b"not a PNG file at all").is_err());
        assert!(png_dimensions(&[]).is_err());
    }

    #[test]
    fn resize_no_op_when_within_bound() {
        let rgba = vec![0u8; 10 * 10 * 4];
        let png = encode_rgba_to_png(&rgba, 10, 10).unwrap();
        let resized = resize_png_if_needed(&png, 100).unwrap();
        // Returned bytes should match the input exactly (no re-encode).
        assert_eq!(resized, png);
    }

    #[test]
    fn resize_no_op_when_max_dim_zero() {
        let rgba = vec![0u8; 100 * 100 * 4];
        let png = encode_rgba_to_png(&rgba, 100, 100).unwrap();
        let resized = resize_png_if_needed(&png, 0).unwrap();
        assert_eq!(resized, png);
    }

    #[test]
    fn resize_downscales_to_long_edge() {
        // 200x100 → max_dim=50 → 50x25 (long edge dictates).
        let rgba = vec![0u8; 200 * 100 * 4];
        let png = encode_rgba_to_png(&rgba, 200, 100).unwrap();
        let resized = resize_png_if_needed(&png, 50).unwrap();
        let (w, h) = png_dimensions(&resized).unwrap();
        assert_eq!(w, 50);
        assert_eq!(h, 25);
    }

    #[test]
    fn crosshair_rejects_invalid_centers_instead_of_clamping_to_an_edge() {
        let png = encode_rgba_to_png(&vec![0u8; 40 * 40 * 4], 40, 40).unwrap();
        for point in [
            (-1.0, 20.0),
            (20.0, -1.0),
            (40.0, 20.0),
            (20.0, 40.0),
            (f64::NAN, 20.0),
            (20.0, f64::INFINITY),
        ] {
            assert!(crosshair_png_bytes(&png, point.0, point.1).is_err());
        }
        assert!(crosshair_png_bytes(&png, 0.0, 0.0).is_ok());
        assert!(crosshair_png_bytes(&png, 39.0, 39.0).is_ok());
    }

    #[test]
    fn bgra_to_png_swaps_channels() {
        // 1x1 BGRA pixel: B=10, G=20, R=30, A=40.
        let bgra = vec![10u8, 20, 30, 40];
        let png = encode_bgra_to_png(&bgra, 1, 1).unwrap();
        // Decode and check the RGBA bytes have R↔B swapped.
        let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(&png)).unwrap();
        let mut decoded = vec![0u8; decoder.total_bytes() as usize];
        decoder.read_image(&mut decoded).unwrap();
        assert_eq!(decoded, vec![30u8, 20, 10, 40]); // RGBA: R=30, G=20, B=10, A=40
    }

    #[test]
    fn parses_tree_markdown_som_boxes_accurately() {
        let md = r#"- frame = "galculator" @(165,164) 333x368
        - [0] menu "File" [actions=[click]] @(19,12) 39x25
        - [16] toggle button "1" (description "One") [actions=[click]] @(35,280) 59x34
        - [5] text "5376" value="5376" [actions=[]] @(165,58) 317x52
        - [11] text "No bounds here" [actions=[activate]]"#;
        let boxes = parse_tree_markdown_boxes(md);
        assert_eq!(boxes.len(), 3);
        assert_eq!(boxes[0], SomBox { index: 0, x: 0, y: 0, width: 39, height: 25 });
        assert_eq!(boxes[1], SomBox { index: 16, x: 6, y: 263, width: 59, height: 34 });
        assert_eq!(boxes[2], SomBox { index: 5, x: 7, y: 32, width: 317, height: 52 });
    }

    #[test]
    fn extracts_som_boxes_from_elements_and_nested_observation() {
        let direct = serde_json::json!({
            "elements": [
                {"element_index": 42, "screenshot_frame": {"x": 10, "y": 20, "w": 40, "h": 30}},
                {"index": 7, "frame": {"x": 5, "y": 6, "width": 12, "height": 14}},
                {"screenshot_frame": {"x": 1, "y": 2, "w": 20, "h": 20}}
            ]
        });
        assert_eq!(
            extract_som_boxes_from_structured(&direct),
            vec![
                SomBox { index: 42, x: 10, y: 20, width: 40, height: 30 },
                SomBox { index: 7, x: 5, y: 6, width: 12, height: 14 },
            ]
        );
        let nested = serde_json::json!({
            "observation": {
                "state": {
                    "tree_markdown": "- [14] toggle button \"=\" @(295,300) 59x74"
                }
            }
        });
        assert_eq!(
            extract_som_boxes_from_structured(&nested),
            vec![SomBox { index: 14, x: 266, y: 263, width: 59, height: 74 }]
        );
    }

    #[test]
    fn grid_and_som_overlays_preserve_dimensions_and_modify_pixels() {
        let base = vec![245u8; 320 * 240 * 4];
        let png = encode_rgba_to_png(&base, 320, 240).unwrap();
        let gridded = draw_coordinate_grid_png(&png, 100).unwrap();
        assert_eq!(png_dimensions(&gridded).unwrap(), (320, 240));
        assert_ne!(gridded, png);

        let boxes = vec![
            SomBox { index: 0, x: 10, y: 10, width: 60, height: 28 },
            SomBox { index: 16, x: 90, y: 80, width: 59, height: 34 },
        ];
        let som = draw_som_overlay_png(&gridded, &boxes).unwrap();
        assert_eq!(png_dimensions(&som).unwrap(), (320, 240));
        assert_ne!(som, gridded);
    }
}

// ── Agent ergonomics: coordinate grid & Set-of-Mark overlays ──────────────

/// Bounding box for one indexed UI control in screenshot pixels (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SomBox {
    pub index: usize,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

const SOM_PALETTE: [[u8; 3]; 8] = [
    [255, 59, 48],  // red
    [0, 122, 255],  // blue
    [52, 199, 89],  // green
    [255, 149, 0],  // orange
    [175, 82, 222], // purple
    [0, 199, 190],  // teal
    [255, 45, 85],  // pink
    [88, 86, 214],  // indigo
];

/// Compact 5x7 uppercase/digit bitmap font for pure-Rust overlays (zero extra deps).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        ',' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        ':' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000],
        '[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        ']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        _ => [0; 7],
    }
}

fn blend_px(img: &mut image::RgbaImage, x: i32, y: i32, rgb: [u8; 3], alpha: u8) {
    if x < 0 || y < 0 {
        return;
    }
    let (ux, uy) = (x as u32, y as u32);
    if ux >= img.width() || uy >= img.height() {
        return;
    }
    let p = img.get_pixel_mut(ux, uy);
    let a = alpha as f32 / 255.0;
    let inv = 1.0 - a;
    p[0] = (rgb[0] as f32 * a + p[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    p[1] = (rgb[1] as f32 * a + p[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    p[2] = (rgb[2] as f32 * a + p[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    p[3] = 255;
}

fn fill_rect_alpha(img: &mut image::RgbaImage, x: i32, y: i32, w: u32, h: u32, rgb: [u8; 3], alpha: u8) {
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = x.saturating_add(w as i32).min(img.width() as i32);
    let y1 = y.saturating_add(h as i32).min(img.height() as i32);
    for py in y0..y1 {
        for px in x0..x1 {
            blend_px(img, px, py, rgb, alpha);
        }
    }
}

fn draw_rect_outline(
    img: &mut image::RgbaImage,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    thickness: u32,
    rgb: [u8; 3],
    alpha: u8,
) {
    if w == 0 || h == 0 || thickness == 0 {
        return;
    }
    let t = thickness as i32;
    fill_rect_alpha(img, x, y, w, thickness, rgb, alpha);
    fill_rect_alpha(img, x, y + h as i32 - t, w, thickness, rgb, alpha);
    fill_rect_alpha(img, x, y, thickness, h, rgb, alpha);
    fill_rect_alpha(img, x + w as i32 - t, y, thickness, h, rgb, alpha);
}

fn draw_bitmap_text(img: &mut image::RgbaImage, x: i32, y: i32, text: &str, rgb: [u8; 3]) {
    let mut cx = x;
    for ch in text.chars() {
        let rows = glyph_5x7(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5u8 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    blend_px(img, cx + rx as i32, y + ry as i32, rgb, 255);
                }
            }
        }
        cx += 6;
    }
}

fn draw_pill_label(img: &mut image::RgbaImage, x: i32, y: i32, text: &str, bg: [u8; 3], fg: [u8; 3], bg_alpha: u8) {
    let char_count = text.chars().count() as u32;
    if char_count == 0 {
        return;
    }
    let tw = char_count * 6 - 1;
    let pw = tw + 6;
    let ph = 11u32;
    let clamped_x = x.clamp(0, (img.width().saturating_sub(pw)) as i32);
    let clamped_y = y.clamp(0, (img.height().saturating_sub(ph)) as i32);
    fill_rect_alpha(img, clamped_x, clamped_y, pw, ph, bg, bg_alpha);
    draw_bitmap_text(img, clamped_x + 3, clamped_y + 2, text, fg);
}

/// Parse `cua-driver` markdown accessibility tree rows (`- [N] ... @(cx,cy) WxH`)
/// into top-left screenshot-space [`SomBox`] entries.
pub fn parse_tree_markdown_boxes(markdown: &str) -> Vec<SomBox> {
    let mut out = Vec::new();
    for line in markdown.lines() {
        let trimmed = line.trim();
        let Some(after_dash) = trimmed.strip_prefix("- [") else {
            continue;
        };
        let Some((idx_str, rest)) = after_dash.split_once(']') else {
            continue;
        };
        let Ok(index) = idx_str.trim().parse::<usize>() else {
            continue;
        };
        let Some(at_pos) = rest.rfind("@(") else {
            continue;
        };
        let tail = &rest[at_pos + 2..];
        let Some((coords, size_part)) = tail.split_once(')') else {
            continue;
        };
        let Some((cx_s, cy_s)) = coords.split_once(',') else {
            continue;
        };
        let size_tok = size_part.split_whitespace().next().unwrap_or("");
        let Some((w_s, h_s)) = size_tok.split_once('x') else {
            continue;
        };
        let (Ok(cx), Ok(cy), Ok(w), Ok(h)) = (
            cx_s.trim().parse::<f64>(),
            cy_s.trim().parse::<f64>(),
            w_s.trim().parse::<u32>(),
            h_s.trim().parse::<u32>(),
        ) else {
            continue;
        };
        if w == 0 || h == 0 {
            continue;
        }
        let x = (cx - w as f64 / 2.0).round().max(0.0) as i32;
        let y = (cy - h as f64 / 2.0).round().max(0.0) as i32;
        out.push(SomBox {
            index,
            x,
            y,
            width: w,
            height: h,
        });
    }
    out
}

/// Extract Set-of-Mark boxes from a `cua-driver` `structuredContent` payload
/// (supports direct `get_window_state` results and nested `run_steps` `observation.state`).
pub fn extract_som_boxes_from_structured(structured: &serde_json::Value) -> Vec<SomBox> {
    let state = structured
        .pointer("/observation/state")
        .unwrap_or(structured);

    if let Some(elements) = state.get("elements").and_then(serde_json::Value::as_array) {
        let mut out = Vec::new();
        for el in elements {
            let Some(index) = el
                .get("element_index")
                .or_else(|| el.get("index"))
                .and_then(serde_json::Value::as_u64)
                .map(|v| v as usize)
            else {
                continue;
            };
            let frame = el.get("screenshot_frame").or_else(|| el.get("frame"));
            let Some(frame) = frame else {
                continue;
            };
            let x = frame.get("x").and_then(serde_json::Value::as_f64);
            let y = frame.get("y").and_then(serde_json::Value::as_f64);
            let w = frame
                .get("w")
                .or_else(|| frame.get("width"))
                .and_then(serde_json::Value::as_f64);
            let h = frame
                .get("h")
                .or_else(|| frame.get("height"))
                .and_then(serde_json::Value::as_f64);
            if let (Some(x), Some(y), Some(w), Some(h)) = (x, y, w, h) {
                if w > 0.0 && h > 0.0 {
                    out.push(SomBox {
                        index,
                        x: x.round().max(0.0) as i32,
                        y: y.round().max(0.0) as i32,
                        width: w.round().max(1.0) as u32,
                        height: h.round().max(1.0) as u32,
                    });
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    if let Some(md) = state.get("tree_markdown").and_then(serde_json::Value::as_str) {
        return parse_tree_markdown_boxes(md);
    }
    Vec::new()
}

/// Draw translucent coordinate grid lines and edge pixel ruler pills onto a PNG.
pub fn draw_coordinate_grid_png(png_bytes: &[u8], step: u32) -> Result<Vec<u8>> {
    let mut img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)?.to_rgba8();
    let (w, h) = (img.width(), img.height());
    let step = step.max(25);
    let major = step.saturating_mul(2);
    let cyan = [0, 212, 255];
    let bg = [15, 23, 42];
    let white = [255, 255, 255];

    let mut x = step;
    while x < w {
        let alpha = if x % major == 0 { 130 } else { 70 };
        fill_rect_alpha(&mut img, x as i32, 0, 1, h, cyan, alpha);
        let label = x.to_string();
        let half = (label.len() as i32 * 6 + 6) / 2;
        draw_pill_label(&mut img, x as i32 - half, 2, &label, bg, white, 215);
        x = x.saturating_add(step);
    }

    let mut y = step;
    while y < h {
        let alpha = if y % major == 0 { 130 } else { 70 };
        fill_rect_alpha(&mut img, 0, y as i32, w, 1, cyan, alpha);
        let label = y.to_string();
        draw_pill_label(&mut img, 2, y as i32 - 5, &label, bg, white, 215);
        y = y.saturating_add(step);
    }

    draw_pill_label(&mut img, 0, 0, "0,0", bg, cyan, 230);
    encode_rgba_to_png(img.as_raw(), w, h)
}

/// Draw numbered Set-of-Mark bounding boxes matching `<snapshot_id>:N` indices onto a PNG.
pub fn draw_som_overlay_png(png_bytes: &[u8], boxes: &[SomBox]) -> Result<Vec<u8>> {
    if boxes.is_empty() {
        return Ok(png_bytes.to_vec());
    }
    let mut img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)?.to_rgba8();
    let (w, h) = (img.width(), img.height());
    let white = [255, 255, 255];

    for b in boxes {
        let color = SOM_PALETTE[b.index % SOM_PALETTE.len()];
        fill_rect_alpha(&mut img, b.x, b.y, b.width, b.height, color, 26);
        draw_rect_outline(&mut img, b.x, b.y, b.width, b.height, 2, color, 230);
        let tag = b.index.to_string();
        let badge_y = if b.y >= 12 { b.y - 11 } else { b.y + 1 };
        draw_pill_label(&mut img, b.x, badge_y, &tag, color, white, 240);
    }

    encode_rgba_to_png(img.as_raw(), w, h)
}

