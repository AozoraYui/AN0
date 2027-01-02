//! Phase V3-2.2: Per-Turn File Checkpoint & One-Click Undo (`TurnCheckpointStore` + `workspace_undo`)
//! plus concise Unified Diff generation for workspace edits.

use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::file_access::{PathCheckOptions, check_path_allowed_for_write};
use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};

/// Maximum number of turn checkpoints retained per session before oldest are pruned.
const DEFAULT_MAX_TURNS_PER_SESSION: usize = 30;
/// Maximum bytes backed up per individual file snapshot (prevents backing up huge binaries).
const MAX_SNAPSHOT_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Default character budget for a single file's unified diff preview.
pub const DEFAULT_DIFF_PREVIEW_MAX_CHARS: usize = 4_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointFileEntry {
    pub target_path: String,
    pub existed: bool,
    pub snapshot_file: Option<String>,
    pub mode: Option<u32>,
    pub tool: String,
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnCheckpointManifest {
    pub session_key: String,
    pub turn_id: String,
    pub created_at_ms: i64,
    pub undone: bool,
    pub undone_at_ms: Option<i64>,
    pub files: Vec<CheckpointFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoFileOutcome {
    pub path: String,
    /// `"restored"` | `"deleted_created_file"` | `"already_absent"`
    pub action: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoTurnOutcome {
    pub turn_id: String,
    pub dry_run: bool,
    pub files: Vec<UndoFileOutcome>,
}

#[derive(Debug)]
pub struct TurnCheckpointStore {
    root_dir: PathBuf,
    max_turns_per_session: usize,
    lock: Mutex<()>,
}

impl TurnCheckpointStore {
    pub fn from_data_dir(data_dir: &Path) -> Self {
        Self {
            root_dir: data_dir.join("checkpoints"),
            max_turns_per_session: DEFAULT_MAX_TURNS_PER_SESSION,
            lock: Mutex::new(()),
        }
    }

    pub fn with_root_dir(root_dir: PathBuf, max_turns_per_session: usize) -> Self {
        Self {
            root_dir,
            max_turns_per_session: max_turns_per_session.max(1),
            lock: Mutex::new(()),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    fn session_dir(&self, session_key: &str) -> PathBuf {
        let mut h = Sha256::new();
        h.update(session_key.as_bytes());
        let slug = hex::encode(&h.finalize()[..12]);
        self.root_dir.join(slug)
    }

    fn sanitize_turn_id(turn_id: &str) -> String {
        let cleaned: String = turn_id
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .take(64)
            .collect();
        if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
            format!("turn-{}", &Uuid::new_v4().simple().to_string()[..12])
        } else {
            cleaned
        }
    }

    fn turn_dir(&self, session_key: &str, turn_id: &str) -> PathBuf {
        self.session_dir(session_key)
            .join(Self::sanitize_turn_id(turn_id))
    }

    /// Capture the pre-mutation state of `target_path` for `(session_key, turn_id)`.
    /// Idempotent within the same turn: if `target_path` was already captured earlier in
    /// the same turn, the original pre-turn snapshot is preserved untouched.
    pub fn record_before_mutation(
        &self,
        session_key: &str,
        turn_id: &str,
        target_path: &Path,
        tool: &str,
    ) -> Result<(), String> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let clean_turn_id = Self::sanitize_turn_id(turn_id);
        let session_dir = self.session_dir(session_key);
        let turn_dir = session_dir.join(&clean_turn_id);
        ensure_dir_0700(&self.root_dir)?;
        ensure_dir_0700(&session_dir)?;
        ensure_dir_0700(&turn_dir)?;

        let manifest_path = turn_dir.join("manifest.json");
        let mut manifest = if manifest_path.is_file() {
            let raw = fs::read_to_string(&manifest_path)
                .map_err(|e| format!("读取检查点 manifest 失败: {e}"))?;
            serde_json::from_str::<TurnCheckpointManifest>(&raw)
                .unwrap_or_else(|_| TurnCheckpointManifest {
                    session_key: session_key.to_string(),
                    turn_id: clean_turn_id.clone(),
                    created_at_ms: Utc::now().timestamp_millis(),
                    undone: false,
                    undone_at_ms: None,
                    files: Vec::new(),
                })
        } else {
            TurnCheckpointManifest {
                session_key: session_key.to_string(),
                turn_id: clean_turn_id.clone(),
                created_at_ms: Utc::now().timestamp_millis(),
                undone: false,
                undone_at_ms: None,
                files: Vec::new(),
            }
        };

        let target_str = target_path.to_string_lossy().to_string();
        // If this path was already recorded in this turn (and turn was not undone), keep original pre-turn state.
        if !manifest.undone && manifest.files.iter().any(|f| f.target_path == target_str) {
            return Ok(());
        }
        // If the turn was previously undone and reused, reset its undone state cleanly.
        if manifest.undone {
            manifest.undone = false;
            manifest.undone_at_ms = None;
            manifest.files.clear();
        }

        let entry = match fs::symlink_metadata(target_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(format!(
                        "拒绝为非常规文件创建检查点: {}",
                        target_path.display()
                    ));
                }
                if meta.len() > MAX_SNAPSHOT_FILE_BYTES {
                    return Err(format!(
                        "文件 {} 超过检查点快照上限 ({} B)",
                        target_path.display(),
                        MAX_SNAPSHOT_FILE_BYTES
                    ));
                }
                let bytes = fs::read(target_path)
                    .map_err(|e| format!("读取检查点源文件失败: {e}"))?;
                let snap_name = format!("snap_{:03}_{}.bin", manifest.files.len(), &Uuid::new_v4().simple().to_string()[..8]);
                let snap_path = turn_dir.join(&snap_name);
                write_file_0600(&snap_path, &bytes)?;
                CheckpointFileEntry {
                    target_path: target_str,
                    existed: true,
                    snapshot_file: Some(snap_name),
                    mode: Some(meta.permissions().mode()),
                    tool: tool.to_string(),
                    recorded_at_ms: Utc::now().timestamp_millis(),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => CheckpointFileEntry {
                target_path: target_str,
                existed: false,
                snapshot_file: None,
                mode: None,
                tool: tool.to_string(),
                recorded_at_ms: Utc::now().timestamp_millis(),
            },
            Err(e) => return Err(format!("读取目标文件状态失败: {e}")),
        };

        manifest.files.push(entry);
        let serialized = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| format!("序列化检查点 manifest 失败: {e}"))?;
        write_file_0600(&manifest_path, &serialized)?;
        self.prune_session_locked(&session_dir);
        Ok(())
    }

    /// List turn checkpoints for `session_key`, newest first.
    pub fn list_turns(&self, session_key: &str, include_undone: bool) -> Vec<TurnCheckpointManifest> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.list_turns_locked(session_key, include_undone)
    }

    /// Check whether an active (non-undone) checkpoint with at least one file exists for `(session_key, turn_id)`.
    pub fn has_active_turn(&self, session_key: &str, turn_id: &str) -> bool {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let manifest_path = self.turn_dir(session_key, turn_id).join("manifest.json");
        let Ok(raw) = fs::read_to_string(&manifest_path) else {
            return false;
        };
        serde_json::from_str::<TurnCheckpointManifest>(&raw)
            .is_ok_and(|m| !m.undone && !m.files.is_empty())
    }

    fn list_turns_locked(
        &self,
        session_key: &str,
        include_undone: bool,
    ) -> Vec<TurnCheckpointManifest> {
        let session_dir = self.session_dir(session_key);
        let Ok(rd) = fs::read_dir(&session_dir) else {
            return Vec::new();
        };
        let mut manifests = Vec::new();
        for entry in rd.flatten() {
            let mpath = entry.path().join("manifest.json");
            let Ok(raw) = fs::read_to_string(&mpath) else {
                continue;
            };
            let Ok(m) = serde_json::from_str::<TurnCheckpointManifest>(&raw) else {
                continue;
            };
            if m.files.is_empty() {
                continue;
            }
            if !include_undone && m.undone {
                continue;
            }
            manifests.push(m);
        }
        manifests.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| b.turn_id.cmp(&a.turn_id))
        });
        manifests
    }

    /// Undo either a specific `turn_id` or the latest active checkpoint for `session_key`.
    /// Validates every path with `path_validator` before touching disk (defense-in-depth).
    pub fn undo_turn<F>(
        &self,
        session_key: &str,
        requested_turn_id: Option<&str>,
        dry_run: bool,
        mut path_validator: F,
    ) -> Result<UndoTurnOutcome, String>
    where
        F: FnMut(&Path) -> Result<PathBuf, String>,
    {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut manifest = if let Some(tid) = requested_turn_id.map(str::trim).filter(|s| !s.is_empty()) {
            let clean = Self::sanitize_turn_id(tid);
            let mpath = self.turn_dir(session_key, &clean).join("manifest.json");
            let raw = fs::read_to_string(&mpath)
                .map_err(|_| format!("未找到检查点 turn_id=`{clean}`。"))?;
            let m: TurnCheckpointManifest = serde_json::from_str(&raw)
                .map_err(|e| format!("检查点 `{clean}` 元数据损坏: {e}"))?;
            if m.undone {
                return Err(format!("检查点 `{clean}` 已撤销过，无需重复撤销。"));
            }
            m
        } else {
            let active = self.list_turns_locked(session_key, false);
            active
                .into_iter()
                .next()
                .ok_or_else(|| "当前会话没有可撤销的工作区修改检查点。".to_string())?
        };

        let turn_dir = self.turn_dir(session_key, &manifest.turn_id);
        // Phase 1: Validate every target path and preload snapshots before mutating anything
        struct PlannedRestore {
            real_path: PathBuf,
            existed: bool,
            bytes: Vec<u8>,
            mode: u32,
        }
        let mut plans = Vec::with_capacity(manifest.files.len());
        let mut seen = HashSet::new();
        for entry in manifest.files.iter().rev() {
            if !seen.insert(entry.target_path.clone()) {
                continue;
            }
            let raw_path = PathBuf::from(&entry.target_path);
            let real_path = path_validator(&raw_path)?;
            let bytes = if entry.existed {
                let snap_name = entry
                    .snapshot_file
                    .as_deref()
                    .ok_or_else(|| format!("检查点缺少 {} 的快照文件。", entry.target_path))?;
                if snap_name.contains('/') || snap_name.contains('\\') || snap_name.contains("..") {
                    return Err(format!("检查点快照文件名非法: {snap_name}"));
                }
                let snap_path = turn_dir.join(snap_name);
                fs::read(&snap_path).map_err(|e| {
                    format!("读取 {} 快照文件失败: {e}", entry.target_path)
                })?
            } else {
                Vec::new()
            };
            plans.push(PlannedRestore {
                real_path,
                existed: entry.existed,
                bytes,
                mode: entry.mode.unwrap_or(0o644),
            });
        }

        // Phase 2: Execute or dry-run
        let mut outcomes = Vec::with_capacity(plans.len());
        for plan in plans {
            if plan.existed {
                if !dry_run {
                    if let Some(parent) = plan.real_path.parent() {
                        fs::create_dir_all(parent)
                            .map_err(|e| format!("重建目录 {} 失败: {e}", parent.display()))?;
                    }
                    atomic_restore_bytes(&plan.real_path, &plan.bytes, plan.mode)?;
                }
                outcomes.push(UndoFileOutcome {
                    path: plan.real_path.to_string_lossy().to_string(),
                    action: "restored".into(),
                    bytes: plan.bytes.len(),
                });
            } else {
                let existed_now = fs::symlink_metadata(&plan.real_path).is_ok();
                if existed_now {
                    if !dry_run {
                        fs::remove_file(&plan.real_path).map_err(|e| {
                            format!("删除新建文件 {} 失败: {e}", plan.real_path.display())
                        })?;
                    }
                    outcomes.push(UndoFileOutcome {
                        path: plan.real_path.to_string_lossy().to_string(),
                        action: "deleted_created_file".into(),
                        bytes: 0,
                    });
                } else {
                    outcomes.push(UndoFileOutcome {
                        path: plan.real_path.to_string_lossy().to_string(),
                        action: "already_absent".into(),
                        bytes: 0,
                    });
                }
            }
        }

        if !dry_run {
            manifest.undone = true;
            manifest.undone_at_ms = Some(Utc::now().timestamp_millis());
            let mpath = turn_dir.join("manifest.json");
            let serialized = serde_json::to_vec_pretty(&manifest)
                .map_err(|e| format!("回写检查点状态失败: {e}"))?;
            write_file_0600(&mpath, &serialized)?;
        }

        Ok(UndoTurnOutcome {
            turn_id: manifest.turn_id,
            dry_run,
            files: outcomes,
        })
    }

    fn prune_session_locked(&self, session_dir: &Path) {
        let Ok(rd) = fs::read_dir(session_dir) else {
            return;
        };
        let mut items: Vec<(i64, PathBuf)> = Vec::new();
        for entry in rd.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let ts = fs::read_to_string(dir.join("manifest.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<TurnCheckpointManifest>(&s).ok())
                .map(|m| m.created_at_ms)
                .unwrap_or(0);
            items.push((ts, dir));
        }
        if items.len() <= self.max_turns_per_session {
            return;
        }
        items.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, old_dir) in items.into_iter().skip(self.max_turns_per_session) {
            let _ = fs::remove_dir_all(old_dir);
        }
    }
}

