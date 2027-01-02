use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::SearcherBuilder;
use grep_searcher::sinks::UTF8;
use ignore::WalkBuilder;
use regex::Regex;
use serde_json::{Value, json};
use tokio::process::Command;
use uuid::Uuid;

use crate::deliverables::compute_line_delta;
use crate::file_access::{
    PathCheckOptions, check_path_allowed, check_path_allowed_for_write,
    is_sensitive_workspace_path, remember_resolved_path, resolve_path_input,
};
use crate::observed_state::compute_file_version_from_bytes;
use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};
use crate::spill::{DEFAULT_SPILL_MARKER, head_tail_truncate};

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

const DEFAULT_LIST_DEPTH: usize = 2;
const MAX_LIST_DEPTH: usize = 6;
const DEFAULT_LIST_LIMIT: usize = 200;
const MAX_LIST_LIMIT: usize = 500;
const DEFAULT_SEARCH_LIMIT: usize = 50;
const MAX_SEARCH_LIMIT: usize = 200;
const DEFAULT_READ_LINES: usize = 160;
const MAX_READ_LINES: usize = 500;
const DEFAULT_READ_CHARS: usize = 16_000;
const MAX_READ_CHARS: usize = 30_000;
const MAX_FILE_READ_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SURVEY_FILES: usize = 400;
const DEFAULT_SURVEY_FILES: usize = 120;
const DEFAULT_SURVEY_MAX_BYTES: u64 = 256 * 1024;

const IGNORED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".nuxt",
    "__pycache__",
    ".venv",
    "venv",
];

static IMPORT_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?m)^\s*(?:import\s+.*?from\s+['"]([^'"]+)['"]|use\s+([A-Za-z0-9_:]+))"#));
static EXPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?m)^\s*(?:export\s+(?:default\s+)?(?:async\s+)?(?:function|const|class|let|var)\s+([A-Za-z0-9_$]+)|pub(?:\([^)]*\))?\s+(?:async\s+)?(?:fn|struct|enum|trait|const|type)\s+([A-Za-z0-9_]+))")
});
static TOOL_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?:name\s*:\s*['"]([a-z][a-z0-9_]{2,40})['"]|fn\s+name\(&self\)\s*->\s*&'static\s+str\s*\{\s*"([a-z][a-z0-9_]{2,40})"\s*\})"#));

fn check_opts(ctx: &ToolContext) -> PathCheckOptions {
    PathCheckOptions {
        enforce_workspace_roots: true,
        block_sensitive: true,
        allowed_roots: ctx.effective_allowed_workspace_roots(),
        allowed_read_only_roots: Vec::new(),
    }
}

fn check_read_opts(ctx: &ToolContext) -> PathCheckOptions {
    PathCheckOptions {
        enforce_workspace_roots: true,
        block_sensitive: true,
        allowed_roots: ctx.effective_allowed_workspace_roots(),
        allowed_read_only_roots: ctx.effective_read_only_roots(),
    }
}

fn atomic_write_and_readback(
    real_path: &Path,
    bytes: &[u8],
    mode: u32,
) -> Result<(), String> {
    let parent = real_path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        fs::create_dir_all(parent).map_err(|e| format!("创建父目录失败: {e}"))?;
    }
    let file_name = real_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let tmp_path = parent.join(format!(".{file_name}.tmp-{}", Uuid::new_v4().simple()));
    let write_res = (|| -> io::Result<()> {
        fs::write(&tmp_path, bytes)?;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp_path, real_path)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("原子写入失败: {err}"));
    }
    let verified_ok = fs::read(real_path).map(|b| b == bytes).unwrap_or(false);
    if !verified_ok {
        return Err("写入后字节回读校验不一致".into());
    }
    Ok(())
}

fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_DIRS.contains(&name)
        || name.to_ascii_lowercase().starts_with("chroma_db")
        || name.eq_ignore_ascii_case(".chroma_db.lock")
}

fn is_binary_bytes(bytes: &[u8]) -> bool {
    let probe_len = bytes.len().min(8192);
    bytes[..probe_len].contains(&0)
}

fn format_mtime(meta: &fs::Metadata) -> String {
    meta.modified()
        .ok()
        .map(|st| {
            let dt: DateTime<Utc> = st.into();
            dt.to_rfc3339()
        })
        .unwrap_or_default()
}

fn relative_display(base: &Path, target: &Path) -> String {
    target
        .strip_prefix(base)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| target.to_string_lossy().replace('\\', "/"))
}

// =========================================================================
// 1. workspace_list
// =========================================================================

pub struct WorkspaceListTool;

#[async_trait]
impl Tool for WorkspaceListTool {
    fn name(&self) -> &'static str {
        "workspace_list"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "结构化列出工作区目录内容，返回路径、类型、大小和修改时间；自动跳过敏感文件与构建缓存目录。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "workspace_list",
                "description": "结构化列出工作区目录结构。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "目录路径（相对工作区或绝对路径），默认 '.'" },
                        "depth": { "type": "integer", "description": "递归深度，默认 2，最大 6" },
                        "limit": { "type": "integer", "description": "最大返回条目数，默认 200，最大 500" },
                        "include_hidden": { "type": "boolean", "description": "是否包含隐藏文件/目录，默认 false" }
                    },
                    "required": []
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let depth = args
            .get("depth")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_LIST_DEPTH)
            .clamp(1, MAX_LIST_DEPTH);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_LIST_LIMIT)
            .clamp(1, MAX_LIST_LIMIT);
        let include_hidden = args
            .get("include_hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let resolved = resolve_path_input(raw_path, ctx);
        let opts = check_opts(ctx);
        let paths = ctx.paths.clone();
        let check = check_path_allowed(&resolved, &paths, &opts);
        if !check.allowed {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": check.reason.unwrap_or_else(|| "目录访问被拒绝".into()),
                "recoverable": true
            })));
        }
        let target_dir = check.real_path.clone();
        remember_resolved_path(ctx, &target_dir);

        let out = tokio::task::spawn_blocking(move || -> Value {
            let meta = match fs::metadata(&target_dir) {
                Ok(m) => m,
                Err(e) => return json!({ "ok": false, "error": format!("无法读取路径信息: {e}") }),
            };
            if !meta.is_dir() {
                return json!({
                    "ok": true,
                    "verified": true,
                    "path": target_dir.to_string_lossy(),
                    "items": [{
                        "path": target_dir.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                        "type": "file",
                        "size": meta.len(),
                        "mtime": format_mtime(&meta)
                    }],
                    "truncated": false,
                    "summary": format!("目标是单个文件：{}", target_dir.display()),
                    "facts": { "path": target_dir.to_string_lossy(), "count": 1, "truncated": false }
                });
            }

            let mut items: Vec<Value> = Vec::new();
            let mut truncated = false;
            let mut stack: Vec<(PathBuf, usize)> = vec![(target_dir.clone(), 0)];
            while let Some((dir, cur_depth)) = stack.pop() {
                if cur_depth >= depth {
                    continue;
                }
                let Ok(rd) = fs::read_dir(&dir) else {
                    continue;
                };
                let mut entries: Vec<(bool, String, PathBuf, fs::Metadata)> = Vec::new();
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !include_hidden && name.starts_with('.') {
                        continue;
                    }
                    let full = entry.path();
                    if is_sensitive_workspace_path(&full) {
                        continue;
                    }
                    let Ok(lmeta) = fs::symlink_metadata(&full) else {
                        continue;
                    };
                    if lmeta.file_type().is_symlink() {
                        let c = check_path_allowed(&full, &paths, &opts);
                        if !c.allowed {
                            continue;
                        }
                    }
                    let Ok(m) = fs::metadata(&full) else {
                        continue;
                    };
                    if m.is_dir() && is_ignored_dir_name(&name) {
                        continue;
                    }
                    entries.push((m.is_dir(), name, full, m));
                }
                entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                let mut subdirs = Vec::new();
                for (is_dir, _name, full, m) in entries {
                    if items.len() >= limit {
                        truncated = true;
                        break;
                    }
                    let rel = relative_display(&target_dir, &full);
                    items.push(json!({
                        "path": rel,
                        "type": if is_dir { "dir" } else { "file" },
                        "size": if is_dir { 0 } else { m.len() },
                        "mtime": format_mtime(&m),
                    }));
                    if is_dir && cur_depth + 1 < depth {
                        subdirs.push((full, cur_depth + 1));
                    }
                }
                if truncated {
                    break;
                }
                for sub in subdirs.into_iter().rev() {
                    stack.push(sub);
                }
            }

            json!({
                "ok": true,
                "verified": true,
                "partial": truncated,
                "path": target_dir.to_string_lossy(),
                "depth": depth,
                "count": items.len(),
                "truncated": truncated,
                "items": items,
                "summary": format!(
                    "已列出 {} 下 {} 条记录（深度 {}）{}",
                    target_dir.display(),
                    items.len(),
                    depth,
                    if truncated { "，结果已截断" } else { "" }
                ),
                "facts": {
                    "path": target_dir.to_string_lossy(),
                    "count": items.len(),
                    "truncated": truncated
                }
            })
        })
        .await
        .map_err(|e| ToolError::Failed(format!("列出目录任务失败: {e}")))?;

        Ok(ToolRawResult::Json(out))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【工作区目录列表失败】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        let path = v.get("path").and_then(Value::as_str).unwrap_or("");
        let items = v
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = format!("\n\n【工作区目录列表】\n目录: {path}\n条目数: {}\n", items.len());
        for item in &items {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("file");
            let rel = item.get("path").and_then(Value::as_str).unwrap_or("");
            let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
            if kind == "dir" {
                out.push_str(&format!("- [dir] {rel}/\n"));
            } else {
                out.push_str(&format!("- [file] {rel} ({size} B)\n"));
            }
        }
        if v.get("truncated").and_then(Value::as_bool) == Some(true) {
            out.push_str("…（结果已达上限截断）\n");
        }
        out.push_str("【工作区目录列表结束】\n");
        out
    }
}

