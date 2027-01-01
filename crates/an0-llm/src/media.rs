use std::collections::HashSet;
use std::io::Cursor;
use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::{self, FilterType};
use image::{ColorType, DynamicImage, ImageDecoder as _, ImageEncoder as _, ImageFormat, ImageReader, Rgb, RgbImage, Rgba, RgbaImage};
use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::types::{ChatTurn, ContentPart, InlineImage};

pub const MAX_GIF_REVIEW_FRAMES: usize = 256;
const MAX_GIF_CONTACT_SHEET_EDGE: u32 = 1920;
const MAX_GIF_REVIEW_FRAME_SIZE: u32 = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GifMetadata {
    pub frame_count: usize,
    pub total_duration_ms: Option<u64>,
    pub has_frame_timing: bool,
    pub has_variable_frame_duration: bool,
}

#[derive(Debug, Clone)]
pub struct ImageProcessOptions {
    pub max_edge: u32,
    pub max_pixels: u64,
    pub max_size_bytes: usize,
    pub jpeg_quality: u8,
    pub force_format: Option<String>,
    pub preserve_animation: bool,
}

impl Default for ImageProcessOptions {
    fn default() -> Self {
        Self {
            max_edge: 1920,
            max_pixels: 4_000_000,
            max_size_bytes: 4 * 1024 * 1024,
            jpeg_quality: 80,
            force_format: None,
            preserve_animation: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProcessedImage {
    pub inline_image: InlineImage,
}

#[derive(Debug, Error)]
pub enum MediaProcessError {
    #[error("empty image input")]
    Empty,
    #[error("GIF 动画超过安全审核帧数上限 ({MAX_GIF_REVIEW_FRAMES}): 实际 {0} 帧")]
    GifTooManyFrames(usize),
    #[error("image decode error: {0}")]
    Decode(String),
    #[error("image encode error: {0}")]
    Encode(String),
}

pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn normalize_force_format(raw: Option<&str>) -> Option<&'static str> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => Some("jpeg"),
        "png" => Some("png"),
        "webp" => Some("webp"),
        _ => None,
    }
}

struct DecodedGif {
    frames: Vec<(RgbaImage, u64)>,
    width: u16,
    height: u16,
    repeat: gif::Repeat,
}

fn decode_gif_frames(bytes: &[u8], max_frames_limit: Option<usize>) -> Result<DecodedGif, MediaProcessError> {
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = opts
        .read_info(Cursor::new(bytes))
        .map_err(|e| MediaProcessError::Decode(e.to_string()))?;

    let screen_w = decoder.width().max(1);
    let screen_h = decoder.height().max(1);
    let repeat = decoder.repeat();
    let mut canvas = RgbaImage::from_pixel(u32::from(screen_w), u32::from(screen_h), Rgba([0, 0, 0, 0]));
    let mut frames = Vec::new();

    while let Some(frame) = decoder
        .read_next_frame()
        .map_err(|e| MediaProcessError::Decode(e.to_string()))?
    {
        if let Some(limit) = max_frames_limit
            && frames.len() >= limit
        {
            // Count remaining frames to report accurately without allocating full RGBA buffers.
            let mut total = frames.len() + 1;
            while decoder
                .read_next_frame()
                .map_err(|e| MediaProcessError::Decode(e.to_string()))?
                .is_some()
            {
                total += 1;
            }
            return Err(MediaProcessError::GifTooManyFrames(total));
        }

        let prev_canvas = if frame.dispose == gif::DisposalMethod::Previous {
            Some(canvas.clone())
        } else {
            None
        };

        let left = u32::from(frame.left);
        let top = u32::from(frame.top);
        let fw = u32::from(frame.width);
        let fh = u32::from(frame.height);
        for y in 0..fh {
            let cy = top + y;
            if cy >= u32::from(screen_h) {
                break;
            }
            for x in 0..fw {
                let cx = left + x;
                if cx >= u32::from(screen_w) {
                    break;
                }
                let idx = ((y * fw + x) * 4) as usize;
                if idx + 3 >= frame.buffer.len() {
                    continue;
                }
                let src = [
                    frame.buffer[idx],
                    frame.buffer[idx + 1],
                    frame.buffer[idx + 2],
                    frame.buffer[idx + 3],
                ];
                if src[3] > 0 {
                    canvas.put_pixel(cx, cy, Rgba(src));
                }
            }
        }

        let delay_ms = u64::from(frame.delay) * 10;
        frames.push((canvas.clone(), delay_ms));

        match frame.dispose {
            gif::DisposalMethod::Background => {
                for y in 0..fh {
                    let cy = top + y;
                    if cy >= u32::from(screen_h) {
                        break;
                    }
                    for x in 0..fw {
                        let cx = left + x;
                        if cx >= u32::from(screen_w) {
                            break;
                        }
                        canvas.put_pixel(cx, cy, Rgba([0, 0, 0, 0]));
                    }
                }
            }
            gif::DisposalMethod::Previous => {
                if let Some(prev) = prev_canvas {
                    canvas = prev;
                }
            }
            gif::DisposalMethod::Any | gif::DisposalMethod::Keep => {}
        }
    }

    if frames.is_empty() {
        return Err(MediaProcessError::Decode("GIF contains zero frames".into()));
    }

    Ok(DecodedGif { frames, width: screen_w, height: screen_h, repeat })
}

fn flatten_rgba_on_white(rgba: &RgbaImage) -> RgbImage {
    let (w, h) = rgba.dimensions();
    let mut rgb = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = u16::from(px[3]);
        let inv = 255 - a;
        let r = ((u16::from(px[0]) * a + 255 * inv + 127) / 255) as u8;
        let g = ((u16::from(px[1]) * a + 255 * inv + 127) / 255) as u8;
        let b = ((u16::from(px[2]) * a + 255 * inv + 127) / 255) as u8;
        rgb.put_pixel(x, y, Rgb([r, g, b]));
    }
    rgb
}

