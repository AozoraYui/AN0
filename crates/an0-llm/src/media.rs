use std::collections::HashSet;
use std::io::{Cursor, Read as _};
use std::sync::LazyLock;

pub use an0_protocol::{detect_image_mime, is_apng_bytes, normalize_image_mime};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use flate2::read::GzDecoder;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::WebPDecoder;
use image::imageops::{self, FilterType};
use image::{
    AnimationDecoder as _, ColorType, DynamicImage, ImageDecoder as _, ImageEncoder as _,
    ImageFormat, ImageReader, Rgb, RgbImage, Rgba, RgbaImage,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::types::{ChatTurn, ContentPart, InlineImage};

pub const MAX_GIF_REVIEW_FRAMES: usize = 256;
const MAX_GIF_CONTACT_SHEET_EDGE: u32 = 1920;
const MAX_GIF_REVIEW_FRAME_SIZE: u32 = 256;
const MAX_SVG_INPUT_BYTES: usize = 16 * 1024 * 1024;
const MIN_SVG_RENDER_EDGE: f64 = 512.0;

static SVG_FONT_RESOLVER: LazyLock<resvg::usvg::FontdbResolver> =
    LazyLock::new(resvg::usvg::FontdbResolver::system);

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

/// Renders an SVG (or gzip-compressed SVGZ) into a straight-alpha RGBA image using pure-Rust `resvg`.
/// Security: external filesystem/URL image hrefs are blocked (`resolve_string` always returns `None`),
/// and SVGZ decompression is strictly capped at `MAX_SVG_INPUT_BYTES`.
fn render_svg_to_rgba(
    bytes: &[u8],
    max_edge: u32,
    max_pixels: u64,
) -> Result<RgbaImage, MediaProcessError> {
    if bytes.is_empty() {
        return Err(MediaProcessError::Empty);
    }
    let xml_owned: Vec<u8>;
    let xml_slice: &[u8] = if bytes.len() >= 2 && bytes[0] == 0x1F && bytes[1] == 0x8B {
        let mut decoder = GzDecoder::new(bytes).take((MAX_SVG_INPUT_BYTES + 1) as u64);
        let mut buf = Vec::new();
        decoder
            .read_to_end(&mut buf)
            .map_err(|e| MediaProcessError::Decode(format!("SVGZ decompress failed: {e}")))?;
        if buf.len() > MAX_SVG_INPUT_BYTES {
            return Err(MediaProcessError::Decode(
                "SVGZ decompressed size exceeds limit".into(),
            ));
        }
        xml_owned = buf;
        &xml_owned
    } else {
        if bytes.len() > MAX_SVG_INPUT_BYTES {
            return Err(MediaProcessError::Decode("SVG size exceeds limit".into()));
        }
        bytes
    };

    let xml_str = std::str::from_utf8(xml_slice)
        .map_err(|e| MediaProcessError::Decode(format!("SVG is not valid UTF-8: {e}")))?;

    let opt = resvg::usvg::Options {
        resources_dir: None,
        ..resvg::usvg::Options::default()
    };
    let resolvers = resvg::usvg::Resolvers {
        image_href: resvg::usvg::ImageHrefResolver {
            resolve_data: resvg::usvg::ImageHrefResolver::default_data_resolver(),
            // Security: block all filesystem / external string hrefs from untrusted SVGs.
            resolve_string: Box::new(|_, _, _| None),
        },
        font: &*SVG_FONT_RESOLVER,
    };

    let tree = resvg::usvg::Tree::from_str(xml_str, &opt, &resolvers)
        .map_err(|e| MediaProcessError::Decode(format!("SVG parse failed: {e}")))?;
    let size = tree.size();
    let src_w = f64::from(size.width());
    let src_h = f64::from(size.height());
    if !src_w.is_finite() || !src_h.is_finite() || src_w <= 0.0 || src_h <= 0.0 {
        return Err(MediaProcessError::Decode("SVG has invalid dimensions".into()));
    }

    let max_edge_f = f64::from(max_edge.max(1));
    let mut scale = 1.0_f64;
    let longest = src_w.max(src_h);
    // Upscale tiny vector icons (e.g. 16x16 / 24x24) so vision models can clearly inspect details.
    let min_target = MIN_SVG_RENDER_EDGE.min(max_edge_f);
    if longest < min_target {
        scale = min_target / longest;
    }
    if src_w * scale > max_edge_f || src_h * scale > max_edge_f {
        scale = scale.min(max_edge_f / longest);
    }
    let scaled_pixels = (src_w * scale) * (src_h * scale);
    let max_pixels_f = (max_pixels.max(1)) as f64;
    if scaled_pixels > max_pixels_f {
        scale *= (max_pixels_f / scaled_pixels).sqrt();
    }

    let target_w = ((src_w * scale).round() as u32).clamp(1, max_edge.max(1));
    let target_h = ((src_h * scale).round() as u32).clamp(1, max_edge.max(1));
    let mut pixmap = resvg::tiny_skia::Pixmap::new(target_w, target_h)
        .ok_or_else(|| MediaProcessError::Decode("SVG pixmap allocation failed".into()))?;

    let sx = (target_w as f32) / size.width();
    let sy = (target_h as f32) / size.height();
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(sx, sy),
        &mut pixmap.as_mut(),
    );

    // Convert premultiplied RGBA from tiny-skia into straight RGBA for PNG/JPEG encoders.
    let mut straight = Vec::with_capacity(pixmap.data().len());
    for px in pixmap.data().as_chunks::<4>().0 {
        let a = px[3];
        if a == 0 {
            straight.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            straight.extend_from_slice(px);
        } else {
            let a_u16 = u16::from(a);
            let r = ((u16::from(px[0]) * 255 + a_u16 / 2) / a_u16).min(255) as u8;
            let g = ((u16::from(px[1]) * 255 + a_u16 / 2) / a_u16).min(255) as u8;
            let b = ((u16::from(px[2]) * 255 + a_u16 / 2) / a_u16).min(255) as u8;
            straight.extend_from_slice(&[r, g, b, a]);
        }
    }

    RgbaImage::from_raw(target_w, target_h, straight)
        .ok_or_else(|| MediaProcessError::Decode("SVG RGBA buffer shape mismatch".into()))
}