// =========================================================================
// 2. workspace_survey
// =========================================================================

pub struct WorkspaceSurveyTool;

#[async_trait]
impl Tool for WorkspaceSurveyTool {
    fn name(&self) -> &'static str {
        "workspace_survey"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "静态递归扫描工作区源码，汇总文件规模、导入、导出、工具名及覆盖度（complete/partial），不执行任何代码。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "workspace_survey",
                "description": "静态扫描项目源码结构与导出概览。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "项目目录，默认 '.'" },
                        "depth": { "type": "integer", "description": "扫描深度，默认 5，最大 8" },
                        "limit": { "type": "integer", "description": "最多扫描文件数，默认 120，最大 400" },
                        "extensions": { "type": "array", "items": { "type": "string" }, "description": "可选，限定扩展名列表（如 ['rs','js']）" },
                        "include_hidden": { "type": "boolean", "description": "是否包含隐藏目录/文件，默认 false" }
                    },
                    "required": []
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let depth = args
            .get("depth")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(5)
            .clamp(1, 8);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_SURVEY_FILES)
            .clamp(1, MAX_SURVEY_FILES);
        let include_hidden = args
            .get("include_hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let exts: HashSet<String> = args
            .get("extensions")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let resolved = resolve_path_input(raw_path, ctx);
        let opts = check_opts(ctx);
        let paths = ctx.paths.clone();
        let check = check_path_allowed(&resolved, &paths, &opts);
        if !check.allowed {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": check.reason.unwrap_or_else(|| "扫描路径被拒绝".into()),
                "recoverable": true
            })));
        }
        let root = check.real_path.clone();
        remember_resolved_path(ctx, &root);

        let out = tokio::task::spawn_blocking(move || -> Value {
            let mut files: Vec<Value> = Vec::new();
            let mut by_ext: BTreeMap<String, usize> = BTreeMap::new();
            let mut total_lines: usize = 0;
            let mut discovered_tools: Vec<String> = Vec::new();
            let mut partial = false;

            let walker = WalkBuilder::new(&root)
                .max_depth(Some(depth))
                .hidden(!include_hidden)
                .git_ignore(true)
                .filter_entry(|entry| {
                    let name = entry.file_name().to_string_lossy();
                    if entry.file_type().is_some_and(|ft| ft.is_dir()) && is_ignored_dir_name(&name)
                    {
                        return false;
                    }
                    !is_sensitive_workspace_path(entry.path())
                })
                .build();

            for dent in walker.flatten() {
                if !dent.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let p = dent.path();
                if !check_path_allowed(p, &paths, &opts).allowed {
                    continue;
                }
                let ext = p
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !exts.is_empty() && !exts.contains(&ext) {
                    continue;
                }
                if files.len() >= limit {
                    partial = true;
                    break;
                }
                let Ok(meta) = fs::metadata(p) else {
                    continue;
                };
                *by_ext.entry(if ext.is_empty() { "(none)".into() } else { ext.clone() }).or_insert(0) += 1;
                let rel = relative_display(&root, p);
                if meta.len() > DEFAULT_SURVEY_MAX_BYTES {
                    partial = true;
                    files.push(json!({
                        "path": rel,
                        "size": meta.len(),
                        "skipped_reason": "file_too_large"
                    }));
                    continue;
                }
                let Ok(bytes) = fs::read(p) else {
                    continue;
                };
                if is_binary_bytes(&bytes) {
                    continue;
                }
                let text = String::from_utf8_lossy(&bytes);
                let line_count = text.lines().count();
                total_lines += line_count;

                let mut imports: Vec<String> = Vec::new();
                for cap in IMPORT_RE.captures_iter(&text).take(12) {
                    if let Some(m) = cap.get(1).or_else(|| cap.get(2)) {
                        let s = m.as_str().to_string();
                        if !imports.contains(&s) {
                            imports.push(s);
                        }
                    }
                }
                let mut exports: Vec<String> = Vec::new();
                for cap in EXPORT_RE.captures_iter(&text).take(16) {
                    if let Some(m) = cap.get(1).or_else(|| cap.get(2)) {
                        let s = m.as_str().to_string();
                        if !exports.contains(&s) {
                            exports.push(s);
                        }
                    }
                }
                for cap in TOOL_NAME_RE.captures_iter(&text) {
                    if let Some(m) = cap.get(1).or_else(|| cap.get(2)) {
                        let t = m.as_str().to_string();
                        if !discovered_tools.contains(&t) {
                            discovered_tools.push(t);
                        }
                    }
                }
                files.push(json!({
                    "path": rel,
                    "lines": line_count,
                    "size": meta.len(),
                    "imports": imports,
                    "exports": exports
                }));
            }

            let coverage = if partial { "partial" } else { "complete" };
            json!({
                "ok": true,
                "verified": true,
                "partial": partial,
                "path": root.to_string_lossy(),
                "scannedFiles": files.len(),
                "totalLines": total_lines,
                "byExtension": by_ext,
                "discoveredTools": discovered_tools,
                "files": files,
                "summary": format!(
                    "已静态扫描 {} 下 {} 个文件（共 {} 行，覆盖度={}）",
                    root.display(),
                    files.len(),
                    total_lines,
                    coverage
                ),
                "facts": {
                    "path": root.to_string_lossy(),
                    "coverage": coverage,
                    "scannedFiles": files.len(),
                    "totalLines": total_lines
                }
            })
        })
        .await
        .map_err(|e| ToolError::Failed(format!("项目静态扫描失败: {e}")))?;

        Ok(ToolRawResult::Json(out))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【工作区静态扫描失败】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
        let files = v
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = format!("\n\n【工作区静态扫描结果】\n{summary}\n");
        for f in files.iter().take(80) {
            let p = f.get("path").and_then(Value::as_str).unwrap_or("");
            let lines = f.get("lines").and_then(Value::as_u64).unwrap_or(0);
            let exps: Vec<&str> = f
                .get("exports")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).take(6).collect())
                .unwrap_or_default();
            if exps.is_empty() {
                out.push_str(&format!("- {p} ({lines} 行)\n"));
            } else {
                out.push_str(&format!("- {p} ({lines} 行) | 导出: {}\n", exps.join(", ")));
            }
        }
        if files.len() > 80 {
            out.push_str(&format!("…（其余 {} 个文件已省略）\n", files.len() - 80));
        }
        out.push_str("【工作区静态扫描结束】\n");
        out
    }
}

// =========================================================================
// 3. workspace_search (pure-Rust ignore + grep-searcher + grep-regex, zero rg binary!)
// =========================================================================

pub struct WorkspaceSearchTool;