fn build_gif_contact_sheet_png(frames: &[(RgbaImage, u64)]) -> Result<Vec<u8>, MediaProcessError> {
    if frames.len() > MAX_GIF_REVIEW_FRAMES {
        return Err(MediaProcessError::GifTooManyFrames(frames.len()));
    }
    let count = frames.len() as u32;
    let columns = (count as f64).sqrt().ceil().max(1.0) as u32;
    let rows = count.div_ceil(columns).max(1);
    let frame_size = MAX_GIF_REVIEW_FRAME_SIZE
        .min(MAX_GIF_CONTACT_SHEET_EDGE / columns)
        .min(MAX_GIF_CONTACT_SHEET_EDGE / rows)
        .max(1);

    let sheet_w = frame_size * columns;
    let sheet_h = frame_size * rows;
    let mut sheet = RgbImage::from_pixel(sheet_w, sheet_h, Rgb([255, 255, 255]));

    for (idx, (rgba, _)) in frames.iter().enumerate() {
        let flat = flatten_rgba_on_white(rgba);
        let dyn_img = DynamicImage::ImageRgb8(flat);
        let resized = dyn_img.resize(frame_size, frame_size, FilterType::Triangle).to_rgb8();
        let (rw, rh) = resized.dimensions();
        let col = (idx as u32) % columns;
        let row = (idx as u32) / columns;
        let offset_x = col * frame_size + (frame_size.saturating_sub(rw)) / 2;
        let offset_y = row * frame_size + (frame_size.saturating_sub(rh)) / 2;
        imageops::replace(&mut sheet, &resized, i64::from(offset_x), i64::from(offset_y));
    }

    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(sheet.as_raw(), sheet_w, sheet_h, ColorType::Rgb8.into())
        .map_err(|e| MediaProcessError::Encode(e.to_string()))?;
    Ok(out)
}

