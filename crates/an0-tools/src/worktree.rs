//! Stage D.6: Git Worktree Isolation Pool (`enter_worktree` / `exit_worktree`).
//!
//! Creates isolated Git worktrees under `<repo>/.an0/worktrees/<name>` anchored to
//! `base_commit` without polluting the main working directory, and supports safe
//! exit/cleanup with branch preservation options.

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeHandle {
    pub name: String,
    pub branch: String,
    pub base_commit: String,
    pub worktree_path: PathBuf,
    pub repo_root: PathBuf,
}

/// Session-scoped active Git worktree tracker shared across tool calls in a turn.
#[derive(Debug, Clone, Default)]
pub struct ActiveWorktreeState {
    inner: Arc<RwLock<Option<WorktreeHandle>>>,
}

impl ActiveWorktreeState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, handle: WorktreeHandle) {
        if let Ok(mut guard) = self.inner.write() {
            *guard = Some(handle);
        }
    }

    pub fn clear_if_matches(&self, name: &str) {
        if let Ok(mut guard) = self.inner.write()
            && guard.as_ref().is_some_and(|h| h.name == name)
        {
            *guard = None;
        }
    }

    pub fn current(&self) -> Option<WorktreeHandle> {
        self.inner.read().ok().and_then(|g| g.clone())
    }

    pub fn current_path(&self) -> Option<PathBuf> {
        self.current().map(|h| h.worktree_path)
    }
}

fn validate_worktree_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 48 {
        return Err("worktree 名称长度必须在 1..=48 字符之间".to_string());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err("worktree 名称仅允许字母、数字、'-' 与 '_'".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("worktree 名称不能以 '-' 开头".to_string());
    }
    Ok(trimmed.to_string())
}

async fn run_git(repo_root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo_root)
        .output()
        .await
        .map_err(|e| format!("无法执行 git: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Err(if !stderr.is_empty() { stderr } else { stdout })
    }
}

/// Create an isolated worktree under `<repo_root>/.an0/worktrees/<name>`.
pub async fn create_isolated_worktree(
    repo_root: &Path,
    name: &str,
    base_ref: Option<&str>,
) -> Result<WorktreeHandle, String> {
    let safe_name = validate_worktree_name(name)?;
    let top_level = run_git(repo_root, &["rev-parse", "--show-toplevel"]).await?;
    let top_path = PathBuf::from(&top_level);
    let base = base_ref
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("HEAD");
    let base_commit = run_git(&top_path, &["rev-parse", "--verify", base]).await?;

    let pool_dir = top_path.join(".an0").join("worktrees");
    tokio::fs::create_dir_all(&pool_dir)
        .await
        .map_err(|e| format!("创建 worktree 目录失败: {e}"))?;
    let wt_path = pool_dir.join(&safe_name);
    if wt_path.exists() {
        return Err(format!("worktree '{safe_name}' 已存在: {}", wt_path.display()));
    }

    let branch = format!("an0/wt/{safe_name}");
    let wt_str = wt_path.to_string_lossy().to_string();
    run_git(
        &top_path,
        &["worktree", "add", "-b", &branch, &wt_str, &base_commit],
    )
    .await?;

    Ok(WorktreeHandle {
        name: safe_name,
        branch,
        base_commit,
        worktree_path: wt_path,
        repo_root: top_path,
    })
}

/// Remove an isolated worktree from `<repo_root>/.an0/worktrees/<name>`.
pub async fn remove_isolated_worktree(
    repo_root: &Path,
    name: &str,
    delete_branch: bool,
    force: bool,
) -> Result<Value, String> {
    let safe_name = validate_worktree_name(name)?;
    let top_level = run_git(repo_root, &["rev-parse", "--show-toplevel"]).await?;
    let top_path = PathBuf::from(&top_level);
    let wt_path = top_path.join(".an0").join("worktrees").join(&safe_name);
    let branch = format!("an0/wt/{safe_name}");

    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    let wt_str = wt_path.to_string_lossy().to_string();
    args.push(&wt_str);
    run_git(&top_path, &args).await?;

    let mut branch_deleted = false;
    if delete_branch {
        let del_flag = if force { "-D" } else { "-d" };
        if run_git(&top_path, &["branch", del_flag, &branch]).await.is_ok() {
            branch_deleted = true;
        }
    }

    Ok(json!({
        "ok": true,
        "name": safe_name,
        "worktree_path": wt_path.to_string_lossy(),
        "branch": branch,
        "branch_deleted": branch_deleted,
    }))
}