#[async_trait]
impl Tool for WorkspaceSearchTool {
    fn name(&self) -> &'static str {
        "workspace_search"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "按文本内容（纯 Rust 正则/字面量搜索）或文件名搜索工作区，自动排除敏感路径与构建目录。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "workspace_search",
                "description": "在工作区搜索文件内容或文件名。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "搜索关键词或正则表达式" },
                        "pattern": { "type": "string", "description": "query 的别名" },
                        "path": { "type": "string", "description": "搜索目录或文件，默认 '.'" },
                        "mode": { "type": "string", "enum": ["content", "files"], "description": "搜索模式：content（正文，默认）或 files（文件名）" },
                        "fixed_strings": { "type": "boolean", "description": "是否按字面量匹配，默认 false" },
                        "case_sensitive": { "type": "boolean", "description": "是否区分大小写，默认 false" },
                        "glob": { "type": "string", "description": "可选，路径过滤后缀/子串（如 *.rs 或 .yaml）" },
                        "limit": { "type": "integer", "description": "最大返回条数，默认 50，最大 200" }
                    },
                    "required": []
                }
            }
        })
    }

    fn validate_args(&self, args: &Value) -> bool {
        let q = args
            .get("query")
            .or_else(|| args.get("pattern"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        !q.is_empty()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let query = args
            .get("query")
            .or_else(|| args.get("pattern"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if query.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少搜索关键词 query 或 pattern。",
                "recoverable": true
            })));
        }
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
        let mode = args
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("content")
            .to_ascii_lowercase();
        let fixed_strings = args
            .get("fixed_strings")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let case_sensitive = args
            .get("case_sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let glob_filter = args
            .get("glob")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_LIMIT);

        let resolved = resolve_path_input(raw_path, ctx);
        let opts = check_read_opts(ctx);
        let paths = ctx.paths.clone();
        let check = check_path_allowed(&resolved, &paths, &opts);
        if !check.allowed {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": check.reason.unwrap_or_else(|| "搜索路径被拒绝".into()),
                "recoverable": true
            })));
        }
        let root = check.real_path.clone();
        remember_resolved_path(ctx, &root);

        let mut out = tokio::task::spawn_blocking(move || -> Value {
            let mut matches: Vec<Value> = Vec::new();
            let mut truncated = false;

            let matches_glob = |rel: &str| -> bool {
                let Some(ref g) = glob_filter else {
                    return true;
                };
                let pat = g.trim_start_matches("**/").trim_start_matches('*');
                if pat.is_empty() {
                    true
                } else {
                    rel.ends_with(pat) || rel.contains(pat)
                }
            };

            if mode == "files" {
                let q_cmp = if case_sensitive {
                    query.clone()
                } else {
                    query.to_lowercase()
                };
                let walker = WalkBuilder::new(&root)
                    .hidden(false)
                    .git_ignore(true)
                    .filter_entry(|entry| {
                        let name = entry.file_name().to_string_lossy();
                        if entry.file_type().is_some_and(|ft| ft.is_dir())
                            && is_ignored_dir_name(&name)
                        {
                            return false;
                        }
                        !is_sensitive_workspace_path(entry.path())
                    })
                    .build();
                for dent in walker.flatten() {
                    if !dent.file_type().is_some_and(|ft| ft.is_file()) {
                        continue;
                    }
                    let p = dent.path();
                    if !check_path_allowed(p, &paths, &opts).allowed {
                        continue;
                    }
                    let rel = relative_display(&root, p);
                    if !matches_glob(&rel) {
                        continue;
                    }
                    let hay = if case_sensitive {
                        rel.clone()
                    } else {
                        rel.to_lowercase()
                    };
                    if hay.contains(&q_cmp) {
                        if matches.len() >= limit {
                            truncated = true;
                            break;
                        }
                        matches.push(json!({ "file": rel }));
                    }
                }
            } else {
                let mut builder = RegexMatcherBuilder::new();
                builder
                    .case_insensitive(!case_sensitive)
                    .fixed_strings(fixed_strings);
                let matcher = match builder.build(&query) {
                    Ok(m) => m,
                    Err(e) => {
                        return json!({
                            "ok": false,
                            "error": format!("搜索正则无效: {e}"),
                            "recoverable": true
                        });
                    }
                };
                let mut searcher = SearcherBuilder::new().line_number(true).build();

                let search_file = |file_path: &Path,
                                   rel_path: &str,
                                   searcher: &mut grep_searcher::Searcher,
                                   matches: &mut Vec<Value>,
                                   truncated: &mut bool| {
                    if let Ok(meta) = fs::metadata(file_path)
                        && meta.len() > MAX_FILE_READ_BYTES
                    {
                        return;
                    }
                    let _ = searcher.search_path(
                        &matcher,
                        file_path,
                        UTF8(|lnum, line| {
                            if matches.len() >= limit {
                                *truncated = true;
                                return Ok(false);
                            }
                            let trimmed = line.trim_end_matches(['\r', '\n']);
                            let preview: String = trimmed.chars().take(320).collect();
                            matches.push(json!({
                                "file": rel_path,
                                "line": lnum,
                                "text": preview
                            }));
                            Ok(true)
                        }),
                    );
                };

                if root.is_file() {
                    let rel = root
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    search_file(&root, &rel, &mut searcher, &mut matches, &mut truncated);
                } else {
                    let walker = WalkBuilder::new(&root)
                        .hidden(false)
                        .git_ignore(true)
                        .filter_entry(|entry| {
                            let name = entry.file_name().to_string_lossy();
                            if entry.file_type().is_some_and(|ft| ft.is_dir())
                                && is_ignored_dir_name(&name)
                            {
                                return false;
                            }
                            !is_sensitive_workspace_path(entry.path())
                        })
                        .build();
                    for dent in walker.flatten() {
                        if truncated {
                            break;
                        }
                        if !dent.file_type().is_some_and(|ft| ft.is_file()) {
                            continue;
                        }
                        let p = dent.path();
                        if !check_path_allowed(p, &paths, &opts).allowed {
                            continue;
                        }
                        let rel = relative_display(&root, p);
                        if !matches_glob(&rel) {
                            continue;
                        }
                        search_file(p, &rel, &mut searcher, &mut matches, &mut truncated);
                    }
                }
            }

            json!({
                "ok": true,
                "verified": true,
                "partial": truncated,
                "mode": mode,
                "query": query,
                "path": root.to_string_lossy(),
                "count": matches.len(),
                "truncated": truncated,
                "matches": matches,
                "summary": format!(
                    "在 {} 中搜索「{}」命中 {} 处{}",
                    root.display(),
                    query,
                    matches.len(),
                    if truncated { "（已达上限截断）" } else { "" }
                ),
                "facts": {
                    "path": root.to_string_lossy(),
                    "mode": mode,
                    "count": matches.len(),
                    "truncated": truncated
                }
            })
        })
        .await
        .map_err(|e| ToolError::Failed(format!("工作区搜索失败: {e}")))?;

        if out.get("ok").and_then(Value::as_bool) == Some(true) {
            let formatted_raw = Self.format_result(&ToolRawResult::Json(out.clone()));
            let spill_budget = ctx.config.get().models.features.agent_spill_inline_chars;
            let spill_out = ctx.effective_spill_store().spill_if_oversized(
                &ctx.user_id,
                &ctx.spill_scope_key(),
                "workspace_search",
                &formatted_raw,
                spill_budget,
            );
            if spill_out.truncated
                && let Some(obj) = out.as_object_mut()
            {
                obj.insert("_formatted".into(), Value::String(spill_out.inline_text));
                if let Some(sp) = spill_out.spilled {
                    obj.insert("next_hints".into(), json!([sp.retrieval_hint]));
                    obj.insert("spill".into(), serde_json::to_value(sp).unwrap_or(Value::Null));
                }
            }
        }
        Ok(ToolRawResult::Json(out))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if let Some(fmt) = v.get("_formatted").and_then(Value::as_str) {
            return fmt.to_string();
        }
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【工作区搜索失败】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        let summary = v.get("summary").and_then(Value::as_str).unwrap_or("");
        let matches = v
            .get("matches")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = format!("\n\n【工作区搜索结果】\n{summary}\n");
        if matches.is_empty() {
            out.push_str("（未命中任何匹配项）\n");
        } else {
            for m in &matches {
                let file = m.get("file").and_then(Value::as_str).unwrap_or("");
                if let Some(line) = m.get("line").and_then(Value::as_u64) {
                    let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                    out.push_str(&format!("- {file}:{line}: {text}\n"));
                } else {
                    out.push_str(&format!("- {file}\n"));
                }
            }
        }
        out.push_str("【工作区搜索结束】\n");
        out
    }
}

// =========================================================================
// 4. workspace_read
// =========================================================================

pub struct WorkspaceReadTool;

#[async_trait]
impl Tool for WorkspaceReadTool {
    fn name(&self) -> &'static str {
        "workspace_read"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "按行范围读取工作区文本文件，附带稳定行号与分页提示；禁止读取二进制文件或敏感凭据。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "workspace_read",
                "description": "分页按行读取工作区文本文件。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "文件路径" },
                        "start_line": { "type": "integer", "description": "起始行号（1-based），默认 1" },
                        "max_lines": { "type": "integer", "description": "最多读取行数，默认 160，最大 500" },
                        "max_chars": { "type": "integer", "description": "最多返回字符数，默认 16000，最大 30000" }
                    },
                    "required": ["path"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
        if raw_path.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少文件路径 path。",
                "recoverable": true
            })));
        }
        let start_line = args
            .get("start_line")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(1)
            .max(1);
        let max_lines = args
            .get("max_lines")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_READ_LINES)
            .clamp(1, MAX_READ_LINES);
        let max_chars = args
            .get("max_chars")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_READ_CHARS)
            .clamp(200, MAX_READ_CHARS);

        let resolved = resolve_path_input(raw_path, ctx);
        let opts = check_read_opts(ctx);
        let check = check_path_allowed(&resolved, &ctx.paths, &opts);
        if !check.allowed {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": check.reason.unwrap_or_else(|| "文件读取被拒绝".into()),
                "recoverable": true
            })));
        }
        let real_path = check.real_path.clone();
        remember_resolved_path(ctx, &real_path);
        let observed_gate = std::sync::Arc::clone(&ctx.observed_state);

        let out = tokio::task::spawn_blocking(move || -> Value {
            let meta = match fs::metadata(&real_path) {
                Ok(m) => m,
                Err(e) => return json!({ "ok": false, "error": format!("读取文件信息失败: {e}") }),
            };
            if !meta.is_file() {
                return json!({ "ok": false, "error": "目标不是普通文件，请用 workspace_list 查看目录。", "recoverable": true });
            }
            if meta.len() > MAX_FILE_READ_BYTES {
                return json!({
                    "ok": false,
                    "error": format!("文件过大（{} 字节），超过 {} 字节安全上限", meta.len(), MAX_FILE_READ_BYTES)
                });
            }
            let bytes = match fs::read(&real_path) {
                Ok(b) => b,
                Err(e) => return json!({ "ok": false, "error": format!("读取文件失败: {e}") }),
            };
            if is_binary_bytes(&bytes) {
                return json!({ "ok": false, "error": "目标疑似二进制文件，拒绝按文本读取。" });
            }
            let file_version = compute_file_version_from_bytes(&meta, &bytes);
            observed_gate.record_present(real_path.clone(), file_version);
            let text = String::from_utf8_lossy(&bytes);
            let all_lines: Vec<&str> = text.lines().collect();
            let total_lines = all_lines.len();
            if total_lines == 0 {
                return json!({
                    "ok": true,
                    "verified": true,
                    "path": real_path.to_string_lossy(),
                    "startLine": 1,
                    "endLine": 0,
                    "totalLines": 0,
                    "hasMore": false,
                    "content": "",
                    "summary": format!("文件 {} 为空", real_path.display()),
                    "facts": { "path": real_path.to_string_lossy(), "totalLines": 0 }
                });
            }
            let begin = (start_line - 1).min(total_lines);
            let end_limit = (begin + max_lines).min(total_lines);
            let mut numbered = String::new();
            let mut actual_end = begin;
            let mut char_truncated = false;
            for (idx, line) in all_lines[begin..end_limit].iter().enumerate() {
                let ln = begin + idx + 1;
                let entry = format!("{ln:>5} | {line}\n");
                if numbered.chars().count() + entry.chars().count() > max_chars && !numbered.is_empty() {
                    char_truncated = true;
                    break;
                }
                numbered.push_str(&entry);
                actual_end = ln;
            }
            let has_more = actual_end < total_lines || char_truncated;
            json!({
                "ok": true,
                "verified": true,
                "partial": has_more,
                "path": real_path.to_string_lossy(),
                "startLine": start_line,
                "endLine": actual_end,
                "totalLines": total_lines,
                "hasMore": has_more,
                "nextStartLine": if has_more { Value::from(actual_end + 1) } else { Value::Null },
                "content": numbered,
                "artifacts": [{ "type": "file", "path": real_path.to_string_lossy() }],
                "summary": format!(
                    "已读取 {} 第 {}-{} 行（共 {} 行）",
                    real_path.display(),
                    start_line,
                    actual_end,
                    total_lines
                ),
                "facts": {
                    "path": real_path.to_string_lossy(),
                    "startLine": start_line,
                    "endLine": actual_end,
                    "totalLines": total_lines,
                    "hasMore": has_more
                }
            })
        })
        .await
        .map_err(|e| ToolError::Failed(format!("读取文件失败: {e}")))?;

        Ok(ToolRawResult::Json(out))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【工作区文件读取失败】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        let path = v.get("path").and_then(Value::as_str).unwrap_or("");
        let start = v.get("startLine").and_then(Value::as_u64).unwrap_or(1);
        let end = v.get("endLine").and_then(Value::as_u64).unwrap_or(0);
        let total = v.get("totalLines").and_then(Value::as_u64).unwrap_or(0);
        let content = v.get("content").and_then(Value::as_str).unwrap_or("");
        let mut out = format!(
            "\n\n【工作区文件内容】\n文件: {path}\n范围: 第 {start}-{end} 行 / 共 {total} 行\n{content}"
        );
        if let Some(next) = v.get("nextStartLine").and_then(Value::as_u64) {
            out.push_str(&format!("…（仍有后续内容，可带 start_line={next} 继续读取）\n"));
        }
        out.push_str("【工作区文件内容结束】\n");
        out
    }
}