fn encode_resized_gif(
    decoded: &DecodedGif,
    target_w: u32,
    target_h: u32,
) -> Result<Vec<u8>, MediaProcessError> {
    let first_resized =
        DynamicImage::ImageRgba8(decoded.frames[0].0.clone()).resize(target_w, target_h, FilterType::Triangle);
    let out_w = (first_resized.width().min(u32::from(u16::MAX))).max(1) as u16;
    let out_h = (first_resized.height().min(u32::from(u16::MAX))).max(1) as u16;

    let mut out = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut out, out_w, out_h, &[])
            .map_err(|e| MediaProcessError::Encode(e.to_string()))?;
        encoder
            .set_repeat(decoded.repeat)
            .map_err(|e| MediaProcessError::Encode(e.to_string()))?;
        for (rgba, delay_ms) in &decoded.frames {
            let resized = DynamicImage::ImageRgba8(rgba.clone())
                .resize_exact(u32::from(out_w), u32::from(out_h), FilterType::Triangle)
                .to_rgba8();
            let mut pixels = resized.into_raw();
            let mut frame = gif::Frame::from_rgba_speed(out_w, out_h, &mut pixels, 10);
            frame.delay = ((*delay_ms) / 10).min(u64::from(u16::MAX)) as u16;
            encoder
                .write_frame(&frame)
                .map_err(|e| MediaProcessError::Encode(e.to_string()))?;
        }
    }
    Ok(out)
}

fn build_gif_metadata(frames: &[(RgbaImage, u64)]) -> GifMetadata {
    let frame_count = frames.len();
    let delays: Vec<u64> = frames.iter().map(|(_, d)| *d).collect();
    let total_duration_ms = if frame_count > 0 {
        Some(delays.iter().copied().sum())
    } else {
        None
    };
    let unique: HashSet<u64> = delays.iter().copied().collect();
    GifMetadata {
        frame_count,
        total_duration_ms,
        has_frame_timing: frame_count > 0,
        has_variable_frame_duration: frame_count > 0 && unique.len() > 1,
    }
}

fn encode_static_image(
    img: &DynamicImage,
    format: &str,
    jpeg_quality: u8,
) -> Result<(Vec<u8>, &'static str), MediaProcessError> {
    let mut out = Vec::new();
    match format {
        "png" => {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            PngEncoder::new(&mut out)
                .write_image(rgba.as_raw(), w, h, ColorType::Rgba8.into())
                .map_err(|e| MediaProcessError::Encode(e.to_string()))?;
            Ok((out, "image/png"))
        }
        "webp" => {
            img.write_to(&mut Cursor::new(&mut out), ImageFormat::WebP)
                .map_err(|e| MediaProcessError::Encode(e.to_string()))?;
            Ok((out, "image/webp"))
        }
        _ => {
            let rgb = flatten_rgba_on_white(&img.to_rgba8());
            let (w, h) = rgb.dimensions();
            let quality = jpeg_quality.clamp(1, 100);
            JpegEncoder::new_with_quality(&mut out, quality)
                .write_image(rgb.as_raw(), w, h, ColorType::Rgb8.into())
                .map_err(|e| MediaProcessError::Encode(e.to_string()))?;
            Ok((out, "image/jpeg"))
        }
    }
}

