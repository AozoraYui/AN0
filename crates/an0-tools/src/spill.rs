use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const DEFAULT_SPILL_MARKER: &str = "\n…[中间省略]…\n";
pub const DEFAULT_SPILL_INLINE_CHARS: usize = 12_000;
pub const DEFAULT_SPILL_MAX_AGE_SECS: u64 = 24 * 60 * 60;

/// Head+tail truncation strictly on Unicode scalar (`char`) boundaries.
/// Preserves 50% head and 50% tail of the available budget after subtracting `marker`.
pub fn head_tail_truncate(text: &str, max_chars: usize, marker: &str) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let marker_chars = marker.chars().count();
    if max_chars <= marker_chars + 2 {
        return text.chars().take(max_chars).collect();
    }
    let avail = max_chars - marker_chars;
    let head_len = avail.div_ceil(2);
    let tail_len = avail / 2;

    let head: String = text.chars().take(head_len).collect();
    let tail: String = if tail_len == 0 {
        String::new()
    } else {
        let skip = total.saturating_sub(tail_len);
        text.chars().skip(skip).collect()
    };
    format!("{head}{marker}{tail}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpillRef {
    pub locator: PathBuf,
    pub bytes: usize,
    pub total_chars: usize,
    pub retrieval_hint: String,
}

#[derive(Debug, Clone)]
pub struct SpillOutcome {
    pub inline_text: String,
    pub spilled: Option<SpillRef>,
    pub truncated: bool,
}

/// Session-isolated local spill store for oversized tool outputs.
///
/// Security invariants:
/// - Root dir `<data_dir>/spill/` is `0o700`.
/// - Session subdir is `sha256(user_id + ":" + scope_id)[..16]` (`0o700`).
/// - Files are written exclusively via `create_new(true).mode(0o600)` so pre-planted
///   symlinks cannot redirect writes.
/// - Failures fall back gracefully to inline head+tail truncation without failing the tool call.
#[derive(Debug, Clone)]
pub struct SpillStore {
    root_dir: PathBuf,
    max_age: Duration,
}

impl SpillStore {
    pub fn new(root_dir: PathBuf, max_age: Duration) -> Self {
        Self { root_dir, max_age }
    }

    pub fn from_data_dir(data_dir: &Path, max_age_hours: u64) -> Self {
        let secs = max_age_hours.clamp(1, 168) * 3600;
        Self::new(data_dir.join("spill"), Duration::from_secs(secs))
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn session_dir_name(user_id: &str, scope_id: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(user_id.as_bytes());
        hasher.update(b":");
        hasher.update(scope_id.as_bytes());
        let digest = hex::encode(hasher.finalize());
        digest[..16].to_string()
    }

    pub fn session_dir(&self, user_id: &str, scope_id: &str) -> PathBuf {
        self.root_dir.join(Self::session_dir_name(user_id, scope_id))
    }

    /// Ensure `<root>/` and `<root>/<session_hash>/` exist with `0o700` permissions and return
    /// the canonical session directory path (to be mounted as a read-only workspace root).
    pub fn ensure_session_dir(&self, user_id: &str, scope_id: &str) -> Result<PathBuf, String> {
        ensure_private_dir(&self.root_dir)?;
        let session = self.session_dir(user_id, scope_id);
        ensure_private_dir(&session)?;
        self.cleanup_expired_best_effort();
        fs::canonicalize(&session).map_err(|e| format!("canonicalize spill session dir failed: {e}"))
    }

    /// Spill `content` if its char count exceeds `inline_budget`.
    /// Returns inline head+tail retained text plus optional `SpillRef` when spilled to disk.
    pub fn spill_if_oversized(
        &self,
        user_id: &str,
        scope_id: &str,
        tool_name: &str,
        content: &str,
        inline_budget: usize,
    ) -> SpillOutcome {
        let budget = inline_budget.max(512);
        let total_chars = content.chars().count();
        if total_chars <= budget {
            return SpillOutcome {
                inline_text: content.to_string(),
                spilled: None,
                truncated: false,
            };
        }

        let inline_body = head_tail_truncate(content, budget, DEFAULT_SPILL_MARKER);
        match self.write_spill_file(user_id, scope_id, tool_name, content) {
            Ok(spill_ref) => {
                let inline_text = format!(
                    "{inline_body}\n\n[完整输出共 {} 字节（{} 字符）已保存至 `{}`；{}]",
                    spill_ref.bytes,
                    spill_ref.total_chars,
                    spill_ref.locator.display(),
                    spill_ref.retrieval_hint
                );
                SpillOutcome {
                    inline_text,
                    spilled: Some(spill_ref),
                    truncated: true,
                }
            }
            Err(_) => SpillOutcome {
                inline_text: inline_body,
                spilled: None,
                truncated: true,
            },
        }
    }

    pub fn write_spill_file(
        &self,
        user_id: &str,
        scope_id: &str,
        tool_name: &str,
        content: &str,
    ) -> Result<SpillRef, String> {
        let session_dir = self.ensure_session_dir(user_id, scope_id)?;
        let safe_tool: String = tool_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .take(32)
            .collect();
        let safe_tool = if safe_tool.is_empty() {
            "tool".to_string()
        } else {
            safe_tool
        };
        let filename = format!("{safe_tool}_{}.txt", Uuid::new_v4().simple());
        let file_path = session_dir.join(filename);

        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&file_path)
            .map_err(|e| format!("create spill file failed: {e}"))?;
        file.write_all(content.as_bytes())
            .map_err(|e| format!("write spill file failed: {e}"))?;
        let _ = file.sync_data();

        let canonical = fs::canonicalize(&file_path).unwrap_or(file_path);
        let retrieval_hint = format!(
            "请使用 workspace_read 或 workspace_search 查阅 {}，不要重复执行原命令或请求。",
            canonical.display()
        );
        Ok(SpillRef {
            locator: canonical,
            bytes: content.len(),
            total_chars: content.chars().count(),
            retrieval_hint,
        })
    }