// =========================================================================
// 5. workspace_patch (Redline #2 dangling-symlink check + atomic rename + readback verify)
// =========================================================================

pub struct WorkspacePatchTool;

#[async_trait]
impl Tool for WorkspacePatchTool {
    fn name(&self) -> &'static str {
        "workspace_patch"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "对工作区文本文件执行精确旧文本替换，保留权限原子写入并回读字节校验；修改后必须调用 workspace_verify。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "workspace_patch",
                "description": "对工作区文本文件执行精确文本替换并原子落盘校验。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "待修改文件路径" },
                        "old_text": { "type": "string", "description": "要替换的原始精确文本" },
                        "new_text": { "type": "string", "description": "替换后的新文本" },
                        "replace_all": { "type": "boolean", "description": "是否替换全部匹配项，默认 false（要求唯一匹配）" },
                        "expected_matches": { "type": "integer", "description": "可选，期望匹配次数" }
                    },
                    "required": ["path", "old_text", "new_text"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
        let old_text = args.get("old_text").and_then(Value::as_str).unwrap_or("");
        let new_text = args.get("new_text").and_then(Value::as_str).unwrap_or("");
        let replace_all = args
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let expected_matches = args
            .get("expected_matches")
            .and_then(Value::as_u64)
            .map(|n| n as usize);

        if raw_path.is_empty() || old_text.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "path 与 old_text 均不能为空。",
                "recoverable": true
            })));
        }

        let resolved = resolve_path_input(raw_path, ctx);
        let opts = check_opts(ctx);
        // Redline #2: Always run write path check (12-hop ancestor symlink expansion including dangling symlinks)
        let write_check = check_path_allowed_for_write(&resolved, &ctx.paths, &opts);
        if !write_check.allowed {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": write_check.reason.unwrap_or_else(|| "写入目标被工作区边界拒绝".into()),
                "recoverable": false
            })));
        }
        let real_path = write_check.real_path.clone();
        remember_resolved_path(ctx, &real_path);

        // Enforce read-before-write & optimistic CAS via ObservedStateGate
        if let Err(obs_err) = ctx.observed_state.verify_observed_present_and_fresh(&real_path) {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "code": obs_err.code(),
                "error": obs_err.message(),
                "recoverable": true,
                "next_hints": [format!("请先使用 workspace_read 读取 {} 后再执行修改。", real_path.display())]
            })));
        }

        let old_owned = old_text.to_string();
        let new_owned = new_text.to_string();
        let observed_gate = std::sync::Arc::clone(&ctx.observed_state);
        let deliverables = ctx.deliverables.clone();

        let out = tokio::task::spawn_blocking(move || -> Value {
            let meta = match fs::metadata(&real_path) {
                Ok(m) => m,
                Err(e) => {
                    return json!({
                        "ok": false,
                        "error": format!("无法访问目标文件: {e}"),
                        "recoverable": true
                    });
                }
            };
            if !meta.is_file() {
                return json!({ "ok": false, "error": "目标不是普通文件。", "recoverable": true });
            }
            if meta.len() > MAX_FILE_READ_BYTES {
                return json!({ "ok": false, "error": "目标文件超过安全写入大小上限。" });
            }
            let raw_bytes = match fs::read(&real_path) {
                Ok(b) => b,
                Err(e) => return json!({ "ok": false, "error": format!("读取目标文件失败: {e}") }),
            };
            if is_binary_bytes(&raw_bytes) {
                return json!({ "ok": false, "error": "目标疑似二进制文件，禁止文本 patch。" });
            }
            let original = match String::from_utf8(raw_bytes) {
                Ok(s) => s,
                Err(_) => return json!({ "ok": false, "error": "目标文件不是合法 UTF-8，拒绝 patch。" }),
            };
            let match_count = original.matches(&old_owned).count();
            if match_count == 0 {
                return json!({
                    "ok": false,
                    "error": "未找到匹配的 old_text，请先使用 workspace_read 核对准确内容。",
                    "recoverable": true
                });
            }
            if let Some(exp) = expected_matches
                && match_count != exp
            {
                return json!({
                    "ok": false,
                    "error": format!("匹配次数不符：期望 {exp} 次，实际 {match_count} 次。"),
                    "recoverable": true
                });
            }
            if !replace_all && match_count > 1 && expected_matches.is_none() {
                return json!({
                    "ok": false,
                    "error": format!("old_text 出现 {match_count} 次不唯一；请提供更多上下文，或显式设置 replace_all=true。"),
                    "recoverable": true
                });
            }
            let updated = if replace_all {
                original.replace(&old_owned, &new_owned)
            } else {
                original.replacen(&old_owned, &new_owned, 1)
            };
            if updated == original {
                return json!({
                    "ok": true,
                    "verified": true,
                    "changed": false,
                    "path": real_path.to_string_lossy(),
                    "matches": match_count,
                    "summary": "替换前后内容一致，无需写入",
                    "facts": { "path": real_path.to_string_lossy(), "changed": false }
                });
            }

            let mode = meta.permissions().mode();
            if let Err(err) = atomic_write_and_readback(&real_path, updated.as_bytes(), mode) {
                return json!({
                    "ok": false,
                    "error": err,
                    "verified": false
                });
            }
            // Refresh ObservedStateGate so consecutive patches in the same session succeed
            let _ = observed_gate.record_from_disk(&real_path);
            let (added_lines, deleted_lines) = compute_line_delta(&original, &updated);
            deliverables.record_change(
                real_path.to_string_lossy().to_string(),
                "modified",
                added_lines,
                deleted_lines,
                "workspace_patch",
            );

            let replaced = if replace_all { match_count } else { 1 };
            json!({
                "ok": true,
                "verified": true,
                "changed": true,
                "path": real_path.to_string_lossy(),
                "replaced": replaced,
                "bytesWritten": updated.len(),
                "artifacts": [{ "type": "file", "path": real_path.to_string_lossy() }],
                "summary": format!("已原子更新 {}（替换 {} 处）并通过字节回读校验", real_path.display(), replaced),
                "next_hints": [format!("请调用 workspace_verify 对 {} 执行确定性静态校验。", real_path.display())],
                "facts": {
                    "path": real_path.to_string_lossy(),
                    "changed": true,
                    "replaced": replaced,
                    "bytesWritten": updated.len()
                }
            })
        })
        .await
        .map_err(|e| ToolError::Failed(format!("文件 patch 失败: {e}")))?;

        Ok(ToolRawResult::Json(out))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【工作区 Patch 失败】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        format!(
            "\n\n【工作区 Patch 成功】\n文件: {}\n结果: {}\n【工作区 Patch 结束】\n",
            v.get("path").and_then(Value::as_str).unwrap_or(""),
            v.get("summary").and_then(Value::as_str).unwrap_or("")
        )
    }
}

// =========================================================================
// 6. workspace_write (create_if_absent or CAS-verified overwrite)
// =========================================================================

pub struct WorkspaceWriteTool;