fn ensure_dir_0700(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!("检查点目录 {} 非普通目录或为软链，已拒绝", dir.display()));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(|e| format!("创建检查点目录 {} 失败: {e}", dir.display()))?;
        }
        Err(e) => {
            return Err(format!("读取检查点目录 {} 状态失败: {e}", dir.display()));
        }
    }
    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    Ok(())
}

fn write_file_0600(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| "无效快照路径".to_string())?;
    let tmp = parent.join(format!(".tmp-{}", Uuid::new_v4().simple()));
    {
        let mut f = fs::File::create(&tmp)
            .map_err(|e| format!("创建临时快照文件失败: {e}"))?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        f.write_all(bytes)
            .map_err(|e| format!("写入快照失败: {e}"))?;
        let _ = f.sync_all();
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("持久化快照失败: {e}")
    })?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

pub(crate) fn atomic_restore_bytes(target: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let parent = target.parent().ok_or_else(|| "无效恢复目标路径".to_string())?;
    let tmp = parent.join(format!(".an0-undo-{}", Uuid::new_v4().simple()));
    {
        let mut f = fs::File::create(&tmp)
            .map_err(|e| format!("创建临时恢复文件失败: {e}"))?;
        f.write_all(bytes)
            .map_err(|e| format!("写入恢复内容失败: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("刷盘恢复文件失败: {e}"))?;
    }
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
    fs::rename(&tmp, target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("原子恢复 {} 失败: {e}", target.display())
    })?;
    Ok(())
}

/// Generate a compact standard Unified Diff between `before` and `after` (with 3 lines of context),
/// truncated safely at `max_chars` UTF-8 char boundary.
pub fn generate_unified_diff(
    path_label: &str,
    before: &str,
    after: &str,
    max_chars: usize,
) -> String {
    if before == after {
        return String::new();
    }
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();

    // Trim common prefix and suffix first to keep DP small even on large files
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];

    #[derive(Clone, Copy)]
    enum EditOp {
        Keep(usize, usize),
        Del(usize),
        Add(usize),
    }

    let mut ops: Vec<EditOp> = Vec::new();
    for idx in 0..prefix {
        ops.push(EditOp::Keep(idx, idx));
    }

    // Use exact LCS DP when middle diff region is moderate; fall back to single block replace for massive edits
    if old_mid.len().saturating_mul(new_mid.len()) <= 400_000 {
        let m = old_mid.len();
        let n = new_mid.len();
        let mut dp = vec![vec![0u32; n + 1]; m + 1];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                if old_mid[i] == new_mid[j] {
                    dp[i][j] = dp[i + 1][j + 1] + 1;
                } else {
                    dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
                }
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                ops.push(EditOp::Keep(prefix + i, prefix + j));
                i += 1;
                j += 1;
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                ops.push(EditOp::Del(prefix + i));
                i += 1;
            } else {
                ops.push(EditOp::Add(prefix + j));
                j += 1;
            }
        }
        while i < m {
            ops.push(EditOp::Del(prefix + i));
            i += 1;
        }
        while j < n {
            ops.push(EditOp::Add(prefix + j));
            j += 1;
        }
    } else {
        for i in 0..old_mid.len() {
            ops.push(EditOp::Del(prefix + i));
        }
        for j in 0..new_mid.len() {
            ops.push(EditOp::Add(prefix + j));
        }
    }

    for k in 0..suffix {
        ops.push(EditOp::Keep(
            old_lines.len() - suffix + k,
            new_lines.len() - suffix + k,
        ));
    }

    // Group non-Keep ops into unified hunks with 3 lines of context
    const CTX: usize = 3;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < ops.len() {
        if !matches!(ops[idx], EditOp::Keep(_, _)) {
            let start = idx.saturating_sub(CTX);
            let mut end = idx + 1;
            while end < ops.len() {
                if !matches!(ops[end], EditOp::Keep(_, _)) {
                    end += 1;
                } else {
                    // Check if another change lies within 2*CTX
                    let lookahead = (end + 2 * CTX).min(ops.len());
                    if ops[end..lookahead]
                        .iter()
                        .any(|op| !matches!(op, EditOp::Keep(_, _)))
                    {
                        end += 1;
                    } else {
                        end = (end + CTX).min(ops.len());
                        break;
                    }
                }
            }
            if let Some(last) = ranges.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
            } else {
                ranges.push((start, end));
            }
            idx = end;
        } else {
            idx += 1;
        }
    }

    let mut out = format!("--- a/{path_label}\n+++ b/{path_label}\n");
    for (start, end) in ranges {
        let slice = &ops[start..end];
        let old_count = slice
            .iter()
            .filter(|op| matches!(op, EditOp::Keep(_, _) | EditOp::Del(_)))
            .count();
        let new_count = slice
            .iter()
            .filter(|op| matches!(op, EditOp::Keep(_, _) | EditOp::Add(_)))
            .count();
        let old_start = slice
            .iter()
            .find_map(|op| match *op {
                EditOp::Keep(o, _) | EditOp::Del(o) => Some(o + 1),
                EditOp::Add(_) => None,
            })
            .unwrap_or(if old_lines.is_empty() { 0 } else { 1 });
        let new_start = slice
            .iter()
            .find_map(|op| match *op {
                EditOp::Keep(_, n) | EditOp::Add(n) => Some(n + 1),
                EditOp::Del(_) => None,
            })
            .unwrap_or(if new_lines.is_empty() { 0 } else { 1 });
        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for op in slice {
            match *op {
                EditOp::Keep(o, _) => {
                    out.push(' ');
                    out.push_str(old_lines[o]);
                    out.push('\n');
                }
                EditOp::Del(o) => {
                    out.push('-');
                    out.push_str(old_lines[o]);
                    out.push('\n');
                }
                EditOp::Add(n) => {
                    out.push('+');
                    out.push_str(new_lines[n]);
                    out.push('\n');
                }
            }
        }
    }

    if max_chars > 0 && out.chars().count() > max_chars {
        let mut truncated: String = out.chars().take(max_chars).collect();
        truncated.push_str("\n…[diff truncated]");
        truncated
    } else {
        out
    }
}

