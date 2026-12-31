use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use an0_protocol::HistoryImageRef;
use regex::Regex;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use thiserror::Error;
use uuid::Uuid;

pub const DEFAULT_MAX_MEDIA_READ_BYTES: u64 = 100 * 1024 * 1024;
const ALLOWED_EXTS: &[(&str, &str)] = &[
    ("jpg", "image/jpeg"),
    ("png", "image/png"),
    ("webp", "image/webp"),
    ("gif", "image/gif"),
];

static MEDIA_UUID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
        .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCategory {
    User,
    Assistant,
}

#[derive(Debug, Error)]
pub enum MediaStoreError {
    #[error("invalid_media_id")]
    InvalidMediaId,
    #[error("invalid_image_input")]
    InvalidImageInput,
    #[error("media_not_found")]
    MediaNotFound,
    #[error("media_too_large")]
    MediaTooLarge,
    #[error("media I/O error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone)]
pub struct LoadedMedia {
    pub id: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// First 32 lowercase hex chars of SHA-256(owner).
pub fn owner_hash_prefix(owner: &str) -> String {
    let digest = Sha256::digest(owner.as_bytes());
    hex::encode(&digest[..16])
}

/// Magic-byte MIME detection matching `common.js:getImageMimeType` (plus stricter WebP check).
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 4 {
        return None;
    }
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF8") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"RIFF") && (bytes.len() < 12 || &bytes[8..12] == b"WEBP") {
        return Some("image/webp");
    }
    None
}

fn mime_to_ext(mime: &str) -> Option<&'static str> {
    match mime.trim().to_ascii_lowercase().as_str() {
        "image/jpeg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct HistoryMediaStore {
    pictures_dir: PathBuf,
    ai_pictures_dir: PathBuf,
}

impl HistoryMediaStore {
    pub fn new(pictures_dir: PathBuf, ai_pictures_dir: PathBuf) -> Self {
        Self { pictures_dir, ai_pictures_dir }
    }

    pub fn save_image(
        &self,
        owner: &str,
        category: MediaCategory,
        bytes: &[u8],
        declared_mime: Option<&str>,
        caption: Option<&str>,
    ) -> Result<HistoryImageRef, MediaStoreError> {
        if bytes.is_empty() {
            return Err(MediaStoreError::InvalidImageInput);
        }
        let mime = detect_image_mime(bytes)
            .or_else(|| declared_mime.and_then(|m| mime_to_ext(m).map(|_| m)))
            .ok_or(MediaStoreError::InvalidImageInput)?;
        let ext = mime_to_ext(mime).ok_or(MediaStoreError::InvalidImageInput)?;

        let owner_dir = self.category_dir(category).join(owner_hash_prefix(owner));
        ensure_dir_0700(&owner_dir)?;

        let id = Uuid::new_v4().hyphenated().to_string();
        let target = owner_dir.join(format!("{id}.{ext}"));

        let mut tmp = NamedTempFile::new_in(&owner_dir)?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&target).map_err(|e| MediaStoreError::Io(e.error))?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;

        let clean_caption = caption
            .map(|c| c.trim().chars().take(240).collect::<String>())
            .filter(|c| !c.is_empty());

        Ok(HistoryImageRef {
            id,
            mime_type: mime.to_string(),
            size_bytes: bytes.len() as u64,
            caption: clean_caption,
        })
    }

    /// Reads an image owned by `owner`. Searches `ai_pictures` first, then `pictures`.
    /// Rejects invalid UUIDs, symlinks, non-regular files, and files exceeding `max_bytes`.
    pub fn read_image(
        &self,
        owner: &str,
        media_id: &str,
        max_bytes: u64,
    ) -> Result<LoadedMedia, MediaStoreError> {
        let trimmed = media_id.trim();
        if !MEDIA_UUID_RE.is_match(trimmed) {
            return Err(MediaStoreError::InvalidMediaId);
        }
        let id = trimmed.to_ascii_lowercase();
        let hash = owner_hash_prefix(owner);
        let limit = if max_bytes == 0 { DEFAULT_MAX_MEDIA_READ_BYTES } else { max_bytes };

        for base in [&self.ai_pictures_dir, &self.pictures_dir] {
            let dir = base.join(&hash);
            for (ext, fallback_mime) in ALLOWED_EXTS {
                let candidate = dir.join(format!("{id}.{ext}"));
                let meta = match fs::symlink_metadata(&candidate) {
                    Ok(m) => m,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(MediaStoreError::Io(e)),
                };
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(MediaStoreError::MediaNotFound);
                }
                let size = meta.len();
                if size == 0 || size > limit {
                    return Err(MediaStoreError::MediaTooLarge);
                }
                let bytes = fs::read(&candidate)?;
                let mime = detect_image_mime(&bytes).unwrap_or(fallback_mime);
                if mime_to_ext(mime).is_none() {
                    return Err(MediaStoreError::InvalidImageInput);
                }
                return Ok(LoadedMedia { id, mime_type: mime.to_string(), bytes });
            }
        }
        Err(MediaStoreError::MediaNotFound)
    }

    fn category_dir(&self, category: MediaCategory) -> &Path {
        match category {
            MediaCategory::User => &self.pictures_dir,
            MediaCategory::Assistant => &self.ai_pictures_dir,
        }
    }
}

fn ensure_dir_0700(dir: &Path) -> Result<(), io::Error> {
    if !dir.exists() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    const PNG_BYTES: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00];

    #[test]
    fn saves_reads_isolates_owners_and_blocks_symlinks() {
        let dir = TempDir::new().unwrap();
        let store = HistoryMediaStore::new(dir.path().join("pictures"), dir.path().join("ai_pictures"));

        let saved = store
            .save_image("mobile_u1", MediaCategory::User, PNG_BYTES, Some("image/jpeg"), Some("test"))
            .unwrap();
        // Sniffed magic bytes win over declared MIME
        assert_eq!(saved.mime_type, "image/png");

        let loaded = store.read_image("mobile_u1", &saved.id, DEFAULT_MAX_MEDIA_READ_BYTES).unwrap();
        assert_eq!(loaded.bytes, PNG_BYTES);
        // Cross-owner isolation
        assert!(matches!(
            store.read_image("mobile_u2", &saved.id, DEFAULT_MAX_MEDIA_READ_BYTES),
            Err(MediaStoreError::MediaNotFound)
        ));
        // Path traversal rejected
        assert!(matches!(
            store.read_image("mobile_u1", "../../etc/passwd", DEFAULT_MAX_MEDIA_READ_BYTES),
            Err(MediaStoreError::InvalidMediaId)
        ));

        // Symlink must be rejected
        let secret_file = dir.path().join("secret.png");
        fs::write(&secret_file, PNG_BYTES).unwrap();
        let evil_id = Uuid::new_v4().hyphenated().to_string();
        let owner_dir = dir.path().join("ai_pictures").join(owner_hash_prefix("mobile_u1"));
        fs::create_dir_all(&owner_dir).unwrap();
        symlink(&secret_file, owner_dir.join(format!("{evil_id}.png"))).unwrap();
        assert!(matches!(
            store.read_image("mobile_u1", &evil_id, DEFAULT_MAX_MEDIA_READ_BYTES),
            Err(MediaStoreError::MediaNotFound)
        ));
    }
}