#[async_trait]
impl Tool for WorkspaceWriteTool {
    fn name(&self) -> &'static str {
        "workspace_write"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "新建工作区文本文件，或在已读取（ObservedStateGate + CAS）且显式 overwrite=true 时原子覆写文件；写入后必须调用 workspace_verify。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "workspace_write",
                "description": "创建新文本文件或覆写已读取的工作区文件，内置 12 跳软链逃逸检测、敏感路径拦截、CAS 防脏写与原子回读校验。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "目标文件路径" },
                        "content": { "type": "string", "description": "完整 UTF-8 文本内容" },
                        "overwrite": { "type": "boolean", "description": "目标文件已存在时是否允许覆写（必须先 workspace_read 观测），默认 false" }
                    },
                    "required": ["path", "content"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少 content 字符串参数。",
                "recoverable": true
            })));
        };
        let overwrite = args
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if raw_path.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "path 不能为空。",
                "recoverable": true
            })));
        }
        if content.len() as u64 > MAX_FILE_READ_BYTES {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("写入内容超过安全上限（{} 字节）。", MAX_FILE_READ_BYTES),
                "recoverable": true
            })));
        }

        let resolved = resolve_path_input(raw_path, ctx);
        let opts = check_opts(ctx);
        let write_check = check_path_allowed_for_write(&resolved, &ctx.paths, &opts);
        if !write_check.allowed {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": write_check.reason.unwrap_or_else(|| "写入目标被工作区边界拒绝".into()),
                "recoverable": false
            })));
        }
        let real_path = write_check.real_path.clone();
        let existed = match ctx.observed_state.verify_for_write(&real_path, overwrite) {
            Ok(ex) => ex,
            Err(obs_err) => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "code": obs_err.code(),
                    "error": obs_err.message(),
                    "recoverable": true
                })));
            }
        };

        let content_owned = content.to_string();
        let observed_gate = std::sync::Arc::clone(&ctx.observed_state);
        let deliverables = ctx.deliverables.clone();
        remember_resolved_path(ctx, &real_path);

        let out = tokio::task::spawn_blocking(move || -> Value {
            let prev_text = if existed {
                fs::read_to_string(&real_path).unwrap_or_default()
            } else {
                String::new()
            };
            let mode = if existed {
                fs::metadata(&real_path)
                    .map(|m| m.permissions().mode())
                    .unwrap_or(0o644)
            } else {
                0o644
            };
            if let Err(err) = atomic_write_and_readback(&real_path, content_owned.as_bytes(), mode) {
                return json!({
                    "ok": false,
                    "verified": false,
                    "error": err
                });
            }
            let _ = observed_gate.record_from_disk(&real_path);
            let (added_lines, deleted_lines) = compute_line_delta(&prev_text, &content_owned);
            deliverables.record_change(
                real_path.to_string_lossy().to_string(),
                if existed { "modified" } else { "added" },
                added_lines,
                deleted_lines,
                "workspace_write",
            );
            let action_label = if existed { "覆写" } else { "创建" };
            json!({
                "ok": true,
                "verified": true,
                "changed": true,
                "created": !existed,
                "path": real_path.to_string_lossy(),
                "bytesWritten": content_owned.len(),
                "artifacts": [{ "type": "file", "path": real_path.to_string_lossy() }],
                "summary": format!("已原子{action_label} {}（{} 字节）并通过回读校验", real_path.display(), content_owned.len()),
                "next_hints": [format!("请调用 workspace_verify 对 {} 执行确定性静态校验。", real_path.display())],
                "facts": {
                    "path": real_path.to_string_lossy(),
                    "changed": true,
                    "created": !existed,
                    "bytesWritten": content_owned.len()
                }
            })
        })
        .await
        .map_err(|e| ToolError::Failed(format!("文件写入失败: {e}")))?;

        Ok(ToolRawResult::Json(out))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【工作区写入失败】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        format!(
            "\n\n【工作区写入成功】\n文件: {}\n结果: {}\n【工作区写入结束】\n",
            v.get("path").and_then(Value::as_str).unwrap_or(""),
            v.get("summary").and_then(Value::as_str).unwrap_or("")
        )
    }
}

// =========================================================================
// 7. apply_patch (multi-file all-or-nothing preflight + atomic commit)
// =========================================================================

pub struct ApplyPatchTool;

#[derive(Debug)]
enum PatchOp {
    Add { path: String, content: String },
    Delete { path: String },
    Update { path: String, hunks: Vec<UpdateHunk> },
}

#[derive(Debug)]
struct UpdateHunk {
    old_lines: Vec<String>,
    new_lines: Vec<String>,
}

fn parse_apply_patch(patch_text: &str) -> Result<Vec<PatchOp>, String> {
    let lines: Vec<&str> = patch_text.lines().collect();
    let mut i = 0usize;
    let mut ops: Vec<PatchOp> = Vec::new();

    // Optional envelope markers
    while i < lines.len() && lines[i].trim().is_empty() {
        i += 1;
    }
    if i < lines.len() && lines[i].trim() == "*** Begin Patch" {
        i += 1;
    }

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed == "*** End Patch" {
            break;
        }
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if let Some(rest) = line.strip_prefix("*** Add File: ") {
            let path = rest.trim().to_string();
            i += 1;
            let mut content_lines: Vec<String> = Vec::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                if let Some(added) = lines[i].strip_prefix('+') {
                    content_lines.push(added.to_string());
                } else {
                    return Err(format!("Add File `{path}` 第 {} 行必须以 `+` 开头。", i + 1));
                }
                i += 1;
            }
            let mut content = content_lines.join("\n");
            if !content_lines.is_empty() {
                content.push('\n');
            }
            ops.push(PatchOp::Add { path, content });
        } else if let Some(rest) = line.strip_prefix("*** Delete File: ") {
            let path = rest.trim().to_string();
            i += 1;
            ops.push(PatchOp::Delete { path });
        } else if let Some(rest) = line.strip_prefix("*** Update File: ") {
            let path = rest.trim().to_string();
            i += 1;
            let mut hunks: Vec<UpdateHunk> = Vec::new();
            let mut cur_old: Vec<String> = Vec::new();
            let mut cur_new: Vec<String> = Vec::new();
            let mut in_hunk = false;

            while i < lines.len() && !lines[i].starts_with("*** ") {
                let l = lines[i];
                if l.starts_with("@@") {
                    if in_hunk && (!cur_old.is_empty() || !cur_new.is_empty()) {
                        hunks.push(UpdateHunk {
                            old_lines: std::mem::take(&mut cur_old),
                            new_lines: std::mem::take(&mut cur_new),
                        });
                    }
                    in_hunk = true;
                } else if let Some(ctx_line) = l.strip_prefix(' ') {
                    in_hunk = true;
                    cur_old.push(ctx_line.to_string());
                    cur_new.push(ctx_line.to_string());
                } else if let Some(rem) = l.strip_prefix('-') {
                    in_hunk = true;
                    cur_old.push(rem.to_string());
                } else if let Some(add) = l.strip_prefix('+') {
                    in_hunk = true;
                    cur_new.push(add.to_string());
                } else {
                    return Err(format!(
                        "Update File `{path}` 第 {} 行格式无效（需以 `@@`/` `/`+`/`-` 开头）。",
                        i + 1
                    ));
                }
                i += 1;
            }
            if in_hunk && (!cur_old.is_empty() || !cur_new.is_empty()) {
                hunks.push(UpdateHunk {
                    old_lines: cur_old,
                    new_lines: cur_new,
                });
            }
            if hunks.is_empty() {
                return Err(format!("Update File `{path}` 未包含任何有效变更块。"));
            }
            ops.push(PatchOp::Update { path, hunks });
        } else {
            return Err(format!("第 {} 行出现无法识别的补丁指令：`{line}`。", i + 1));
        }
    }

    if ops.is_empty() {
        return Err("补丁中未解析到任何文件操作（Add File / Update File / Delete File）。".into());
    }
    Ok(ops)
}