    fn cleanup_expired_best_effort(&self) {
        let now = SystemTime::now();
        let Ok(entries) = fs::read_dir(&self.root_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if let Ok(age) = now.duration_since(modified)
                && age > self.max_age
            {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing to use symlinked spill dir: {}", dir.display()));
        }
        if !meta.is_dir() {
            return Err(format!("spill path is not a directory: {}", dir.display()));
        }
    } else {
        fs::create_dir_all(dir).map_err(|e| format!("create spill dir failed: {e}"))?;
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn head_tail_truncate_preserves_both_ends_and_unicode_boundaries() {
        let s = format!("HEAD-开始-{}TAIL-报错结尾", "中".repeat(500));
        let out = head_tail_truncate(&s, 80, "\n…[中间省略]…\n");
        assert!(out.chars().count() <= 80);
        assert!(out.starts_with("HEAD-开始-"));
        assert!(out.ends_with("TAIL-报错结尾"));
        assert!(out.contains("…[中间省略]…"));
    }

    #[test]
    fn spill_store_creates_0600_files_and_isolates_sessions() {
        let tmp = TempDir::new().expect("tempdir");
        let store = SpillStore::from_data_dir(tmp.path(), 24);
        let big = format!("START-LINE\n{}\nEND-ERROR-LINE", "x".repeat(4000));
        let outcome = store.spill_if_oversized("u1", "s1", "shell_exec", &big, 600);
        assert!(outcome.truncated);
        let spill = outcome.spilled.expect("should spill");
        assert!(spill.locator.exists());
        let mode = fs::metadata(&spill.locator).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(fs::read_to_string(&spill.locator).expect("read"), big);
        assert!(outcome.inline_text.contains("START-LINE"));
        assert!(outcome.inline_text.contains("END-ERROR-LINE"));
        assert!(outcome.inline_text.contains(&spill.locator.display().to_string()));

        // Different user/scope gets a different isolated directory
        let dir_u1 = store.session_dir("u1", "s1");
        let dir_u2 = store.session_dir("u2", "s1");
        assert_ne!(dir_u1, dir_u2);
    }

    #[test]
    fn spill_store_refuses_symlinked_session_dir_and_falls_back_cleanly() {
        let tmp = TempDir::new().expect("tempdir");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).expect("outside");
        let store = SpillStore::from_data_dir(tmp.path(), 24);
        fs::create_dir_all(store.root_dir()).expect("root");
        let session_path = store.session_dir("u1", "s1");
        symlink(&outside, &session_path).expect("symlink");

        // write_spill_file must reject symlinked session dir
        assert!(store.write_spill_file("u1", "s1", "shell_exec", "abc").is_err());
        // spill_if_oversized must fall back gracefully without erroring
        let big = format!("A{}Z", "m".repeat(2000));
        let out = store.spill_if_oversized("u1", "s1", "shell_exec", &big, 600);
        assert!(out.truncated);
        assert!(out.spilled.is_none());
        assert!(out.inline_text.starts_with('A'));
        assert!(out.inline_text.ends_with('Z'));
    }
}