fn collect_animation_frames<'a>(
    frames_iter: image::Frames<'a>,
    max_frames_limit: Option<usize>,
) -> Result<Vec<(RgbaImage, u64)>, MediaProcessError> {
    let mut frames = Vec::new();
    let mut iter = frames_iter;
    while let Some(frame_res) = iter.next() {
        let frame = frame_res.map_err(|e| MediaProcessError::Decode(e.to_string()))?;
        if let Some(limit) = max_frames_limit
            && frames.len() >= limit
        {
            let mut total = frames.len() + 1;
            while iter
                .next()
                .transpose()
                .map_err(|e| MediaProcessError::Decode(e.to_string()))?
                .is_some()
            {
                total += 1;
            }
            return Err(MediaProcessError::GifTooManyFrames(total));
        }
        let (num, den) = frame.delay().numer_denom_ms();
        let delay_ms = if den == 0 {
            u64::from(num)
        } else {
            u64::from(num) / u64::from(den)
        };
        frames.push((frame.into_buffer(), delay_ms));
    }
    if frames.is_empty() {
        return Err(MediaProcessError::Decode(
            "animated image contains zero frames".into(),
        ));
    }
    Ok(frames)
}

fn process_animated_frames_to_png_or_static(
    frames: &[(RgbaImage, u64)],
    options: &ImageProcessOptions,
    force_format: Option<&'static str>,
) -> Result<ProcessedImage, MediaProcessError> {
    let max_edge = options.max_edge.max(1);
    let max_pixels = options.max_pixels.max(1);
    let max_size_bytes = options.max_size_bytes.max(1);

    if options.preserve_animation && frames.len() > 1 {
        let contact_sheet_png = build_gif_contact_sheet_png(frames)?;
        let meta = build_gif_metadata(frames);
        if contact_sheet_png.len() <= max_size_bytes || force_format == Some("png") {
            return Ok(ProcessedImage {
                inline_image: InlineImage {
                    mime_type: "image/png".to_string(),
                    data_b64: BASE64_STD.encode(&contact_sheet_png),
                    fallback_png_b64: None,
                    gif_metadata: Some(meta),
                },
            });
        }
        // If contact-sheet PNG exceeds max_size_bytes, re-encode cleanly to JPEG
        let sheet_img = ImageReader::new(Cursor::new(&contact_sheet_png))
            .with_guessed_format()
            .map_err(|e| MediaProcessError::Decode(e.to_string()))?
            .decode()
            .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
        let (encoded, mime) = encode_static_image(&sheet_img, "jpeg", options.jpeg_quality)?;
        return Ok(ProcessedImage {
            inline_image: InlineImage {
                mime_type: mime.to_string(),
                data_b64: BASE64_STD.encode(&encoded),
                fallback_png_b64: None,
                gif_metadata: Some(meta),
            },
        });
    }

    let first_rgba = &frames[0].0;
    let (width, height) = first_rgba.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    let mut first = DynamicImage::ImageRgba8(first_rgba.clone());
    if width > max_edge || height > max_edge || pixels > max_pixels {
        let pixel_scale = if pixels > max_pixels {
            (max_pixels as f64 / pixels as f64).sqrt()
        } else {
            1.0
        };
        let resize_w = (f64::from(width)
            .min(f64::from(max_edge))
            .min(f64::from(width) * pixel_scale))
        .floor()
        .max(1.0) as u32;
        let resize_h = (f64::from(height)
            .min(f64::from(max_edge))
            .min(f64::from(height) * pixel_scale))
        .floor()
        .max(1.0) as u32;
        first = first.resize(resize_w, resize_h, FilterType::Lanczos3);
    }
    let target_fmt = force_format.unwrap_or("png");
    let (encoded, mime) = encode_static_image(&first, target_fmt, options.jpeg_quality)?;
    Ok(ProcessedImage {
        inline_image: InlineImage {
            mime_type: mime.to_string(),
            data_b64: BASE64_STD.encode(&encoded),
            fallback_png_b64: None,
            gif_metadata: None,
        },
    })
}