/// Pure-Rust replacement for `utils/image.js:processImageBufferForAI` (`sharp`).
/// Enforces max edge, max pixels, max payload size, EXIF rotation, JPEG white-flatten,
/// and fail-closed full-frame animated GIF contact sheet (<= 256 frames, never subsampled).
pub fn process_image_buffer_for_ai(
    bytes: &[u8],
    options: &ImageProcessOptions,
) -> Result<ProcessedImage, MediaProcessError> {
    if bytes.is_empty() {
        return Err(MediaProcessError::Empty);
    }

    let guessed_mime = detect_image_mime(bytes);
    let force_format = normalize_force_format(options.force_format.as_deref());
    let max_edge = options.max_edge.max(1);
    let max_pixels = options.max_pixels.max(1);
    let max_size_bytes = options.max_size_bytes.max(1);

    if guessed_mime == Some("image/gif") {
        let decoded = decode_gif_frames(
            bytes,
            if options.preserve_animation {
                Some(MAX_GIF_REVIEW_FRAMES)
            } else {
                Some(1)
            },
        )?;
        let width = u32::from(decoded.width);
        let height = u32::from(decoded.height);
        let pixels = u64::from(width) * u64::from(height);
        let needs_resize = width > max_edge || height > max_edge || pixels > max_pixels;
        let needs_size_compression = bytes.len() > max_size_bytes;
        let pixel_scale = if pixels > max_pixels {
            (max_pixels as f64 / pixels as f64).sqrt()
        } else {
            1.0
        };
        let resize_w = (f64::from(width).min(f64::from(max_edge)).min(f64::from(width) * pixel_scale))
            .floor()
            .max(1.0) as u32;
        let resize_h = (f64::from(height).min(f64::from(max_edge)).min(f64::from(height) * pixel_scale))
            .floor()
            .max(1.0) as u32;

        if options.preserve_animation && decoded.frames.len() > 1 {
            let contact_sheet_png = build_gif_contact_sheet_png(&decoded.frames)?;
            let animated_bytes = if needs_resize || needs_size_compression {
                encode_resized_gif(&decoded, resize_w, resize_h)?
            } else {
                bytes.to_vec()
            };
            let gif_metadata = build_gif_metadata(&decoded.frames);
            return Ok(ProcessedImage {
                inline_image: InlineImage {
                    mime_type: "image/gif".to_string(),
                    data_b64: BASE64_STD.encode(&animated_bytes),
                    fallback_png_b64: Some(BASE64_STD.encode(&contact_sheet_png)),
                    gif_metadata: Some(gif_metadata),
                },
            });
        }

        // Static GIF or non-animated context -> render first frame as PNG (or force_format)
        let mut first = DynamicImage::ImageRgba8(decoded.frames[0].0.clone());
        if needs_resize || needs_size_compression {
            first = first.resize(resize_w, resize_h, FilterType::Lanczos3);
        }
        let target_fmt = force_format.unwrap_or("png");
        let (encoded, mime) = encode_static_image(&first, target_fmt, options.jpeg_quality)?;
        return Ok(ProcessedImage {
            inline_image: InlineImage {
                mime_type: mime.to_string(),
                data_b64: BASE64_STD.encode(&encoded),
                fallback_png_b64: None,
                gif_metadata: None,
            },
        });
    }

    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
    let source_format = reader.format();
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
    let orientation = decoder.orientation().ok();
    let mut img = DynamicImage::from_decoder(decoder)
        .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
    if let Some(orient) = orientation {
        img.apply_orientation(orient);
    }

    let width = img.width();
    let height = img.height();
    let pixels = u64::from(width) * u64::from(height);
    let supported_format = matches!(
        source_format,
        Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP)
    );
    let needs_resize = width > max_edge || height > max_edge || pixels > max_pixels;
    let needs_size_compression = bytes.len() > max_size_bytes;
    let needs_format_normalization = force_format.is_some() || !supported_format;
    let should_transform = needs_resize || needs_size_compression || needs_format_normalization;

    let pixel_scale = if pixels > max_pixels && pixels > 0 {
        (max_pixels as f64 / pixels as f64).sqrt()
    } else {
        1.0
    };
    let resize_w = (f64::from(width).min(f64::from(max_edge)).min(f64::from(width) * pixel_scale))
        .floor()
        .max(1.0) as u32;
    let resize_h = (f64::from(height).min(f64::from(max_edge)).min(f64::from(height) * pixel_scale))
        .floor()
        .max(1.0) as u32;

    if should_transform {
        if (needs_resize || needs_size_compression) && (resize_w < width || resize_h < height) {
            img = img.resize(resize_w, resize_h, FilterType::Lanczos3);
        }
        let target_fmt = force_format.unwrap_or("jpeg");
        let (encoded, mime) = encode_static_image(&img, target_fmt, options.jpeg_quality)?;
        return Ok(ProcessedImage {
            inline_image: InlineImage {
                mime_type: mime.to_string(),
                data_b64: BASE64_STD.encode(&encoded),
                fallback_png_b64: None,
                gif_metadata: None,
            },
        });
    }

    if let Some(mime) = guessed_mime
        && matches!(mime, "image/jpeg" | "image/png" | "image/webp")
    {
        return Ok(ProcessedImage {
            inline_image: InlineImage {
                mime_type: mime.to_string(),
                data_b64: BASE64_STD.encode(bytes),
                fallback_png_b64: None,
                gif_metadata: None,
            },
        });
    }

    let (encoded, mime) = encode_static_image(&img, "jpeg", options.jpeg_quality)?;
    Ok(ProcessedImage {
        inline_image: InlineImage {
            mime_type: mime.to_string(),
            data_b64: BASE64_STD.encode(&encoded),
            fallback_png_b64: None,
            gif_metadata: None,
        },
    })
}