fn apply_hunks_to_text(path: &str, original: &str, hunks: &[UpdateHunk]) -> Result<String, String> {
    let had_trailing_nl = original.ends_with('\n');
    let mut lines: Vec<String> = original.lines().map(ToString::to_string).collect();

    for (h_idx, hunk) in hunks.iter().enumerate() {
        if hunk.old_lines.is_empty() {
            lines.extend(hunk.new_lines.clone());
            continue;
        }
        let needle_len = hunk.old_lines.len();
        let mut matches = Vec::new();
        if lines.len() >= needle_len {
            for start in 0..=(lines.len() - needle_len) {
                if lines[start..start + needle_len] == hunk.old_lines[..] {
                    matches.push(start);
                }
            }
        }
        if matches.is_empty() {
            return Err(format!(
                "`{path}` 第 {} 个变更块未匹配到原始内容，请先 workspace_read 核对上下文。",
                h_idx + 1
            ));
        }
        if matches.len() > 1 {
            return Err(format!(
                "`{path}` 第 {} 个变更块匹配到 {} 处不唯一，请补充更多上下文行。",
                h_idx + 1,
                matches.len()
            ));
        }
        let pos = matches[0];
        lines.splice(pos..pos + needle_len, hunk.new_lines.clone());
    }

    let mut out = lines.join("\n");
    if had_trailing_nl || !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

#[async_trait]
impl Tool for ApplyPatchTool {
    fn name(&self) -> &'static str {
        "apply_patch"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "以统一补丁格式在单次调用内原子修改多个工作区文件（支持 Add File / Update File / Delete File），全量预检（路径/软链/CAS/唯一匹配）通过后再提交，失败零落盘。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "apply_patch",
                "description": "使用 *** Begin Patch / *** Add File: / *** Update File: / *** Delete File: / *** End Patch 格式执行多文件原子补丁。所有文件通过预检（工作区边界、软链、ObservedStateGate CAS、唯一匹配）后统一落盘；任一文件预检失败则零落盘。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "patch": { "type": "string", "description": "统一补丁文本" }
                    },
                    "required": ["patch"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let patch_text = args.get("patch").and_then(Value::as_str).unwrap_or("");
        if patch_text.trim().is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "patch 内容不能为空。",
                "recoverable": true
            })));
        }
        let ops = match parse_apply_patch(patch_text) {
            Ok(o) => o,
            Err(e) => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "error": e,
                    "recoverable": true
                })));
            }
        };

        enum PlannedCommit {
            Write {
                real_path: PathBuf,
                bytes: Vec<u8>,
                mode: u32,
                kind: &'static str,
            },
            Delete {
                real_path: PathBuf,
            },
        }

        // Phase 1: All-or-Nothing preflight (zero disk writes)
        let opts = check_opts(ctx);
        let mut commits: Vec<PlannedCommit> = Vec::with_capacity(ops.len());
        let mut seen_paths: HashSet<PathBuf> = HashSet::new();

        for op in ops {
            match op {
                PatchOp::Add { path, content } => {
                    let resolved = resolve_path_input(&path, ctx);
                    let wcheck = check_path_allowed_for_write(&resolved, &ctx.paths, &opts);
                    if !wcheck.allowed {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": format!("预检失败（Add {path}）：{}", wcheck.reason.unwrap_or_default()),
                            "recoverable": false
                        })));
                    }
                    let real_path = wcheck.real_path;
                    if !seen_paths.insert(real_path.clone()) {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": format!("预检失败：补丁中重复操作同一文件 {}", real_path.display()),
                            "recoverable": true
                        })));
                    }
                    if let Err(obs_err) = ctx.observed_state.verify_for_write(&real_path, false) {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "code": obs_err.code(),
                            "error": format!("预检失败（Add {path}）：{}", obs_err.message()),
                            "recoverable": true
                        })));
                    }
                    commits.push(PlannedCommit::Write {
                        real_path,
                        bytes: content.into_bytes(),
                        mode: 0o644,
                        kind: "added",
                    });
                }
                PatchOp::Delete { path } => {
                    let resolved = resolve_path_input(&path, ctx);
                    let wcheck = check_path_allowed_for_write(&resolved, &ctx.paths, &opts);
                    if !wcheck.allowed {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": format!("预检失败（Delete {path}）：{}", wcheck.reason.unwrap_or_default()),
                            "recoverable": false
                        })));
                    }
                    let real_path = wcheck.real_path;
                    if !seen_paths.insert(real_path.clone()) {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": format!("预检失败：补丁中重复操作同一文件 {}", real_path.display()),
                            "recoverable": true
                        })));
                    }
                    if let Err(obs_err) = ctx.observed_state.verify_observed_present_and_fresh(&real_path) {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "code": obs_err.code(),
                            "error": format!("预检失败（Delete {path}）：{}", obs_err.message()),
                            "recoverable": true
                        })));
                    }
                    commits.push(PlannedCommit::Delete { real_path });
                }
                PatchOp::Update { path, hunks } => {
                    let resolved = resolve_path_input(&path, ctx);
                    let wcheck = check_path_allowed_for_write(&resolved, &ctx.paths, &opts);
                    if !wcheck.allowed {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": format!("预检失败（Update {path}）：{}", wcheck.reason.unwrap_or_default()),
                            "recoverable": false
                        })));
                    }
                    let real_path = wcheck.real_path;
                    if !seen_paths.insert(real_path.clone()) {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": format!("预检失败：补丁中重复操作同一文件 {}", real_path.display()),
                            "recoverable": true
                        })));
                    }
                    if let Err(obs_err) = ctx.observed_state.verify_observed_present_and_fresh(&real_path) {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "code": obs_err.code(),
                            "error": format!("预检失败（Update {path}）：{}", obs_err.message()),
                            "recoverable": true
                        })));
                    }
                    let meta = match fs::metadata(&real_path) {
                        Ok(m) if m.is_file() => m,
                        Ok(_) => {
                            return Ok(ToolRawResult::Json(json!({
                                "ok": false,
                                "error": format!("预检失败：`{path}` 不是普通文件。"),
                                "recoverable": true
                            })));
                        }
                        Err(e) => {
                            return Ok(ToolRawResult::Json(json!({
                                "ok": false,
                                "error": format!("预检失败：无法读取 `{path}` 元信息: {e}"),
                                "recoverable": true
                            })));
                        }
                    };
                    let raw = match fs::read(&real_path) {
                        Ok(b) => b,
                        Err(e) => {
                            return Ok(ToolRawResult::Json(json!({
                                "ok": false,
                                "error": format!("预检失败：读取 `{path}` 失败: {e}"),
                                "recoverable": true
                            })));
                        }
                    };
                    if is_binary_bytes(&raw) {
                        return Ok(ToolRawResult::Json(json!({
                            "ok": false,
                            "error": format!("预检失败：`{path}` 疑似二进制文件。"),
                            "recoverable": false
                        })));
                    }
                    let original = match String::from_utf8(raw) {
                        Ok(s) => s,
                        Err(_) => {
                            return Ok(ToolRawResult::Json(json!({
                                "ok": false,
                                "error": format!("预检失败：`{path}` 不是合法 UTF-8。"),
                                "recoverable": false
                            })));
                        }
                    };
                    let updated = match apply_hunks_to_text(&path, &original, &hunks) {
                        Ok(u) => u,
                        Err(e) => {
                            return Ok(ToolRawResult::Json(json!({
                                "ok": false,
                                "error": format!("预检失败：{e}"),
                                "recoverable": true
                            })));
                        }
                    };
                    commits.push(PlannedCommit::Write {
                        real_path,
                        bytes: updated.into_bytes(),
                        mode: meta.permissions().mode(),
                        kind: "updated",
                    });
                }
            }
        }

        // Phase 2: Commit all validated changes
        let observed_gate = std::sync::Arc::clone(&ctx.observed_state);
        let deliverables = ctx.deliverables.clone();
        let changed_files = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
            let mut results = Vec::with_capacity(commits.len());
            for commit in commits {
                match commit {
                    PlannedCommit::Write {
                        real_path,
                        bytes,
                        mode,
                        kind,
                    } => {
                        let prev_text = if kind == "updated" {
                            fs::read_to_string(&real_path).unwrap_or_default()
                        } else {
                            String::new()
                        };
                        let next_text = String::from_utf8_lossy(&bytes).into_owned();
                        atomic_write_and_readback(&real_path, &bytes, mode)?;
                        let _ = observed_gate.record_from_disk(&real_path);
                        let (added_lines, deleted_lines) = compute_line_delta(&prev_text, &next_text);
                        deliverables.record_change(
                            real_path.to_string_lossy().to_string(),
                            if kind == "added" { "added" } else { "modified" },
                            added_lines,
                            deleted_lines,
                            "apply_patch",
                        );
                        results.push(json!({
                            "path": real_path.to_string_lossy(),
                            "action": kind,
                            "bytesWritten": bytes.len(),
                            "addedLines": added_lines,
                            "deletedLines": deleted_lines
                        }));
                    }
                    PlannedCommit::Delete { real_path } => {
                        let prev_lines = fs::read_to_string(&real_path)
                            .map(|s| s.lines().count())
                            .unwrap_or(0);
                        fs::remove_file(&real_path)
                            .map_err(|e| format!("删除 {} 失败: {e}", real_path.display()))?;
                        observed_gate.record_absent(real_path.clone());
                        deliverables.record_change(
                            real_path.to_string_lossy().to_string(),
                            "deleted",
                            0,
                            prev_lines,
                            "apply_patch",
                        );
                        results.push(json!({
                            "path": real_path.to_string_lossy(),
                            "action": "deleted",
                            "deletedLines": prev_lines
                        }));
                    }
                }
            }
            Ok(results)
        })
        .await
        .map_err(|e| ToolError::Failed(format!("apply_patch 任务失败: {e}")))?;

        match changed_files {
            Ok(files) => {
                let verify_paths: Vec<String> = files
                    .iter()
                    .filter(|f| f.get("action").and_then(Value::as_str) != Some("deleted"))
                    .filter_map(|f| f.get("path").and_then(Value::as_str).map(ToString::to_string))
                    .collect();
                let first_path = verify_paths.first().cloned().unwrap_or_default();
                let artifacts: Vec<Value> = verify_paths
                    .iter()
                    .map(|p| json!({ "type": "file", "path": p }))
                    .collect();
                Ok(ToolRawResult::Json(json!({
                    "ok": true,
                    "verified": true,
                    "changed": true,
                    "path": first_path,
                    "files": files,
                    "modifiedPaths": verify_paths,
                    "artifacts": artifacts,
                    "summary": format!("apply_patch 已原子提交 {} 个文件变更", files.len()),
                    "next_hints": if !first_path.is_empty() {
                        vec!["请调用 workspace_verify 对修改后的文件执行确定性静态校验。".to_string()]
                    } else {
                        Vec::new()
                    },
                    "facts": {
                        "changed": true,
                        "fileCount": files.len(),
                        "modifiedPaths": verify_paths
                    }
                })))
            }
            Err(err) => Ok(ToolRawResult::Json(json!({
                "ok": false,
                "verified": false,
                "error": err
            }))),
        }
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if v.get("ok").and_then(Value::as_bool) != Some(true) {
            return format!(
                "\n\n【多文件补丁 apply_patch 失败】\n{}\n【结果结束】\n",
                v.get("error").and_then(Value::as_str).unwrap_or("未知错误")
            );
        }
        let mut out = format!(
            "\n\n【多文件补丁 apply_patch 成功】\n{}\n",
            v.get("summary").and_then(Value::as_str).unwrap_or("")
        );
        if let Some(files) = v.get("files").and_then(Value::as_array) {
            for f in files {
                let p = f.get("path").and_then(Value::as_str).unwrap_or("");
                let act = f.get("action").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("- [{act}] {p}\n"));
            }
        }
        out.push_str("【apply_patch 结束】\n");
        out
    }
}

// =========================================================================
// 8. workspace_verify (with .rs/.toml/.kt/.ts + head-tail output retention)
// =========================================================================

pub struct WorkspaceVerifyTool;

enum CheckCmdError {
    /// Target checker binary (e.g. `tsc`, `node`) is not installed on host.
    MissingBinary(String),
    /// Checker timed out, was cancelled, or failed to execute/sandbox.
    Failed(String),
}