/// Normalizes an uploaded image for durable storage in `HistoryMediaStore` so every client
/// (including older mobile builds and Android `BitmapFactory`) can reliably view history media.
///
/// - Standard wire formats (`jpeg`, `png` incl. APNG, `webp`, `gif`) are preserved byte-for-byte.
/// - Non-universal formats (`svg+xml`, `x-icon`, `bmp`, `tiff`) are rasterized/converted to lossless PNG.
pub fn normalize_image_for_history_storage(
    bytes: &[u8],
    declared_mime: Option<&str>,
) -> Result<(Vec<u8>, &'static str), MediaProcessError> {
    if bytes.is_empty() {
        return Err(MediaProcessError::Empty);
    }
    let canonical = detect_image_mime(bytes)
        .or_else(|| declared_mime.and_then(normalize_image_mime))
        .ok_or_else(|| MediaProcessError::Decode("unsupported image format".into()))?;

    match canonical {
        "image/jpeg" | "image/png" | "image/webp" | "image/gif" => Ok((bytes.to_vec(), canonical)),
        "image/svg+xml" => {
            let rgba = render_svg_to_rgba(bytes, 1920, 4_000_000)?;
            let (encoded, mime) = encode_static_image(&DynamicImage::ImageRgba8(rgba), "png", 90)?;
            Ok((encoded, mime))
        }
        "image/x-icon" | "image/bmp" | "image/tiff" => {
            let reader = ImageReader::new(Cursor::new(bytes))
                .with_guessed_format()
                .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
            let mut decoder = reader
                .into_decoder()
                .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
            let orientation = decoder.orientation().ok();
            let mut img = DynamicImage::from_decoder(decoder)
                .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
            if let Some(orient) = orientation {
                img.apply_orientation(orient);
            }
            let (encoded, mime) = encode_static_image(&img, "png", 90)?;
            Ok((encoded, mime))
        }
        other => Err(MediaProcessError::Decode(format!(
            "unsupported image format for storage: {other}"
        ))),
    }
}

