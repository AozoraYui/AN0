use std::io::Read as _;

use flate2::read::GzDecoder;

/// Canonical MIME types accepted by mobile image upload (both inline and chunked)
/// and processed/normalized on the server for Vision LLMs & history storage.
pub const ALLOWED_MOBILE_UPLOAD_IMAGE_MIMES: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    "image/svg+xml",
    "image/x-icon",
    "image/bmp",
    "image/tiff",
];

/// Max bytes read when sniffing an SVG (or decompressed SVGZ) prefix.
const SVG_SNIFF_MAX_BYTES: usize = 8192;

/// Normalize common image MIME aliases (e.g. `image/jpg`, `image/apng`,
/// `image/vnd.microsoft.icon`, `image/svg`) to canonical lowercase MIME types.
/// Parameters such as `; charset=utf-8` are stripped before matching.
pub fn normalize_image_mime(raw: &str) -> Option<&'static str> {
    let base = raw.split(';').next()?.trim().to_ascii_lowercase();
    match base.as_str() {
        "image/jpeg" | "image/jpg" | "image/pjpeg" => Some("image/jpeg"),
        "image/png" | "image/apng" | "image/x-png" => Some("image/png"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        "image/svg+xml" | "image/svg" => Some("image/svg+xml"),
        "image/x-icon"
        | "image/vnd.microsoft.icon"
        | "image/ico"
        | "image/icon"
        | "image/x-ico"
        | "image/x-win-bitmap" => Some("image/x-icon"),
        "image/bmp" | "image/x-ms-bmp" | "image/x-bmp" => Some("image/bmp"),
        "image/tiff" | "image/tif" => Some("image/tiff"),
        "image/avif" => Some("image/avif"),
        "image/heic" | "image/heic-sequence" => Some("image/heic"),
        "image/heif" | "image/heif-sequence" => Some("image/heif"),
        _ => None,
    }
}

/// Returns true if the (alias-normalized) MIME type is accepted by mobile image upload.
pub fn is_allowed_mobile_upload_mime(raw: &str) -> bool {
    normalize_image_mime(raw).is_some_and(|m| ALLOWED_MOBILE_UPLOAD_IMAGE_MIMES.contains(&m))
}

/// Magic-byte / header image MIME detection supporting PNG (incl. APNG), JPEG, GIF,
/// WebP, ICO/CUR, BMP, TIFF, AVIF, HEIC/HEIF, and SVG / gzip-compressed SVGZ.
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 4 {
        return None;
    }
    // PNG (including APNG, which shares the PNG signature and carries an `acTL` chunk)
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    // JPEG
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("image/jpeg");
    }
    // GIF
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    // WebP (RIFF....WEBP)
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    // ICO (00 00 01 00) / CUR (00 00 02 00): 6-byte ICONDIR + at least one 16-byte ICONDIRENTRY
    if bytes.len() >= 22
        && bytes[0] == 0x00
        && bytes[1] == 0x00
        && (bytes[2] == 0x01 || bytes[2] == 0x02)
        && bytes[3] == 0x00
    {
        let count = u16::from_le_bytes([bytes[4], bytes[5]]);
        if count >= 1 && bytes.len() >= 6 + usize::from(count) * 16 {
            return Some("image/x-icon");
        }
    }
    // BMP ('BM' + valid DIB header size)
    if bytes.len() >= 26 && bytes[0] == b'B' && bytes[1] == b'M' {
        let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
        if matches!(dib_size, 12 | 40 | 52 | 56 | 64 | 108 | 124) {
            return Some("image/bmp");
        }
    }
    // TIFF (little-endian II*\0 or big-endian MM\0*)
    if bytes.starts_with(&[0x49, 0x49, 0x2A, 0x00]) || bytes.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        return Some("image/tiff");
    }
    // ISO BMFF (`ftyp` box) for AVIF / HEIC / HEIF
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let major = &bytes[8..12];
        if let Some(m) = classify_isobmff_brand(major) {
            return Some(m);
        }
        // Check compatible brands within the ftyp box (bounded to first 64 bytes)
        let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        let end = box_size.min(bytes.len()).min(64);
        let mut off = 16;
        while off + 4 <= end {
            if let Some(m) = classify_isobmff_brand(&bytes[off..off + 4]) {
                return Some(m);
            }
            off += 4;
        }
    }
    // Plain SVG XML
    if looks_like_svg_xml(bytes) {
        return Some("image/svg+xml");
    }
    // Gzip-compressed SVGZ (1F 8B): safely decompress bounded prefix to inspect for `<svg`
    if bytes.len() >= 10 && bytes[0] == 0x1F && bytes[1] == 0x8B {
        let mut decoder = GzDecoder::new(bytes).take(SVG_SNIFF_MAX_BYTES as u64);
        let mut prefix = Vec::with_capacity(512);
        if decoder.read_to_end(&mut prefix).is_ok() && looks_like_svg_xml(&prefix) {
            return Some("image/svg+xml");
        }
    }
    None
}