async fn run_check_cmd_with_timeout(
    program: &str,
    args: &[&str],
    cwd: &Path,
    timeout_secs: u64,
    sandbox_policy: Option<&crate::sandbox::SandboxPolicy>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(bool, String), CheckCmdError> {
    let mut cmd = if let Some(policy) = sandbox_policy {
        match crate::sandbox::build_sandboxed_program_command(program, args, cwd, policy) {
            Ok(prepared) => prepared.command,
            Err(attr) => return Err(CheckCmdError::Failed(attr.message)),
        }
    } else {
        let mut c = Command::new(program);
        c.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        c
    };

    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            CheckCmdError::MissingBinary(format!("未安装校验工具 {program}: {e}"))
        } else {
            CheckCmdError::Failed(format!("无法启动 {program}: {e}"))
        }
    })?;

    let pid = child.id().map(|id| id as i32);
    let kill_pg = |pid_opt: Option<i32>| {
        if let Some(p) = pid_opt
            && p > 0
        {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(p),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    };

    let output = tokio::select! {
        _ = cancel.cancelled() => {
            kill_pg(pid);
            return Err(CheckCmdError::Failed("校验已取消".into()));
        }
        res = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output()) => {
            match res {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => {
                    kill_pg(pid);
                    return Err(CheckCmdError::Failed(format!("等待 {program} 失败: {e}")));
                }
                Err(_) => {
                    kill_pg(pid);
                    return Err(CheckCmdError::Failed(format!("{program} 校验超时（{timeout_secs}s）")));
                }
            }
        }
    };

    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let trimmed = combined.trim();
    // When running inside bwrap, a missing checker binary produces bwrap execvp ENOENT.
    if !output.status.success()
        && trimmed.contains("bwrap: execvp")
        && (trimmed.contains("No such file or directory") || trimmed.contains("没有那个文件或目录"))
    {
        return Err(CheckCmdError::MissingBinary(format!(
            "未安装校验工具 {program}"
        )));
    }
    // Preserve both head and tail so compiler errors at the end are NEVER clipped!
    let retained = head_tail_truncate(trimmed, 3000, DEFAULT_SPILL_MARKER);
    Ok((output.status.success(), retained))
}

fn find_nearest_ancestor_file(start_dir: &Path, filename: &str, max_depth: usize) -> Option<PathBuf> {
    let mut cur = start_dir.to_path_buf();
    for _ in 0..=max_depth {
        let cand = cur.join(filename);
        if cand.is_file() {
            return Some(cand);
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur {
            break;
        }
        cur = parent.to_path_buf();
    }
    None
}

fn parse_cargo_package_name(cargo_toml: &Path) -> Option<String> {
    let content = fs::read_to_string(cargo_toml).ok()?;
    let mut in_pkg = false;
    for raw in content.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_pkg = line == "[package]";
            continue;
        }
        if in_pkg && let Some(rest) = line.strip_prefix("name") {
            let rest = rest.trim();
            if let Some(val) = rest.strip_prefix('=') {
                let name = val.trim().trim_matches('"').trim_matches('\'').trim();
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
        }
    }
    None
}

fn validate_toml_basic(content: &str) -> Result<(), String> {
    let mut open_bracket_err: Option<String> = None;
    for (idx, raw) in content.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            if !line.ends_with(']') {
                open_bracket_err = Some(format!("第 {} 行表头方括号未闭合: {line}", idx + 1));
                break;
            }
            continue;
        }
        if !line.contains('=') && !line.starts_with('"') && !line.starts_with('\'') && !line.ends_with(',') && !line.starts_with(']') && !line.starts_with('}') && !line.starts_with('{') {
            open_bracket_err = Some(format!("第 {} 行缺少 `=` 赋值符: {line}", idx + 1));
            break;
        }
    }
    if let Some(err) = open_bracket_err {
        return Err(err);
    }
    Ok(())
}