static NEGATED_ANIMATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:不要|不需要|无需|别|不用|禁止|取消)\s*(?:做成|生成|做|输出|制作|转成|变成)?\s*(?:动图|动态图|gif|动画图|动画效果)|(?:don't|do not|no need to)\s*(?:make|create|generate|output|turn|convert)?\s*(?:it|this|the image|an? image)?\s*(?:an?\s+)?(?:gif|animation|animated)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static DIRECT_ANIMATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:gif|动图|动态图|动画图|动画效果)|(?:做成|生成|输出|制作|转成|变成|转换为)\s*(?:动态(?:图)?|动画(?:图|效果)?)|让.{0,12}动起来|(?:添加|加入|制作).{0,12}动画效果",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static EN_ANIMATE_MAKE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)\b(?:make|create|generate|turn|convert)\b.{0,24}\b(?:animated gif|gif|animation|animated)\b",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static EN_ANIMATE_EXCLUDED_AFTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s+(?:character|style|scene|movie|series|film|art|illustration)\b")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

static EN_ANIMATE_DIRECT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)\banimate\s+(?:this|it|the image|the picture)\b|\b(?:make this|make it|turn this|convert this)\b.{0,15}\b(?:animated|move|moving)\b",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

/// Mirrors `utils/image.js:isAnimatedImageRequested` including negation overrides and noun exclusions.
pub fn is_animated_image_requested(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if NEGATED_ANIMATION_RE.is_match(text) {
        return false;
    }
    if DIRECT_ANIMATION_RE.is_match(text) || EN_ANIMATE_DIRECT_RE.is_match(text) {
        return true;
    }
    for m in EN_ANIMATE_MAKE_RE.find_iter(text) {
        let rest = &text[m.end()..];
        if !EN_ANIMATE_EXCLUDED_AFTER_RE.is_match(rest) {
            return true;
        }
    }
    false
}

pub fn estimate_turns_payload_bytes(turns: &[ChatTurn]) -> usize {
    serde_json::to_vec(turns).map_or(0, |v| v.len())
}

/// Drop oldest history inline images first (preserving current user turn images last) until
/// serialized payload size fits `limit_bytes` or `minimum_images` remain.
pub fn trim_inline_images_to_payload_limit(
    turns: &[ChatTurn],
    limit_bytes: usize,
    minimum_images: usize,
) -> (Vec<ChatTurn>, usize, usize) {
    let mut cloned = turns.to_vec();
    let mut image_refs: Vec<(usize, usize)> = Vec::new();
    for (ti, turn) in cloned.iter().enumerate() {
        for (pi, part) in turn.parts.iter().enumerate() {
            if matches!(part, ContentPart::Image(_)) {
                image_refs.push((ti, pi));
            }
        }
    }
    let latest_user_idx = cloned.iter().rposition(|t| t.role == "user");

    image_refs.sort_by(|left, right| {
        let left_cur = Some(left.0) == latest_user_idx;
        let right_cur = Some(right.0) == latest_user_idx;
        match (left_cur, right_cur) {
            (false, true) => std::cmp::Ordering::Less,
            (true, false) => std::cmp::Ordering::Greater,
            (true, true) => right.1.cmp(&left.1),
            (false, false) => left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)),
        }
    });

    let mut removed: HashSet<(usize, usize)> = HashSet::new();
    let mut current_bytes = estimate_turns_payload_bytes(&cloned);
    let mut removed_count = 0usize;

    while current_bytes > limit_bytes && image_refs.len().saturating_sub(removed_count) > minimum_images {
        let (ti, pi) = image_refs[removed_count];
        removed.insert((ti, pi));
        removed_count += 1;

        let filtered = filter_removed_parts(&cloned, &removed);
        current_bytes = estimate_turns_payload_bytes(&filtered);
    }

    if removed_count > 0 {
        cloned = filter_removed_parts(&cloned, &removed);
        current_bytes = estimate_turns_payload_bytes(&cloned);
    }
    (cloned, removed_count, current_bytes)
}