fn classify_isobmff_brand(brand: &[u8]) -> Option<&'static str> {
    match brand {
        b"avif" | b"avis" => Some("image/avif"),
        b"heic" | b"heix" | b"hevc" | b"hevx" => Some("image/heic"),
        b"mif1" | b"msf1" | b"heif" => Some("image/heif"),
        _ => None,
    }
}

/// Checks whether UTF-8 bytes begin with an `<svg` root element (skipping optional
/// UTF-8 BOM, whitespace, XML declarations `<?...?>`, `<!DOCTYPE ...>`, and `<!-- ... -->`
/// comments within the bounded prefix).
fn looks_like_svg_xml(bytes: &[u8]) -> bool {
    let slice = if bytes.len() > SVG_SNIFF_MAX_BYTES {
        // Walk back to a valid UTF-8 boundary so multi-byte characters at the cutoff don't reject valid SVG.
        let mut end = SVG_SNIFF_MAX_BYTES;
        while end > 0 && (bytes[end] & 0xC0) == 0x80 {
            end -= 1;
        }
        &bytes[..end]
    } else {
        bytes
    };
    let Ok(text) = std::str::from_utf8(slice) else {
        return false;
    };
    let mut s = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("<!--") {
            let Some(end) = rest.find("-->") else {
                return false;
            };
            s = &rest[end + 3..];
            continue;
        }
        if let Some(rest) = s.strip_prefix("<?") {
            let Some(end) = rest.find("?>") else {
                return false;
            };
            s = &rest[end + 2..];
            continue;
        }
        if s.len() >= 9 && s[..9].eq_ignore_ascii_case("<!doctype") {
            // Skip DOCTYPE (including optional internal subset `[ ... ]>`)
            let Some(gt) = find_doctype_end(s) else {
                return false;
            };
            s = &s[gt + 1..];
            continue;
        }
        break;
    }
    // Check `<svg` followed by whitespace, `>`, `:`, or `/` (avoid matching `<svgfoo`)
    let lower_prefix = s.as_bytes();
    if lower_prefix.len() < 4 {
        return false;
    }
    let is_svg_tag = lower_prefix[0] == b'<'
        && lower_prefix[1].eq_ignore_ascii_case(&b's')
        && lower_prefix[2].eq_ignore_ascii_case(&b'v')
        && lower_prefix[3].eq_ignore_ascii_case(&b'g')
        && (lower_prefix.len() == 4
            || matches!(
                lower_prefix[4],
                b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'
            ));
    if is_svg_tag {
        return true;
    }
    // Also tolerate namespace-prefixed root tags such as `<svg:svg ...>`
    if let Some(rest) = s.strip_prefix('<')
        && let Some(colon) = rest.find(':')
        && colon > 0
        && colon <= 16
        && rest[..colon]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        let after = &rest.as_bytes()[colon + 1..];
        return after.len() >= 3
            && after[0].eq_ignore_ascii_case(&b's')
            && after[1].eq_ignore_ascii_case(&b'v')
            && after[2].eq_ignore_ascii_case(&b'g')
            && (after.len() == 3
                || matches!(after[3], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'));
    }
    false
}

fn find_doctype_end(s: &str) -> Option<usize> {
    let mut bracket_depth = 0usize;
    let mut in_quote: Option<u8> = None;
    for (idx, b) in s.bytes().enumerate() {
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => in_quote = Some(b),
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b'>' if bracket_depth == 0 => return Some(idx),
            _ => {}
        }
    }
    None
}