#[async_trait]
impl Tool for WorkspaceVerifyTool {
    fn name(&self) -> &'static str {
        "workspace_verify"
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "对工作区文件执行确定性静态校验（Rust/TOML/Kotlin/TypeScript/JSON/YAML/JS/Python/Shell 语法检查 + git diff --check），保留首尾报错信息。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "workspace_verify",
                "description": "对修改后的文件执行确定性静态校验和 git diff --check。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "待校验文件路径" },
                        "include_git_diff": { "type": "boolean", "description": "是否同时运行 git diff --check，默认 true" },
                        "verification_token": { "type": "string", "description": "内部去重令牌（可选）" }
                    },
                    "required": ["path"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
        let include_git_diff = args
            .get("include_git_diff")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if raw_path.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "verified": false,
                "error": "缺少待校验文件路径 path。",
                "recoverable": true
            })));
        }
        let resolved = resolve_path_input(raw_path, ctx);
        let opts = check_opts(ctx);
        let check = check_path_allowed(&resolved, &ctx.paths, &opts);
        if !check.allowed {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "verified": false,
                "error": check.reason.unwrap_or_else(|| "校验路径被拒绝".into())
            })));
        }
        let real_path = check.real_path.clone();
        let parent_dir = real_path
            .parent()
            .unwrap_or(&ctx.paths.workspace_dir)
            .to_path_buf();
        let ext = real_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let mut checks: Vec<Value> = Vec::new();
        let mut all_ok = true;

        let feat = &ctx.config.get().models.features;
        let has_bwrap = crate::sandbox::probe_host_sandbox_capabilities()
            .bwrap_path
            .is_some();
        let ro_sandbox = has_bwrap.then(|| {
            crate::sandbox::SandboxPolicy::for_runtime_paths(
                an0_config::ShellSandboxMode::ReadOnly,
                &ctx.paths,
                ctx.effective_workspace_dir(),
                Vec::new(),
                false,
                feat.sandbox_allow_unsandboxed_fallback,
            )
        });
        let ww_sandbox = has_bwrap.then(|| {
            crate::sandbox::SandboxPolicy::for_runtime_paths(
                an0_config::ShellSandboxMode::WorkspaceWrite,
                &ctx.paths,
                ctx.effective_workspace_dir(),
                ctx.effective_allowed_workspace_roots(),
                false,
                feat.sandbox_allow_unsandboxed_fallback,
            )
        });
        let mut any_tool_missing = false;
        let mut any_real_check_passed = false;

        match ext.as_str() {
            "rs" => {
                if let Some(cargo_toml) = find_nearest_ancestor_file(&parent_dir, "Cargo.toml", 6) {
                    let cargo_dir = cargo_toml.parent().unwrap_or(&parent_dir).to_path_buf();
                    let pkg_name = parse_cargo_package_name(&cargo_toml);
                    let mut cmd_args: Vec<&str> = vec!["check", "--offline", "--message-format=short"];
                    let pkg_owned;
                    if let Some(pkg) = pkg_name {
                        pkg_owned = pkg;
                        cmd_args.push("-p");
                        cmd_args.push(&pkg_owned);
                    }
                    match run_check_cmd_with_timeout(
                        "cargo",
                        &cmd_args,
                        &cargo_dir,
                        45,
                        ww_sandbox.as_ref(),
                        &ctx.cancel,
                    )
                    .await
                    {
                        Ok((ok, out)) => {
                            if !ok {
                                all_ok = false;
                            } else {
                                any_real_check_passed = true;
                            }
                            checks.push(json!({ "name": "cargo_check", "ok": ok, "output": out }));
                        }
                        Err(CheckCmdError::MissingBinary(err)) => {
                            any_tool_missing = true;
                            checks.push(json!({ "name": "cargo_check", "ok": true, "status": "skipped_tool_missing", "skipped": err }));
                        }
                        Err(CheckCmdError::Failed(err)) => {
                            all_ok = false;
                            checks.push(json!({ "name": "cargo_check", "ok": false, "error": err }));
                        }
                    }
                } else {
                    let p_str = real_path.to_string_lossy().into_owned();
                    let tmp_meta = parent_dir
                        .join(format!(".an0_rustc_{}.rmeta", Uuid::new_v4().simple()));
                    let tmp_meta_str = tmp_meta.to_string_lossy().into_owned();
                    let res = run_check_cmd_with_timeout(
                        "rustc",
                        &["--crate-type", "lib", "--emit=metadata", "-o", &tmp_meta_str, &p_str],
                        &parent_dir,
                        25,
                        ww_sandbox.as_ref(),
                        &ctx.cancel,
                    )
                    .await;
                    let _ = fs::remove_file(&tmp_meta);
                    match res {
                        Ok((ok, out)) => {
                            if !ok {
                                all_ok = false;
                            } else {
                                any_real_check_passed = true;
                            }
                            checks.push(json!({ "name": "rustc_check", "ok": ok, "output": out }));
                        }
                        Err(CheckCmdError::MissingBinary(err)) => {
                            any_tool_missing = true;
                            checks.push(json!({ "name": "rustc_check", "ok": true, "status": "skipped_tool_missing", "skipped": err }));
                        }
                        Err(CheckCmdError::Failed(err)) => {
                            all_ok = false;
                            checks.push(json!({ "name": "rustc_check", "ok": false, "error": err }));
                        }
                    }
                }
            }
            "toml" => {
                let content = fs::read_to_string(&real_path).unwrap_or_default();
                let mut parsed_ok = false;
                if let Ok((ok, out)) = run_check_cmd_with_timeout(
                    "python3",
                    &[
                        "-c",
                        "import sys, tomllib; tomllib.loads(open(sys.argv[1], 'rb').read().decode('utf-8'))",
                        &real_path.to_string_lossy(),
                    ],
                    &parent_dir,
                    10,
                    ro_sandbox.as_ref(),
                    &ctx.cancel,
                )
                .await
                {
                    parsed_ok = true;
                    if !ok {
                        all_ok = false;
                    } else {
                        any_real_check_passed = true;
                    }
                    checks.push(json!({ "name": "toml_parse", "ok": ok, "output": out }));
                }
                if !parsed_ok {
                    match validate_toml_basic(&content) {
                        Ok(()) => {
                            any_real_check_passed = true;
                            checks.push(json!({ "name": "toml_basic", "ok": true }));
                        }
                        Err(e) => {
                            all_ok = false;
                            checks.push(json!({ "name": "toml_basic", "ok": false, "error": e }));
                        }
                    }
                }
            }
            "kt" | "kts" => {
                if let Some(gradlew) = find_nearest_ancestor_file(&parent_dir, "gradlew", 8) {
                    let gradlew_str = gradlew.to_string_lossy().into_owned();
                    let gradle_dir = gradlew.parent().unwrap_or(&parent_dir).to_path_buf();
                    match run_check_cmd_with_timeout(
                        &gradlew_str,
                        &["--console=plain", "compileDebugKotlin", "--offline"],
                        &gradle_dir,
                        45,
                        ww_sandbox.as_ref(),
                        &ctx.cancel,
                    )
                    .await
                    {
                        Ok((ok, out)) => {
                            if !ok {
                                all_ok = false;
                            } else {
                                any_real_check_passed = true;
                            }
                            checks.push(json!({ "name": "gradle_kotlin_check", "ok": ok, "output": out }));
                        }
                        Err(CheckCmdError::MissingBinary(err)) => {
                            any_tool_missing = true;
                            checks.push(json!({ "name": "gradle_kotlin_check", "ok": true, "status": "skipped_tool_missing", "skipped": err }));
                        }
                        Err(CheckCmdError::Failed(err)) => {
                            all_ok = false;
                            checks.push(json!({ "name": "gradle_kotlin_check", "ok": false, "error": err }));
                        }
                    }
                } else {
                    match fs::read_to_string(&real_path) {
                        Ok(_) => {
                            any_real_check_passed = true;
                            checks.push(json!({
                                "name": "kotlin_utf8_read",
                                "ok": true,
                                "skipped": "未检测到 gradlew，已执行 UTF-8 可读性校验"
                            }));
                        }
                        Err(e) => {
                            all_ok = false;
                            checks.push(json!({ "name": "kotlin_utf8_read", "ok": false, "error": e.to_string() }));
                        }
                    }
                }
            }
            "ts" | "tsx" => {
                let p_str = real_path.to_string_lossy().into_owned();
                match run_check_cmd_with_timeout(
                    "tsc",
                    &["--noEmit", "--allowJs", &p_str],
                    &parent_dir,
                    25,
                    ro_sandbox.as_ref(),
                    &ctx.cancel,
                )
                .await
                {
                    Ok((ok, out)) => {
                        if !ok {
                            all_ok = false;
                        } else {
                            any_real_check_passed = true;
                        }
                        checks.push(json!({ "name": "tsc_check", "ok": ok, "output": out }));
                    }
                    Err(CheckCmdError::MissingBinary(err)) => {
                        any_tool_missing = true;
                        checks.push(json!({ "name": "tsc_check", "ok": true, "status": "skipped_tool_missing", "skipped": err }));
                    }
                    Err(CheckCmdError::Failed(err)) => {
                        all_ok = false;
                        checks.push(json!({ "name": "tsc_check", "ok": false, "error": err }));
                    }
                }
            }
            "json" => {
                let content = fs::read_to_string(&real_path).unwrap_or_default();
                match serde_json::from_str::<Value>(&content) {
                    Ok(_) => {
                        any_real_check_passed = true;
                        checks.push(json!({ "name": "json_parse", "ok": true }));
                    }
                    Err(e) => {
                        all_ok = false;
                        checks.push(json!({ "name": "json_parse", "ok": false, "error": e.to_string() }));
                    }
                }
            }
            "yaml" | "yml" => {
                let content = fs::read_to_string(&real_path).unwrap_or_default();
                match serde_yaml_ng::from_str::<Value>(&content) {
                    Ok(_) => {
                        any_real_check_passed = true;
                        checks.push(json!({ "name": "yaml_parse", "ok": true }));
                    }
                    Err(e) => {
                        all_ok = false;
                        checks.push(json!({ "name": "yaml_parse", "ok": false, "error": e.to_string() }));
                    }
                }
            }
            "js" | "mjs" | "cjs" => {
                let p_str = real_path.to_string_lossy().into_owned();
                match run_check_cmd_with_timeout(
                    "node",
                    &["--check", &p_str],
                    &parent_dir,
                    15,
                    ro_sandbox.as_ref(),
                    &ctx.cancel,
                )
                .await
                {
                    Ok((ok, out)) => {
                        if !ok {
                            all_ok = false;
                        } else {
                            any_real_check_passed = true;
                        }
                        checks.push(json!({ "name": "node_check", "ok": ok, "output": out }));
                    }
                    Err(CheckCmdError::MissingBinary(err)) => {
                        any_tool_missing = true;
                        checks.push(json!({ "name": "node_check", "ok": true, "status": "skipped_tool_missing", "skipped": err }));
                    }
                    Err(CheckCmdError::Failed(err)) => {
                        all_ok = false;
                        checks.push(json!({ "name": "node_check", "ok": false, "error": err }));
                    }
                }
            }
            "py" => {
                let p_str = real_path.to_string_lossy().into_owned();
                match run_check_cmd_with_timeout(
                    "python3",
                    &["-m", "py_compile", &p_str],
                    &parent_dir,
                    15,
                    ww_sandbox.as_ref(),
                    &ctx.cancel,
                )
                .await
                {
                    Ok((ok, out)) => {
                        if !ok {
                            all_ok = false;
                        } else {
                            any_real_check_passed = true;
                        }
                        checks.push(json!({ "name": "py_compile", "ok": ok, "output": out }));
                    }
                    Err(CheckCmdError::MissingBinary(err)) => {
                        any_tool_missing = true;
                        checks.push(json!({ "name": "py_compile", "ok": true, "status": "skipped_tool_missing", "skipped": err }));
                    }
                    Err(CheckCmdError::Failed(err)) => {
                        all_ok = false;
                        checks.push(json!({ "name": "py_compile", "ok": false, "error": err }));
                    }
                }
            }
            "sh" | "bash" => {
                let p_str = real_path.to_string_lossy().into_owned();
                match run_check_cmd_with_timeout(
                    "bash",
                    &["-n", &p_str],
                    &parent_dir,
                    15,
                    ro_sandbox.as_ref(),
                    &ctx.cancel,
                )
                .await
                {
                    Ok((ok, out)) => {
                        if !ok {
                            all_ok = false;
                        } else {
                            any_real_check_passed = true;
                        }
                        checks.push(json!({ "name": "bash_syntax", "ok": ok, "output": out }));
                    }
                    Err(CheckCmdError::MissingBinary(err)) => {
                        any_tool_missing = true;
                        checks.push(json!({ "name": "bash_syntax", "ok": true, "status": "skipped_tool_missing", "skipped": err }));
                    }
                    Err(CheckCmdError::Failed(err)) => {
                        all_ok = false;
                        checks.push(json!({ "name": "bash_syntax", "ok": false, "error": err }));
                    }
                }
            }
            _ => {
                // Plain UTF-8 readability verification
                match fs::read_to_string(&real_path) {
                    Ok(_) => {
                        any_real_check_passed = true;
                        checks.push(json!({ "name": "utf8_read", "ok": true }));
                    }
                    Err(e) => {
                        all_ok = false;
                        checks.push(json!({ "name": "utf8_read", "ok": false, "error": e.to_string() }));
                    }
                }
            }
        }

        if include_git_diff
            && let Ok((true, out)) = run_check_cmd_with_timeout(
                "git",
                &["rev-parse", "--is-inside-work-tree"],
                &parent_dir,
                10,
                ro_sandbox.as_ref(),
                &ctx.cancel,
            )
            .await
            && out.trim() == "true"
        {
            let p_str = real_path.to_string_lossy().into_owned();
            if let Ok((ok, diff_out)) = run_check_cmd_with_timeout(
                "git",
                &["diff", "--check", "--", &p_str],
                &parent_dir,
                10,
                ro_sandbox.as_ref(),
                &ctx.cancel,
            )
            .await
            {
                if !ok {
                    all_ok = false;
                }
                checks.push(json!({ "name": "git_diff_check", "ok": ok, "output": diff_out }));
            }
        }

        let verified = all_ok && (any_real_check_passed || !any_tool_missing);
        Ok(ToolRawResult::Json(json!({
            "ok": all_ok,
            "verified": verified,
            "recoverable": !all_ok,
            "path": real_path.to_string_lossy(),
            "checks": checks,
            "summary": if !all_ok {
                format!("静态校验未通过：{}", real_path.display())
            } else if !verified {
                format!("目标语言校验工具未安装，未能完成静态校验：{}", real_path.display())
            } else {
                format!("静态校验通过：{}", real_path.display())
            },
            "facts": {
                "path": real_path.to_string_lossy(),
                "verified": verified,
                "checkCount": checks.len()
            }
        })))
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        let ok = v.get("verified").and_then(Value::as_bool) == Some(true);
        let path = v.get("path").and_then(Value::as_str).unwrap_or("");
        let checks = v
            .get("checks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = format!(
            "\n\n【工作区静态校验{}】\n文件: {path}\n",
            if ok { "通过" } else { "失败" }
        );
        for c in &checks {
            let name = c.get("name").and_then(Value::as_str).unwrap_or("check");
            let cok = c.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let detail = c
                .get("error")
                .or_else(|| c.get("output"))
                .or_else(|| c.get("skipped"))
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push_str(&format!(
                "- {name}: {}{}\n",
                if cok { "通过" } else { "失败" },
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({detail})")
                }
            ));
        }
        out.push_str("【工作区静态校验结束】\n");
        out
    }
}
