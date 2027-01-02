use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVersion {
    pub len: u64,
    pub modified_ns: u128,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservedFileState {
    Present(FileVersion),
    Absent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservationCheckError {
    NotObserved { path: PathBuf },
    StaleVersion { path: PathBuf, expected: String, actual: String },
    UnexpectedlyExists { path: PathBuf },
    UnexpectedlyMissing { path: PathBuf },
    Io { path: PathBuf, reason: String },
}

impl ObservationCheckError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotObserved { .. } => "FS_NOT_OBSERVED",
            Self::StaleVersion { .. } => "FS_STALE_VERSION",
            Self::UnexpectedlyExists { .. } => "FS_ALREADY_EXISTS",
            Self::UnexpectedlyMissing { .. } => "FS_MISSING",
            Self::Io { .. } => "FS_IO_ERROR",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::NotObserved { path } => format!(
                "修改前必须先用 workspace_read 读取目标文件 {}（代码: FS_NOT_OBSERVED）。",
                path.display()
            ),
            Self::StaleVersion { path, .. } => format!(
                "文件 {} 在上次读取后已被外部修改（CAS 校验失败，代码: FS_STALE_VERSION），请重新 workspace_read 后再修改。",
                path.display()
            ),
            Self::UnexpectedlyExists { path } => format!(
                "文件 {} 已存在且尚未通过 workspace_read 观测，禁止盲目覆写（请先读取并显式传 overwrite=true，或改用 workspace_patch）。",
                path.display()
            ),
            Self::UnexpectedlyMissing { path } => format!(
                "目标文件 {} 已不存在，请重新确认路径。",
                path.display()
            ),
            Self::Io { path, reason } => format!(
                "校验文件 {} 状态失败: {reason}",
                path.display()
            ),
        }
    }
}

pub fn compute_file_version_from_bytes(meta: &fs::Metadata, bytes: &[u8]) -> FileVersion {
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    FileVersion {
        len: meta.len(),
        modified_ns,
        sha256: hex::encode(hasher.finalize()),
    }
}

pub fn compute_large_file_range_version(
    meta: &fs::Metadata,
    start_line: usize,
    end_line: usize,
    range_bytes: &[u8],
) -> FileVersion {
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(range_bytes);
    FileVersion {
        len: meta.len(),
        modified_ns,
        sha256: format!(
            "range:{start_line}-{end_line}:{}",
            hex::encode(hasher.finalize())
        ),
    }
}

pub fn inspect_disk_file_version(path: &Path) -> Result<ObservedFileState, ObservationCheckError> {
    match fs::metadata(path) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(ObservationCheckError::Io {
                    path: path.to_path_buf(),
                    reason: "目标不是普通文件".into(),
                });
            }
            let bytes = fs::read(path).map_err(|e| ObservationCheckError::Io {
                path: path.to_path_buf(),
                reason: e.to_string(),
            })?;
            Ok(ObservedFileState::Present(compute_file_version_from_bytes(
                &meta, &bytes,
            )))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ObservedFileState::Absent),
        Err(err) => Err(ObservationCheckError::Io {
            path: path.to_path_buf(),
            reason: err.to_string(),
        }),
    }
}

/// Session-scoped read-before-write & optimistic CAS tracker.
#[derive(Debug, Default)]
pub struct ObservedStateGate {
    entries: DashMap<PathBuf, ObservedFileState>,
}