/// Admin tool allowing one-click rollback of workspace edits captured in per-turn checkpoints.
pub struct WorkspaceUndoTool;

#[async_trait]
impl Tool for WorkspaceUndoTool {
    fn name(&self) -> &str {
        "workspace_undo"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &str {
        "按轮次检查点一键撤回工作区文件修改（支持新建文件删除、修改/删除文件精确还原、查看历史检查点与 dry_run 预览）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "workspace_undo",
                "description": "撤回本轮或指定 turn_id 的工作区文件改动（覆盖 workspace_patch / workspace_write / apply_patch）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "turn_id": { "type": "string", "description": "可选，指定要撤回的检查点 turn_id；不传则撤回最近一轮未撤回的检查点" },
                        "list_only": { "type": "boolean", "description": "仅列出当前会话可撤回的检查点清单，不修改磁盘（默认 false）" },
                        "dry_run": { "type": "boolean", "description": "仅预览将被恢复/删除的文件清单，不实际修改磁盘（默认 false）" }
                    },
                    "required": []
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let turn_id = args
            .get("turn_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let list_only = args
            .get("list_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let dry_run = args
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let store = ctx.effective_checkpoint_store();
        let session_key = ctx.checkpoint_session_key();

        if list_only {
            let turns = tokio::task::spawn_blocking(move || store.list_turns(&session_key, false))
                .await
                .map_err(|e| ToolError::Failed(format!("查询检查点失败: {e}")))?;
            let items: Vec<Value> = turns
                .iter()
                .map(|m| {
                    let paths: Vec<&str> = m.files.iter().map(|f| f.target_path.as_str()).collect();
                    json!({
                        "turn_id": m.turn_id,
                        "created_at_ms": m.created_at_ms,
                        "file_count": m.files.len(),
                        "files": paths
                    })
                })
                .collect();
            return Ok(ToolRawResult::Json(json!({
                "ok": true,
                "list_only": true,
                "count": items.len(),
                "checkpoints": items,
                "summary": format!("当前会话共有 {} 个可撤回的工作区检查点", items.len())
            })));
        }

        let paths_cfg = ctx.paths.clone();
        let allowed_roots = ctx.effective_allowed_workspace_roots();
        let observed_gate = std::sync::Arc::clone(&ctx.observed_state);
        let deliverables = ctx.deliverables.clone();

        let res = tokio::task::spawn_blocking(move || {
            let write_opts = PathCheckOptions {
                enforce_workspace_roots: true,
                block_sensitive: true,
                allowed_roots,
                allowed_read_only_roots: Vec::new(),
            };
            let outcome = store.undo_turn(
                &session_key,
                turn_id.as_deref(),
                dry_run,
                |target| {
                    let chk = check_path_allowed_for_write(target, &paths_cfg, &write_opts);
                    if !chk.allowed {
                        return Err(format!(
                            "撤回目标 {} 越界或被安全策略拦截: {}",
                            target.display(),
                            chk.reason.unwrap_or_default()
                        ));
                    }
                    Ok(chk.real_path)
                },
            )?;

            if !dry_run {
                for f in &outcome.files {
                    let p = PathBuf::from(&f.path);
                    match f.action.as_str() {
                        "restored" => {
                            let _ = observed_gate.record_from_disk(&p);
                            deliverables.record_change(
                                f.path.clone(),
                                "reverted",
                                0,
                                0,
                                "workspace_undo",
                            );
                        }
                        "deleted_created_file" => {
                            observed_gate.record_absent(p);
                            deliverables.record_change(
                                f.path.clone(),
                                "deleted",
                                0,
                                0,
                                "workspace_undo",
                            );
                        }
                        _ => {}
                    }
                }
            }
            Ok::<UndoTurnOutcome, String>(outcome)
        })
        .await
        .map_err(|e| ToolError::Failed(format!("执行 workspace_undo 失败: {e}")))?;

        match res {
            Ok(outcome) => Ok(ToolRawResult::Json(json!({
                "ok": true,
                "verified": true,
                "dry_run": outcome.dry_run,
                "turn_id": outcome.turn_id,
                "files": outcome.files,
                "summary": if outcome.dry_run {
                    format!("预览撤回检查点 `{}`：将处理 {} 个文件", outcome.turn_id, outcome.files.len())
                } else {
                    format!("已成功撤回检查点 `{}`，还原 {} 个文件", outcome.turn_id, outcome.files.len())
                },
                "facts": {
                    "turn_id": outcome.turn_id,
                    "dry_run": outcome.dry_run,
                    "restoredCount": outcome.files.len()
                }
            }))),
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": err,
                "recoverable": true
            }))),
        }
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【工作区撤回失败】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
        let mut out = format!("\n\n【工作区撤回结果】\n{summary}\n");
        if let Some(files) = v.get("files").and_then(Value::as_array) {
            for f in files {
                let p = f.get("path").and_then(Value::as_str).unwrap_or("");
                let act = f.get("action").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("- [{act}] {p}\n"));
            }
        }
        if let Some(ckpts) = v.get("checkpoints").and_then(Value::as_array) {
            for c in ckpts {
                let tid = c.get("turn_id").and_then(Value::as_str).unwrap_or("");
                let n = c.get("file_count").and_then(Value::as_u64).unwrap_or(0);
                out.push_str(&format!("- turn_id={tid} ({n} 个文件)\n"));
            }
        }
        out.push_str("【工作区撤回结束】\n");
        out
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn checkpoint_records_and_undoes_create_modify_and_delete_exactly() {
        let tmp = TempDir::new().unwrap();
        let store = TurnCheckpointStore::from_data_dir(&tmp.path().join("data"));
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();

        let f_mod = ws.join("mod.txt");
        let f_del = ws.join("del.txt");
        let f_new = ws.join("new.txt");
        fs::write(&f_mod, "v1\nline2\n").unwrap();
        fs::write(&f_del, "goodbye\n").unwrap();

        // Capture before-mutation snapshots for turn-1
        store
            .record_before_mutation("sess-1", "turn-1", &f_mod, "workspace_patch")
            .unwrap();
        store
            .record_before_mutation("sess-1", "turn-1", &f_del, "apply_patch")
            .unwrap();
        store
            .record_before_mutation("sess-1", "turn-1", &f_new, "workspace_write")
            .unwrap();

        // Mutate files (including a second edit to f_mod in the same turn)
        fs::write(&f_mod, "v2\nline2\n").unwrap();
        store
            .record_before_mutation("sess-1", "turn-1", &f_mod, "workspace_patch")
            .unwrap();
        fs::write(&f_mod, "v3\nline2\n").unwrap();
        fs::remove_file(&f_del).unwrap();
        fs::write(&f_new, "brand new\n").unwrap();

        // Dry run should not touch disk
        let dry = store
            .undo_turn("sess-1", None, true, |p| Ok(p.to_path_buf()))
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.files.len(), 3);
        assert_eq!(fs::read_to_string(&f_mod).unwrap(), "v3\nline2\n");
        assert!(!f_del.exists());
        assert!(f_new.exists());

        // Real undo restores all three cleanly (f_mod all the way back to v1!)
        let undone = store
            .undo_turn("sess-1", None, false, |p| Ok(p.to_path_buf()))
            .unwrap();
        assert_eq!(undone.turn_id, "turn-1");
        assert_eq!(fs::read_to_string(&f_mod).unwrap(), "v1\nline2\n");
        assert_eq!(fs::read_to_string(&f_del).unwrap(), "goodbye\n");
        assert!(!f_new.exists());

        // Second undo on same session has nothing left
        assert!(
            store
                .undo_turn("sess-1", None, false, |p| Ok(p.to_path_buf()))
                .is_err()
        );
    }

    #[test]
    fn generates_standard_unified_diff_with_context() {
        let before = "a\nb\nc\nd\ne\n";
        let after = "a\nb\nC_MOD\nd\ne\nf\n";
        let diff = generate_unified_diff("src/lib.rs", before, after, 4000);
        assert!(diff.contains("--- a/src/lib.rs"));
        assert!(diff.contains("+++ b/src/lib.rs"));
        assert!(diff.contains("-c\n"));
        assert!(diff.contains("+C_MOD\n"));
        assert!(diff.contains("+f\n"));
    }
}