fn filter_removed_parts(turns: &[ChatTurn], removed: &HashSet<(usize, usize)>) -> Vec<ChatTurn> {
    turns
        .iter()
        .enumerate()
        .map(|(ti, turn)| ChatTurn {
            role: turn.role.clone(),
            parts: turn
                .parts
                .iter()
                .enumerate()
                .filter_map(|(pi, part)| (!removed.contains(&(ti, pi))).then_some(part.clone()))
                .collect(),
            reasoning_content: turn.reasoning_content.clone(),
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::path::Path;

    fn read_fixture_gif(name: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        let b64 = std::fs::read_to_string(path).unwrap();
        BASE64_STD.decode(b64.trim()).unwrap()
    }

    #[test]
    fn builds_full_frame_contact_sheet_for_real_gif_fixtures() {
        let gif_bytes = read_fixture_gif("animated.gif.b64");
        let processed = process_image_buffer_for_ai(
            &gif_bytes,
            &ImageProcessOptions { preserve_animation: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(processed.inline_image.mime_type, "image/gif");
        let sheet_b64 = processed.inline_image.fallback_png_b64.as_ref().unwrap();
        let sheet_bytes = BASE64_STD.decode(sheet_b64).unwrap();
        assert_eq!(detect_image_mime(&sheet_bytes), Some("image/png"));
        let meta = processed.inline_image.gif_metadata.as_ref().unwrap();
        assert!(meta.frame_count >= 2);
        assert!(meta.has_frame_timing);

        let gif40 = read_fixture_gif("animated-40.gif.b64");
        let p40 = process_image_buffer_for_ai(
            &gif40,
            &ImageProcessOptions { preserve_animation: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(p40.inline_image.gif_metadata.as_ref().unwrap().frame_count, 40);
    }

    #[test]
    fn rejects_gif_exceeding_256_frames_fail_closed() {
        // Synthesize a minimal 257-frame 1x1 GIF in memory
        let mut buf = Vec::new();
        {
            let mut enc = gif::Encoder::new(&mut buf, 1, 1, &[0, 0, 0, 255, 255, 255]).unwrap();
            for i in 0..257 {
                let f = gif::Frame {
                    width: 1,
                    height: 1,
                    delay: 10,
                    buffer: std::borrow::Cow::Owned(vec![(i % 2) as u8]),
                    ..Default::default()
                };
                enc.write_frame(&f).unwrap();
            }
        }
        let err = process_image_buffer_for_ai(
            &buf,
            &ImageProcessOptions { preserve_animation: true, ..Default::default() },
        )
        .unwrap_err();
        assert!(matches!(err, MediaProcessError::GifTooManyFrames(257)));
    }

    #[test]
    fn animated_image_request_handles_negation_and_noun_exclusions() {
        assert!(is_animated_image_requested("帮我做成GIF动图"));
        assert!(!is_animated_image_requested("不要做成动图，画静态图就行"));
        assert!(!is_animated_image_requested("generate an animated character portrait"));
        assert!(is_animated_image_requested("turn this into an animated gif"));
    }

    #[test]
    fn trims_oldest_history_images_before_current_turn() {
        let big = "A".repeat(2000);
        let turns = vec![
            ChatTurn::new(
                "user",
                vec![ContentPart::Image(InlineImage {
                    mime_type: "image/png".into(),
                    data_b64: big.clone(),
                    fallback_png_b64: None,
                    gif_metadata: None,
                })],
            ),
            ChatTurn::new(
                "user",
                vec![ContentPart::Image(InlineImage {
                    mime_type: "image/png".into(),
                    data_b64: big,
                    fallback_png_b64: None,
                    gif_metadata: None,
                })],
            ),
        ];
        let (trimmed, removed, _) = trim_inline_images_to_payload_limit(&turns, 2600, 1);
        assert_eq!(removed, 1);
        assert!(trimmed[0].parts.is_empty());
        assert_eq!(trimmed[1].parts.len(), 1);
    }
}