impl ObservedStateGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_present(&self, real_path: PathBuf, version: FileVersion) {
        self.entries
            .insert(real_path, ObservedFileState::Present(version));
    }

    pub fn record_absent(&self, real_path: PathBuf) {
        self.entries.insert(real_path, ObservedFileState::Absent);
    }

    pub fn record_from_disk(&self, real_path: &Path) -> Result<ObservedFileState, ObservationCheckError> {
        let state = inspect_disk_file_version(real_path)?;
        self.entries.insert(real_path.to_path_buf(), state.clone());
        Ok(state)
    }

    pub fn get(&self, real_path: &Path) -> Option<ObservedFileState> {
        self.entries.get(real_path).map(|v| v.clone())
    }

    /// Require that `real_path` was previously observed as `Present` AND still matches disk CAS.
    pub fn verify_observed_present_and_fresh(
        &self,
        real_path: &Path,
    ) -> Result<FileVersion, ObservationCheckError> {
        let Some(observed) = self.get(real_path) else {
            return Err(ObservationCheckError::NotObserved {
                path: real_path.to_path_buf(),
            });
        };
        let expected = match observed {
            ObservedFileState::Present(v) => v,
            ObservedFileState::Absent => {
                return Err(ObservationCheckError::NotObserved {
                    path: real_path.to_path_buf(),
                });
            }
        };
        if expected.sha256.starts_with("range:") {
            match fs::metadata(real_path) {
                Ok(meta) if meta.is_file() => {
                    let modified_ns = meta
                        .modified()
                        .ok()
                        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    if meta.len() != expected.len || modified_ns != expected.modified_ns {
                        return Err(ObservationCheckError::StaleVersion {
                            path: real_path.to_path_buf(),
                            expected: format!("len={} mtime={}", expected.len, expected.modified_ns),
                            actual: format!("len={} mtime={}", meta.len(), modified_ns),
                        });
                    }
                    return Ok(FileVersion {
                        len: meta.len(),
                        modified_ns,
                        sha256: expected.sha256,
                    });
                }
                Ok(_) => {
                    return Err(ObservationCheckError::Io {
                        path: real_path.to_path_buf(),
                        reason: "目标不是普通文件".into(),
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(ObservationCheckError::UnexpectedlyMissing {
                        path: real_path.to_path_buf(),
                    });
                }
                Err(err) => {
                    return Err(ObservationCheckError::Io {
                        path: real_path.to_path_buf(),
                        reason: err.to_string(),
                    });
                }
            }
        }
        match inspect_disk_file_version(real_path)? {
            ObservedFileState::Absent => Err(ObservationCheckError::UnexpectedlyMissing {
                path: real_path.to_path_buf(),
            }),
            ObservedFileState::Present(actual) => {
                if actual.sha256 != expected.sha256 || actual.len != expected.len {
                    Err(ObservationCheckError::StaleVersion {
                        path: real_path.to_path_buf(),
                        expected: expected.sha256,
                        actual: actual.sha256,
                    })
                } else {
                    Ok(actual)
                }
            }
        }
    }

    /// Check `workspace_write` safety:
    /// - If target does not exist on disk: allowed (`create_if_absent`).
    /// - If target exists on disk: requires `overwrite=true` AND prior observation with fresh CAS.
    pub fn verify_for_write(
        &self,
        real_path: &Path,
        overwrite: bool,
    ) -> Result<bool, ObservationCheckError> {
        if let Some(ObservedFileState::Present(expected)) = self.get(real_path)
            && expected.sha256.starts_with("range:")
        {
            match fs::metadata(real_path) {
                Ok(meta) if meta.is_file() => {
                    if !overwrite {
                        return Err(ObservationCheckError::UnexpectedlyExists {
                            path: real_path.to_path_buf(),
                        });
                    }
                    let modified_ns = meta
                        .modified()
                        .ok()
                        .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    if meta.len() != expected.len || modified_ns != expected.modified_ns {
                        return Err(ObservationCheckError::StaleVersion {
                            path: real_path.to_path_buf(),
                            expected: format!("len={} mtime={}", expected.len, expected.modified_ns),
                            actual: format!("len={} mtime={}", meta.len(), modified_ns),
                        });
                    }
                    return Ok(true);
                }
                Ok(_) => {
                    return Err(ObservationCheckError::Io {
                        path: real_path.to_path_buf(),
                        reason: "目标不是普通文件".into(),
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(err) => {
                    return Err(ObservationCheckError::Io {
                        path: real_path.to_path_buf(),
                        reason: err.to_string(),
                    });
                }
            }
        }
        match inspect_disk_file_version(real_path)? {
            ObservedFileState::Absent => Ok(false),
            ObservedFileState::Present(actual) => {
                if !overwrite {
                    return Err(ObservationCheckError::UnexpectedlyExists {
                        path: real_path.to_path_buf(),
                    });
                }
                let Some(ObservedFileState::Present(expected)) = self.get(real_path) else {
                    return Err(ObservationCheckError::NotObserved {
                        path: real_path.to_path_buf(),
                    });
                };
                if actual.sha256 != expected.sha256 || actual.len != expected.len {
                    return Err(ObservationCheckError::StaleVersion {
                        path: real_path.to_path_buf(),
                        expected: expected.sha256,
                        actual: actual.sha256,
                    });
                }
                Ok(true)
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn gate_enforces_read_before_write_and_cas() {
        let tmp = TempDir::new().expect("tempdir");
        let file = tmp.path().join("sample.txt");
        fs::write(&file, "hello v1\n").expect("write");
        let real = fs::canonicalize(&file).expect("canon");

        let gate = ObservedStateGate::new();
        // Unread file must be rejected
        let err = gate.verify_observed_present_and_fresh(&real).unwrap_err();
        assert_eq!(err.code(), "FS_NOT_OBSERVED");

        // Record observation -> passes
        gate.record_from_disk(&real).expect("record");
        assert!(gate.verify_observed_present_and_fresh(&real).is_ok());

        // External edit -> CAS stale error
        fs::write(&real, "hello v2 modified externally\n").expect("ext write");
        let err = gate.verify_observed_present_and_fresh(&real).unwrap_err();
        assert_eq!(err.code(), "FS_STALE_VERSION");

        // Re-read -> passes again
        gate.record_from_disk(&real).expect("re-record");
        assert!(gate.verify_observed_present_and_fresh(&real).is_ok());
    }

    #[test]
    fn gate_verify_for_write_blocks_blind_overwrite() {
        let tmp = TempDir::new().expect("tempdir");
        let existing = tmp.path().join("exist.txt");
        let fresh = tmp.path().join("new.txt");
        fs::write(&existing, "data").expect("write");

        let gate = ObservedStateGate::new();
        // New file is allowed even without overwrite
        assert!(!gate.verify_for_write(&fresh, false).expect("new"));
        // Existing file without overwrite -> rejected
        let err = gate.verify_for_write(&existing, false).unwrap_err();
        assert_eq!(err.code(), "FS_ALREADY_EXISTS");
        // Existing file with overwrite=true but unread -> rejected
        let err = gate.verify_for_write(&existing, true).unwrap_err();
        assert_eq!(err.code(), "FS_NOT_OBSERVED");
        // Read then overwrite=true -> allowed
        gate.record_from_disk(&existing).expect("record");
        assert!(gate.verify_for_write(&existing, true).expect("overwrite"));
    }
}