/// Returns true if `bytes` is a valid PNG containing an `acTL` animation control chunk
/// before the first `IDAT` chunk (indicating an APNG file).
pub fn is_apng_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 33 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return false;
    }
    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([
            bytes[pos],
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
        ]) as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        if chunk_type == b"acTL" {
            // `acTL` payload has num_frames (u32 BE) + num_plays (u32 BE)
            if len == 8 && pos + 16 <= bytes.len() {
                let num_frames = u32::from_be_bytes([
                    bytes[pos + 8],
                    bytes[pos + 9],
                    bytes[pos + 10],
                    bytes[pos + 11],
                ]);
                return num_frames > 1;
            }
            return true;
        }
        if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            return false;
        }
        let Some(next) = pos.checked_add(12).and_then(|n| n.checked_add(len)) else {
            return false;
        };
        pos = next;
    }
    false
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    #[test]
    fn normalizes_aliases_and_strips_parameters() {
        assert_eq!(normalize_image_mime("image/JPG"), Some("image/jpeg"));
        assert_eq!(normalize_image_mime("image/apng"), Some("image/png"));
        assert_eq!(
            normalize_image_mime("image/vnd.microsoft.icon"),
            Some("image/x-icon")
        );
        assert_eq!(
            normalize_image_mime("image/svg+xml; charset=utf-8"),
            Some("image/svg+xml")
        );
        assert_eq!(normalize_image_mime("image/x-ms-bmp"), Some("image/bmp"));
        assert_eq!(normalize_image_mime("image/tif"), Some("image/tiff"));
        assert_eq!(normalize_image_mime("text/plain"), None);
    }

    #[test]
    fn detects_svg_svgz_ico_bmp_tiff_webp_avif_heic_and_apng() {
        // Plain SVG with XML prolog + comment
        let svg = b"\xEF\xBB\xBF<?xml version=\"1.0\"?>\n<!-- icon -->\n<!DOCTYPE svg PUBLIC \"-//W3C//DTD SVG 1.1//EN\" \"http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd\">\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"16\"><rect width=\"16\" height=\"16\"/></svg>";
        assert_eq!(detect_image_mime(svg), Some("image/svg+xml"));

        // Non-SVG HTML must not be detected as SVG
        assert_eq!(detect_image_mime(b"<html><body><svg></svg></body></html>"), None);

        // SVGZ (gzipped SVG)
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 10 10\"/>")
            .unwrap();
        let svgz = gz.finish().unwrap();
        assert_eq!(detect_image_mime(&svgz), Some("image/svg+xml"));

        // Minimal ICO header (1 entry)
        let mut ico = vec![0x00, 0x00, 0x01, 0x00, 0x01, 0x00];
        ico.resize(22, 0);
        assert_eq!(detect_image_mime(&ico), Some("image/x-icon"));

        // Minimal BMP header
        let mut bmp = vec![b'B', b'M'];
        bmp.resize(26, 0);
        bmp[14] = 40; // BITMAPINFOHEADER
        assert_eq!(detect_image_mime(&bmp), Some("image/bmp"));

        // TIFF
        assert_eq!(detect_image_mime(&[0x49, 0x49, 0x2A, 0x00, 0x08]), Some("image/tiff"));
        assert_eq!(detect_image_mime(&[0x4D, 0x4D, 0x00, 0x2A, 0x00]), Some("image/tiff"));

        // AVIF / HEIC ftyp
        let avif = b"\x00\x00\x00\x14ftypavif\x00\x00\x00\x00mif1";
        assert_eq!(detect_image_mime(avif), Some("image/avif"));
        let heic = b"\x00\x00\x00\x14ftypheic\x00\x00\x00\x00mif1";
        assert_eq!(detect_image_mime(heic), Some("image/heic"));

        // APNG detection
        let mut apng = Vec::new();
        apng.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        // IHDR (13 bytes)
        apng.extend_from_slice(&13u32.to_be_bytes());
        apng.extend_from_slice(b"IHDR");
        apng.extend_from_slice(&[0u8; 13]);
        apng.extend_from_slice(&[0u8; 4]); // CRC
        // acTL (8 bytes: num_frames=2, num_plays=0)
        apng.extend_from_slice(&8u32.to_be_bytes());
        apng.extend_from_slice(b"acTL");
        apng.extend_from_slice(&2u32.to_be_bytes());
        apng.extend_from_slice(&0u32.to_be_bytes());
        apng.extend_from_slice(&[0u8; 4]); // CRC
        // IDAT
        apng.extend_from_slice(&0u32.to_be_bytes());
        apng.extend_from_slice(b"IDAT");
        apng.extend_from_slice(&[0u8; 4]);
        assert_eq!(detect_image_mime(&apng), Some("image/png"));
        assert!(is_apng_bytes(&apng));
    }
}