/// Pure-Rust replacement for `utils/image.js:processImageBufferForAI` (`sharp`).
/// Enforces max edge, max pixels, max payload size, EXIF rotation, JPEG white-flatten,
/// SVG/SVGZ rasterization (`resvg`), ICO/BMP/TIFF decoding, WebP normalization (incl. animated WebP),
/// APNG animated contact sheets, and fail-closed full-frame animated GIF contact sheets (<= 256 frames).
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

    // 1. SVG / SVGZ -> rasterize cleanly via pure-Rust `resvg` to PNG (or JPEG if over size budget)
    if guessed_mime == Some("image/svg+xml") {
        let rgba = render_svg_to_rgba(bytes, max_edge, max_pixels)?;
        let img = DynamicImage::ImageRgba8(rgba);
        let preferred_fmt = force_format.unwrap_or("png");
        let (encoded, mime) = encode_static_image(&img, preferred_fmt, options.jpeg_quality)?;
        let (final_bytes, final_mime) =
            if encoded.len() > max_size_bytes && force_format.is_none() && preferred_fmt != "jpeg" {
                encode_static_image(&img, "jpeg", options.jpeg_quality)?
            } else {
                (encoded, mime)
            };
        return Ok(ProcessedImage {
            inline_image: InlineImage {
                mime_type: final_mime.to_string(),
                data_b64: BASE64_STD.encode(&final_bytes),
                fallback_png_b64: None,
                gif_metadata: None,
            },
        });
    }

    // 2. GIF -> preserve animated GIF + full-frame contact sheet (fail-closed <= 256 frames)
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

    // 3. Animated PNG (APNG) -> decode animation frames (fail-closed <= 256 frames)
    if guessed_mime == Some("image/png") && is_apng_bytes(bytes) {
        let decoder = PngDecoder::new(Cursor::new(bytes))
            .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
        if decoder.is_apng().unwrap_or(false) {
            let apng = decoder
                .apng()
                .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
            let frames = collect_animation_frames(
                apng.into_frames(),
                if options.preserve_animation {
                    Some(MAX_GIF_REVIEW_FRAMES)
                } else {
                    Some(1)
                },
            )?;
            return process_animated_frames_to_png_or_static(&frames, options, force_format);
        }
    }

    // 4. Animated WebP -> decode animation frames (fail-closed <= 256 frames)
    if guessed_mime == Some("image/webp") {
        let decoder = WebPDecoder::new(Cursor::new(bytes))
            .map_err(|e| MediaProcessError::Decode(e.to_string()))?;
        if decoder.has_animation() {
            let frames = collect_animation_frames(
                decoder.into_frames(),
                if options.preserve_animation {
                    Some(MAX_GIF_REVIEW_FRAMES)
                } else {
                    Some(1)
                },
            )?;
            return process_animated_frames_to_png_or_static(&frames, options, force_format);
        }
    }

    // 5. Static raster images: JPEG, PNG, static WebP, ICO, BMP, TIFF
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
    // Only JPEG and static PNG pass straight through to Vision LLMs; WebP/ICO/BMP/TIFF are
    // normalized to PNG/JPEG so every upstream provider & relay accepts them reliably.
    let passthrough_format = matches!(source_format, Some(ImageFormat::Jpeg | ImageFormat::Png));
    let needs_resize = width > max_edge || height > max_edge || pixels > max_pixels;
    let needs_size_compression = bytes.len() > max_size_bytes;
    let needs_format_normalization = force_format.is_some() || !passthrough_format;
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
        // Preserve transparency for ICO and alpha-bearing WebP/BMP/TIFF/PNG when encoding.
        let default_fmt = if img.color().has_alpha()
            || matches!(source_format, Some(ImageFormat::Ico))
        {
            "png"
        } else {
            "jpeg"
        };
        let target_fmt = force_format.unwrap_or(default_fmt);
        let (encoded, mime) = encode_static_image(&img, target_fmt, options.jpeg_quality)?;
        let (final_bytes, final_mime) =
            if encoded.len() > max_size_bytes && force_format.is_none() && target_fmt == "png" {
                encode_static_image(&img, "jpeg", options.jpeg_quality)?
            } else {
                (encoded, mime)
            };
        return Ok(ProcessedImage {
            inline_image: InlineImage {
                mime_type: final_mime.to_string(),
                data_b64: BASE64_STD.encode(&final_bytes),
                fallback_png_b64: None,
                gif_metadata: None,
            },
        });
    }

    if let Some(mime) = guessed_mime
        && matches!(mime, "image/jpeg" | "image/png")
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

    #[test]
    fn processes_svg_and_svgz_and_blocks_external_file_hrefs() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write as _;

        // Small 24x24 icon SVG with an attempted local file href (must be safely ignored)
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24">
            <rect width="24" height="24" rx="4" fill="#3B82F6"/>
            <image href="file:///etc/passwd" width="24" height="24"/>
            <circle cx="12" cy="12" r="6" fill="#FFFFFF"/>
        </svg>"##;
        assert_eq!(detect_image_mime(svg), Some("image/svg+xml"));

        let processed = process_image_buffer_for_ai(svg, &ImageProcessOptions::default()).unwrap();
        assert_eq!(processed.inline_image.mime_type, "image/png");
        let out_png = BASE64_STD.decode(&processed.inline_image.data_b64).unwrap();
        assert_eq!(detect_image_mime(&out_png), Some("image/png"));
        let decoded = image::load_from_memory(&out_png).unwrap();
        // Tiny 24x24 icon should be cleanly upscaled to >= 512px for crisp Vision inspection
        assert_eq!(decoded.width(), 512);
        assert_eq!(decoded.height(), 512);

        // SVGZ (gzipped SVG)
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(svg).unwrap();
        let svgz = gz.finish().unwrap();
        assert_eq!(detect_image_mime(&svgz), Some("image/svg+xml"));
        let processed_z = process_image_buffer_for_ai(&svgz, &ImageProcessOptions::default()).unwrap();
        assert_eq!(processed_z.inline_image.mime_type, "image/png");

        // History storage normalization converts SVG -> PNG
        let (norm_bytes, norm_mime) = normalize_image_for_history_storage(svg, Some("image/svg+xml")).unwrap();
        assert_eq!(norm_mime, "image/png");
        assert_eq!(detect_image_mime(&norm_bytes), Some("image/png"));
    }

    #[test]
    fn processes_ico_bmp_tiff_and_static_webp_reliably() {
        // Synthesize a 16x16 RGBA image and encode as ICO, BMP, TIFF, WebP
        let rgba = RgbaImage::from_fn(16, 16, |x, y| {
            if x < 8 && y < 8 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 128, 255, 180])
            }
        });
        let dyn_img = DynamicImage::ImageRgba8(rgba);

        // ICO
        let mut ico_buf = Vec::new();
        dyn_img.write_to(&mut Cursor::new(&mut ico_buf), ImageFormat::Ico).unwrap();
        assert_eq!(detect_image_mime(&ico_buf), Some("image/x-icon"));
        let proc_ico = process_image_buffer_for_ai(&ico_buf, &ImageProcessOptions::default()).unwrap();
        assert_eq!(proc_ico.inline_image.mime_type, "image/png");
        let (norm_ico, norm_ico_mime) = normalize_image_for_history_storage(&ico_buf, Some("image/vnd.microsoft.icon")).unwrap();
        assert_eq!(norm_ico_mime, "image/png");
        assert_eq!(detect_image_mime(&norm_ico), Some("image/png"));

        // BMP
        let mut bmp_buf = Vec::new();
        dyn_img.to_rgb8().write_to(&mut Cursor::new(&mut bmp_buf), ImageFormat::Bmp).unwrap();
        assert_eq!(detect_image_mime(&bmp_buf), Some("image/bmp"));
        let proc_bmp = process_image_buffer_for_ai(&bmp_buf, &ImageProcessOptions::default()).unwrap();
        assert!(matches!(proc_bmp.inline_image.mime_type.as_str(), "image/png" | "image/jpeg"));

        // TIFF
        let mut tiff_buf = Vec::new();
        dyn_img.write_to(&mut Cursor::new(&mut tiff_buf), ImageFormat::Tiff).unwrap();
        assert_eq!(detect_image_mime(&tiff_buf), Some("image/tiff"));
        let proc_tiff = process_image_buffer_for_ai(&tiff_buf, &ImageProcessOptions::default()).unwrap();
        assert_eq!(proc_tiff.inline_image.mime_type, "image/png");

        // Static WebP (lossless with alpha) -> normalized to PNG for universal Vision LLM compatibility,
        // while history storage keeps the original WebP bytes intact.
        let mut webp_buf = Vec::new();
        dyn_img.write_to(&mut Cursor::new(&mut webp_buf), ImageFormat::WebP).unwrap();
        assert_eq!(detect_image_mime(&webp_buf), Some("image/webp"));
        let proc_webp = process_image_buffer_for_ai(&webp_buf, &ImageProcessOptions::default()).unwrap();
        assert_eq!(proc_webp.inline_image.mime_type, "image/png");
        let (norm_webp, norm_webp_mime) = normalize_image_for_history_storage(&webp_buf, Some("image/webp")).unwrap();
        assert_eq!(norm_webp_mime, "image/webp");
        assert_eq!(norm_webp, webp_buf);
    }

    #[test]
    fn processes_multiframe_apng_into_contact_sheet_png() {
        // Synthesize a valid 2-frame 4x4 APNG via the `png` crate
        let mut apng_buf = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut apng_buf, 4, 4);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_animated(2, 0).unwrap();
            enc.set_frame_delay(100, 1000).unwrap();
            let mut writer = enc.write_header().unwrap();
            let frame1 = [255, 0, 0, 255].repeat(16);
            let frame2 = [0, 255, 0, 255].repeat(16);
            writer.write_image_data(&frame1).unwrap();
            writer.write_image_data(&frame2).unwrap();
        }
        assert_eq!(detect_image_mime(&apng_buf), Some("image/png"));
        assert!(is_apng_bytes(&apng_buf));

        let processed = process_image_buffer_for_ai(
            &apng_buf,
            &ImageProcessOptions { preserve_animation: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(processed.inline_image.mime_type, "image/png");
        let meta = processed.inline_image.gif_metadata.as_ref().unwrap();
        assert_eq!(meta.frame_count, 2);
        let sheet_bytes = BASE64_STD.decode(&processed.inline_image.data_b64).unwrap();
        assert_eq!(detect_image_mime(&sheet_bytes), Some("image/png"));
    }
}