pub struct EnterWorktreeTool;

#[async_trait]
impl Tool for EnterWorktreeTool {
    fn name(&self) -> &'static str {
        "enter_worktree"
    }

    fn description(&self) -> &'static str {
        "在当前 Git 仓库的 .an0/worktrees/<name> 下创建隔离分支工作区，避免污染主工作区（仅管理员）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.name(),
                "description": self.description(),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "隔离工作区名称（字母、数字、-、_）" },
                        "base_ref": { "type": "string", "description": "可选基线 commit/branch，默认 HEAD" }
                    },
                    "required": ["name"]
                }
            }
        })
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::Failed("缺少 name".to_string()))?;
        let base_ref = args.get("base_ref").and_then(Value::as_str);
        let repo_root = ctx
            .allowed_workspace_roots
            .first()
            .cloned()
            .unwrap_or_else(|| ctx.paths.workspace_dir.clone());
        match create_isolated_worktree(&repo_root, name, base_ref).await {
            Ok(h) => {
                ctx.active_worktree.set(h.clone());
                Ok(ToolRawResult::Json(json!({
                    "ok": true,
                    "name": h.name,
                    "branch": h.branch,
                    "base_commit": h.base_commit,
                    "worktree_path": h.worktree_path.to_string_lossy(),
                    "active": true,
                    "summary": format!("已创建并切换至隔离 worktree '{}' (分支 {})", h.name, h.branch),
                })))
            }
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": err,
            }))),
        }
    }
}

pub struct ExitWorktreeTool;

#[async_trait]
impl Tool for ExitWorktreeTool {
    fn name(&self) -> &'static str {
        "exit_worktree"
    }

    fn description(&self) -> &'static str {
        "退出并清理 .an0/worktrees/<name> 隔离工作区，可选同时删除临时分支（仅管理员）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.name(),
                "description": self.description(),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "要清理的 worktree 名称" },
                        "delete_branch": { "type": "boolean", "description": "是否同时删除对应 an0/wt/<name> 分支，默认 false" },
                        "force": { "type": "boolean", "description": "存在未提交改动时是否强制移除，默认 false" }
                    },
                    "required": ["name"]
                }
            }
        })
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::Failed("缺少 name".to_string()))?;
        let delete_branch = args
            .get("delete_branch")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
        let repo_root = ctx
            .active_worktree
            .current()
            .map(|h| h.repo_root)
            .or_else(|| ctx.allowed_workspace_roots.first().cloned())
            .unwrap_or_else(|| ctx.paths.workspace_dir.clone());
        match remove_isolated_worktree(&repo_root, name, delete_branch, force).await {
            Ok(v) => {
                ctx.active_worktree.clear_if_matches(name);
                Ok(ToolRawResult::Json(v))
            }
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": err,
            }))),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn worktree_create_isolate_and_cleanup_lifecycle() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        assert!(run_git(root, &["init"]).await.is_ok());
        assert!(run_git(root, &["config", "user.email", "test@an0.local"]).await.is_ok());
        assert!(run_git(root, &["config", "user.name", "AN0 Test"]).await.is_ok());
        tokio::fs::write(root.join("README.md"), "hello\n").await.unwrap();
        assert!(run_git(root, &["add", "README.md"]).await.is_ok());
        assert!(run_git(root, &["commit", "-m", "init"]).await.is_ok());

        // Invalid name rejected
        assert!(create_isolated_worktree(root, "../escape", None).await.is_err());

        let handle = create_isolated_worktree(root, "fix-42", None).await.unwrap();
        assert_eq!(handle.branch, "an0/wt/fix-42");
        assert!(handle.worktree_path.is_dir());

        // Modify file inside worktree; main workspace stays untouched
        tokio::fs::write(handle.worktree_path.join("README.md"), "changed\n")
            .await
            .unwrap();
        let main_content = tokio::fs::read_to_string(root.join("README.md"))
            .await
            .unwrap();
        assert_eq!(main_content, "hello\n");

        // Exit & force cleanup with branch deletion
        let removed = remove_isolated_worktree(root, "fix-42", true, true)
            .await
            .unwrap();
        assert_eq!(removed["ok"], true);
        assert_eq!(removed["branch_deleted"], true);
        assert!(!handle.worktree_path.exists());
    }
}
