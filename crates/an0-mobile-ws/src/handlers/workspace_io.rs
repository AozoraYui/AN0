use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use an0_protocol::{
    ClientFrame, ErrorCode, MAX_MOBILE_WORKSPACE_CHUNK_BYTES, MAX_MOBILE_WORKSPACE_FILE_BYTES,
    MOBILE_CHUNK_YIELD_BYTES, MOBILE_WORKSPACE_DOWNLOAD_CHUNK_BYTES,
    MOBILE_WORKSPACE_UPLOAD_TTL_MS, ServerFrame, WorkspaceFileEntry, compute_owner_key,
};
use an0_tools::{PathCheckOptions, check_path_allowed, check_path_allowed_for_write};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::handlers::upload::decode_canonical_base64;
use crate::state::{ConnSession, ConnState, ServerInner, WorkspaceFileUploadSession};

const MAX_GLOBAL_WORKSPACE_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;
const MAX_LIST_ENTRIES: usize = 500;
const MAX_CHAT_WORKSPACE_FILES: usize = 16;

fn strict_path_opts() -> PathCheckOptions {
    PathCheckOptions {
        enforce_workspace_roots: true,
        block_sensitive: true,
        allowed_roots: Vec::new(),
        allowed_read_only_roots: Vec::new(),
    }
}

/// Returns `<workspace_dir>/.an0_mobile_io/<owner_key>` for the given account.
pub fn account_mobile_io_root(server: &ServerInner, account_id: &str) -> (PathBuf, String) {
    let owner_key = compute_owner_key(account_id);
    let rel = format!(".an0_mobile_io/{owner_key}");
    let abs = server.config_store.paths().workspace_dir.join(&rel);
    (abs, rel)
}

/// Validates and normalizes a client-supplied relative path (forbids traversal, absolute paths,
/// control chars, and internal `.tmp` staging prefix).
fn normalize_relative_path(raw: &str, allow_empty: bool) -> Option<PathBuf> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return allow_empty.then(PathBuf::new);
    }
    if trimmed.len() > 240
        || trimmed.starts_with('/')
        || trimmed.chars().any(|c| c.is_control() || c == '\0')
    {
        return None;
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(&trimmed).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                let lower = s.to_ascii_lowercase();
                if s.is_empty()
                    || s == "."
                    || s == ".."
                    || s == ".tmp"
                    || s == ".git"
                    || lower == ".env"
                    || lower.starts_with(".env.")
                        && !matches!(
                            lower.as_str(),
                            ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
                        )
                    || matches!(
                        lower.as_str(),
                        "models_config.yaml"
                            | "models_config.yml"
                            | "mobile_ws.yaml"
                            | "mobile_ws.yml"
                            | "channels.yaml"
                            | "channels.yml"
                            | "access_control.yaml"
                            | "access_control.yml"
                    )
                {
                    return None;
                }
                clean.push(seg);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.as_os_str().is_empty() && !allow_empty {
        return None;
    }
    Some(clean)
}

fn format_rel_posix(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Resolves optional `workspace_files` attached to `chat.send` (admin-only).
/// Returns `(workspace_relative_path, size_bytes)` pairs verified against `FileAccessPolicy`.
pub fn resolve_authorized_chat_workspace_files(
    server: &ServerInner,
    account_id: &str,
    files: &[String],
) -> Result<Vec<(String, u64)>, ErrorCode> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    if !server.is_admin_account(account_id) {
        return Err(ErrorCode::AdminRequired);
    }
    if files.len() > MAX_CHAT_WORKSPACE_FILES {
        return Err(ErrorCode::InvalidFieldLength);
    }
    let paths_cfg = server.config_store.paths();
    let (sandbox_root, sandbox_rel) = account_mobile_io_root(server, account_id);
    let mut out = Vec::with_capacity(files.len());
    for raw in files {
        let Some(rel) = normalize_relative_path(raw, false) else {
            return Err(ErrorCode::InvalidWorkspacePath);
        };
        let rel_str = format_rel_posix(&rel);
        // Prefer account sandbox first; fall back to workspace_dir if already prefixed or workspace-relative.
        let (candidate, workspace_rel) = if sandbox_root.join(&rel).exists() {
            (sandbox_root.join(&rel), format!("{sandbox_rel}/{rel_str}"))
        } else {
            (paths_cfg.workspace_dir.join(&rel), rel_str)
        };
        let meta = fs::symlink_metadata(&candidate).map_err(|_| ErrorCode::WorkspaceFileNotFound)?;
        if !meta.file_type().is_file() || meta.file_type().is_symlink() {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        if meta.len() > MAX_MOBILE_WORKSPACE_FILE_BYTES {
            return Err(ErrorCode::WorkspaceFileTooLarge);
        }
        let check = check_path_allowed(&candidate, paths_cfg, &strict_path_opts());
        if !check.allowed {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        out.push((workspace_rel, meta.len()));
    }
    Ok(out)
}

fn require_admin_workspace_io<'a>(
    server: &ServerInner,
    conn: &ConnState,
    session: &ConnSession,
    req_id: Option<&'a str>,
) -> Option<&'a str> {
    let Some(rid) = req_id else {
        server.send_error(&conn.handle, false, None, ErrorCode::RequestIdRequired, None);
        return None;
    };
    if !server.is_admin_account(&session.account.id) {
        server.audit("workspace_io_forbidden", &conn.peer);
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::Forbidden,
            Some("仅管理员可使用受限工作区文件 I/O"),
        );
        return None;
    }
    Some(rid)
}

fn arm_workspace_upload_timer(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    upload_id: String,
    request_id: String,
) -> CancellationToken {
    let cancel = CancellationToken::new();
    let c_timer = cancel.clone();
    let srv = Arc::clone(server);
    let cn = Arc::clone(conn);
    tokio::spawn(async move {
        tokio::select! {
            _ = c_timer.cancelled() => return,
            _ = srv.shutdown_token.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(MOBILE_WORKSPACE_UPLOAD_TTL_MS)) => {}
        }
        srv.release_workspace_upload(&cn, &upload_id);
        srv.send_error(
            &cn.handle,
            false,
            Some(&request_id),
            ErrorCode::WorkspaceFileTimeout,
            Some("文件上传超时，已清理临时分片"),
        );
    });
    cancel
}

pub async fn handle_workspace_io_frame(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    frame: ClientFrame,
) {
    let Some(rid) = require_admin_workspace_io(server, conn, session, req_id) else {
        return;
    };
    match frame {
        ClientFrame::WorkspaceFileUploadStart {
            path,
            size_bytes,
            mime_type: _,
            overwrite,
        } => {
            handle_upload_start(server, conn, session, rid, &path, size_bytes, overwrite.unwrap_or(false))
                .await;
        }
        ClientFrame::WorkspaceFileUploadChunk {
            upload_id,
            offset,
            data,
        } => {
            handle_upload_chunk(server, conn, session, rid, &upload_id, offset, &data).await;
        }
        ClientFrame::WorkspaceFileList { dir, scope } => {
            handle_file_list(
                server,
                conn,
                session,
                rid,
                dir.as_deref().unwrap_or(""),
                scope.as_deref().unwrap_or("sandbox"),
            )
            .await;
        }
        ClientFrame::WorkspaceFileDownload { path, scope } => {
            handle_file_download(
                server,
                conn,
                session,
                rid,
                &path,
                scope.as_deref().unwrap_or("sandbox"),
            )
            .await;
        }
        ClientFrame::WorkspaceFileDelete { path } => {
            handle_file_delete(server, conn, session, rid, &path).await;
        }
        _ => {}
    }
}

async fn handle_upload_start(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    rid: &str,
    raw_path: &str,
    size_bytes: u64,
    overwrite: bool,
) {
    if !conn
        .workspace_uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
    {
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::WorkspaceFileInProgress,
            Some("当前连接已有进行中的文件上传"),
        );
        return;
    }
    if !server
        .rate_limiter
        .allow("workspace-upload-account", &session.account.id, 10, 60_000)
    {
        server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
        return;
    }
    if size_bytes == 0 || size_bytes > MAX_MOBILE_WORKSPACE_FILE_BYTES {
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            if size_bytes == 0 {
                ErrorCode::InvalidFieldValue
            } else {
                ErrorCode::WorkspaceFileTooLarge
            },
            Some("文件大小须在 1 字节至 64 MiB 之间"),
        );
        return;
    }
    let Some(rel) = normalize_relative_path(raw_path, false) else {
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::InvalidWorkspacePath,
            Some("非法相对路径"),
        );
        return;
    };

    let (sandbox_root, sandbox_rel) = account_mobile_io_root(server, &session.account.id);
    let target_path = sandbox_root.join(&rel);
    let rel_posix = format_rel_posix(&rel);
    let workspace_rel = format!("{sandbox_rel}/{rel_posix}");
    let paths_cfg = server.config_store.paths().clone();

    // Ensure sandbox root + `.tmp` exist and validate target path with 12-hop symlink + sensitive checks
    let upload_id = Uuid::new_v4().to_string();
    let temp_path = sandbox_root.join(".tmp").join(format!("{upload_id}.part"));

    let sb_c = sandbox_root.clone();
    let tgt_c = target_path.clone();
    let tmp_c = temp_path.clone();
    let prep = tokio::task::spawn_blocking(move || -> Result<(), ErrorCode> {
        fs::create_dir_all(sb_c.join(".tmp")).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        let check = check_path_allowed_for_write(&tgt_c, &paths_cfg, &strict_path_opts());
        if !check.allowed {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        let real_sb = fs::canonicalize(&sb_c).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        if !check.real_path.starts_with(&real_sb) {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        if let Ok(meta) = fs::symlink_metadata(&tgt_c) {
            if meta.file_type().is_symlink() || meta.is_dir() {
                return Err(ErrorCode::InvalidWorkspacePath);
            }
            if !overwrite {
                return Err(ErrorCode::WorkspaceFileExists);
            }
        }
        fs::File::create(&tmp_c).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        Ok(())
    })
    .await;

    match prep {
        Ok(Ok(())) => {}
        Ok(Err(code)) => {
            server.send_error(&conn.handle, false, Some(rid), code, None);
            return;
        }
        Err(_) => {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::WorkspaceFileIoFailed,
                None,
            );
            return;
        }
    }

    // Reserve per-account & global upload byte capacity
    {
        let mut res = server
            .reserved_workspace_upload_bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let acct_res = res.1.get(&session.account.id).copied().unwrap_or(0);
        if acct_res.saturating_add(size_bytes) > MAX_MOBILE_WORKSPACE_FILE_BYTES
            || res.0.saturating_add(size_bytes) > MAX_GLOBAL_WORKSPACE_UPLOAD_BYTES
        {
            let _ = fs::remove_file(&temp_path);
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::WorkspaceFileCapacity,
                Some("服务端文件上传缓冲额度已满，请稍后重试"),
            );
            return;
        }
        res.0 = res.0.saturating_add(size_bytes);
        res.1
            .insert(session.account.id.clone(), acct_res.saturating_add(size_bytes));
    }

    let timer_cancel = arm_workspace_upload_timer(server, conn, upload_id.clone(), rid.to_string());
    let sess = WorkspaceFileUploadSession {
        id: upload_id.clone(),
        request_id: rid.to_string(),
        session_id: session.session_id.clone(),
        account_id: session.account.id.clone(),
        rel_path: workspace_rel.clone(),
        target_path,
        temp_path,
        total_bytes: size_bytes,
        received: 0,
        overwrite,
        hasher: Sha256::new(),
        timer_cancel,
    };
    conn.workspace_uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(upload_id.clone(), sess);

    conn.handle.send_frame(&ServerFrame::WorkspaceFileUploadReady {
        request_id: rid.to_string(),
        upload_id,
        path: workspace_rel,
        next_offset: 0,
        max_chunk_bytes: MAX_MOBILE_WORKSPACE_CHUNK_BYTES,
    });
}

async fn handle_upload_chunk(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    rid: &str,
    upload_id: &str,
    offset: u64,
    data: &str,
) {
    let max_b64_len = MAX_MOBILE_WORKSPACE_CHUNK_BYTES.div_ceil(3) * 4;
    if data.len() < 4 || data.len() > max_b64_len {
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::InvalidWorkspaceChunk,
            None,
        );
        return;
    }
    let Some(chunk) = decode_canonical_base64(data) else {
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::InvalidWorkspaceChunk,
            None,
        );
        return;
    };
    let chunk_len = chunk.len() as u64;
    if chunk.len() > MAX_MOBILE_WORKSPACE_CHUNK_BYTES {
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::InvalidWorkspaceChunk,
            None,
        );
        return;
    }

    // Validate state & extract temp path without holding the lock across file I/O
    let (temp_path, expected_next, is_final, target_path, rel_path, overwrite) = {
        let uploads = conn
            .workspace_uploads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(u) = uploads.get(upload_id) else {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::WorkspaceFileNotFound,
                None,
            );
            return;
        };
        if u.session_id != session.session_id || u.account_id != session.account.id {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::WorkspaceFileNotFound,
                None,
            );
            return;
        }
        if offset != u.received || chunk_len > u.total_bytes.saturating_sub(u.received) {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::InvalidWorkspaceChunk,
                None,
            );
            return;
        }
        let next = u.received + chunk_len;
        (
            u.temp_path.clone(),
            next,
            next == u.total_bytes,
            u.target_path.clone(),
            u.rel_path.clone(),
            u.overwrite,
        )
    };

    // Append chunk to `.part` on blocking thread pool
    let chunk_for_write = chunk.clone();
    let tp_c = temp_path.clone();
    let write_res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new().append(true).open(&tp_c)?;
        f.write_all(&chunk_for_write)?;
        f.flush()?;
        Ok(())
    })
    .await;

    if !matches!(write_res, Ok(Ok(()))) {
        server.release_workspace_upload(conn, upload_id);
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::WorkspaceFileIoFailed,
            Some("写入文件分片失败"),
        );
        return;
    }

    if !is_final {
        let mut uploads = conn
            .workspace_uploads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(u) = uploads.get_mut(upload_id) {
            u.received = expected_next;
            u.hasher.update(&chunk);
            u.timer_cancel.cancel();
            u.timer_cancel =
                arm_workspace_upload_timer(server, conn, u.id.clone(), rid.to_string());
        } else {
            return;
        }
        drop(uploads);
        conn.handle
            .send_frame(&ServerFrame::WorkspaceFileUploadChunkAccepted {
                request_id: rid.to_string(),
                upload_id: upload_id.to_string(),
                next_offset: expected_next,
            });
        return;
    }

    // Finalize: compute SHA-256, atomically move `.part` to target path, release upload reservation
    let digest_hex = {
        let mut uploads = conn
            .workspace_uploads
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(u) = uploads.get_mut(upload_id) else {
            return;
        };
        u.received = expected_next;
        u.hasher.update(&chunk);
        hex::encode(u.hasher.clone().finalize())
    };

    let paths_cfg = server.config_store.paths().clone();
    let (sb_root, _) = account_mobile_io_root(server, &session.account.id);
    let fin_res = tokio::task::spawn_blocking(move || -> Result<(), ErrorCode> {
        let check = check_path_allowed_for_write(&target_path, &paths_cfg, &strict_path_opts());
        if !check.allowed {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        let real_sb = fs::canonicalize(&sb_root).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        if !check.real_path.starts_with(&real_sb) {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        }
        if !overwrite && fs::symlink_metadata(&target_path).is_ok() {
            return Err(ErrorCode::WorkspaceFileExists);
        }
        fs::rename(&temp_path, &target_path).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        Ok(())
    })
    .await;

    server.release_workspace_upload(conn, upload_id);

    match fin_res {
        Ok(Ok(())) => {
            conn.handle
                .send_frame(&ServerFrame::WorkspaceFileUploadCompleted {
                    request_id: rid.to_string(),
                    upload_id: upload_id.to_string(),
                    path: rel_path,
                    size_bytes: expected_next,
                    sha256: digest_hex,
                });
        }
        Ok(Err(code)) => {
            server.send_error(&conn.handle, false, Some(rid), code, None);
        }
        Err(_) => {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::WorkspaceFileIoFailed,
                None,
            );
        }
    }
}

async fn handle_file_list(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    rid: &str,
    raw_dir: &str,
    raw_scope: &str,
) {
    let scope = match raw_scope.trim() {
        "" | "sandbox" => "sandbox",
        "workspace" => "workspace",
        _ => {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::InvalidFieldValue,
                Some("scope 仅支持 sandbox 或 workspace"),
            );
            return;
        }
    };
    let Some(rel_dir) = normalize_relative_path(raw_dir, true) else {
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::InvalidWorkspacePath,
            None,
        );
        return;
    };
    let (sb_root, sb_rel) = account_mobile_io_root(server, &session.account.id);
    let paths_cfg = server.config_store.paths().clone();
    let (base_dir, root_rel) = if scope == "workspace" {
        (paths_cfg.workspace_dir.clone(), String::new())
    } else {
        (sb_root, sb_rel)
    };
    let target_dir = if rel_dir.as_os_str().is_empty() {
        base_dir.clone()
    } else {
        base_dir.join(&rel_dir)
    };
    let dir_posix = format_rel_posix(&rel_dir);

    let listed = tokio::task::spawn_blocking(move || -> Result<Vec<WorkspaceFileEntry>, ErrorCode> {
        if !target_dir.exists() {
            return Ok(Vec::new());
        }
        let meta = fs::symlink_metadata(&target_dir).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        let check = check_path_allowed(&target_dir, &paths_cfg, &strict_path_opts());
        if !check.allowed {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        let mut entries = Vec::new();
        let rd = fs::read_dir(&target_dir).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if name == ".tmp" || name == ".git" {
                continue;
            }
            let p = item.path();
            let Ok(m) = fs::symlink_metadata(&p) else {
                continue;
            };
            if m.file_type().is_symlink() {
                continue;
            }
            if !check_path_allowed(&p, &paths_cfg, &strict_path_opts()).allowed {
                continue;
            }
            let rel_item = if dir_posix.is_empty() {
                name
            } else {
                format!("{dir_posix}/{name}")
            };
            let modified_at_ms = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            entries.push(WorkspaceFileEntry {
                path: rel_item,
                size_bytes: if m.is_dir() { 0 } else { m.len() },
                is_dir: m.is_dir(),
                modified_at_ms,
            });
            if entries.len() >= MAX_LIST_ENTRIES {
                break;
            }
        }
        entries.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.path.cmp(&b.path)));
        Ok(entries)
    })
    .await;

    match listed {
        Ok(Ok(files)) => {
            conn.handle.send_frame(&ServerFrame::WorkspaceFileList {
                request_id: rid.to_string(),
                scope: scope.to_string(),
                dir: format_rel_posix(&rel_dir),
                root_rel,
                files,
            });
        }
        Ok(Err(code)) => {
            server.send_error(&conn.handle, false, Some(rid), code, None);
        }
        Err(_) => {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::WorkspaceFileIoFailed,
                None,
            );
        }
    }
}

async fn handle_file_download(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    rid: &str,
    raw_path: &str,
    raw_scope: &str,
) {
    if !server
        .rate_limiter
        .allow("workspace-download-account", &session.account.id, 30, 60_000)
    {
        server.send_error(&conn.handle, false, Some(rid), ErrorCode::RateLimited, None);
        return;
    }
    let scope = match raw_scope.trim() {
        "" | "sandbox" => "sandbox",
        "workspace" => "workspace",
        _ => {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::InvalidFieldValue,
                None,
            );
            return;
        }
    };
    let Some(rel) = normalize_relative_path(raw_path, false) else {
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::InvalidWorkspacePath,
            None,
        );
        return;
    };
    let (sb_root, _) = account_mobile_io_root(server, &session.account.id);
    let paths_cfg = server.config_store.paths().clone();
    let target = if scope == "workspace" {
        paths_cfg.workspace_dir.join(&rel)
    } else {
        sb_root.join(&rel)
    };
    let rel_posix = format_rel_posix(&rel);

    let tgt_c = target.clone();
    let meta_res = tokio::task::spawn_blocking(move || -> Result<(u64, String), ErrorCode> {
        let meta = fs::symlink_metadata(&tgt_c).map_err(|_| ErrorCode::WorkspaceFileNotFound)?;
        if !meta.file_type().is_file() || meta.file_type().is_symlink() {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        if meta.len() > MAX_MOBILE_WORKSPACE_FILE_BYTES {
            return Err(ErrorCode::WorkspaceFileTooLarge);
        }
        let check = check_path_allowed(&tgt_c, &paths_cfg, &strict_path_opts());
        if !check.allowed {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        let mut f = fs::File::open(&tgt_c).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok((meta.len(), hex::encode(hasher.finalize())))
    })
    .await;

    let (size_bytes, sha256) = match meta_res {
        Ok(Ok(v)) => v,
        Ok(Err(code)) => {
            server.send_error(&conn.handle, false, Some(rid), code, None);
            return;
        }
        Err(_) => {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::WorkspaceFileIoFailed,
                None,
            );
            return;
        }
    };

    let cancel = CancellationToken::new();
    let transfer_key = format!("wsdl:{rid}");
    conn.active_media_transfers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(transfer_key.clone(), cancel.clone());

    if !conn
        .handle
        .send_frame(&ServerFrame::WorkspaceFileDownloadStart {
            request_id: rid.to_string(),
            path: rel_posix.clone(),
            size_bytes,
            sha256: sha256.clone(),
        })
    {
        conn.active_media_transfers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&transfer_key);
        return;
    }

    let handle = conn.handle.clone();
    let conn_bg = Arc::clone(conn);
    let srv_bg = Arc::clone(server);
    let rid_owned = rid.to_string();
    tokio::spawn(async move {
        let mut offset = 0u64;
        let mut failed = false;
        while offset < size_bytes {
            if cancel.is_cancelled() || !handle.is_open() {
                failed = true;
                break;
            }
            while handle.is_open() && handle.queued_bytes() > MOBILE_CHUNK_YIELD_BYTES {
                tokio::select! {
                    _ = cancel.cancelled() => { failed = true; break; }
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
            if failed {
                break;
            }
            let tgt_r = target.clone();
            let off_r = offset;
            let chunk_res = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
                use std::io::Seek;
                let mut f = fs::File::open(&tgt_r)?;
                f.seek(std::io::SeekFrom::Start(off_r))?;
                let mut buf = vec![0u8; MOBILE_WORKSPACE_DOWNLOAD_CHUNK_BYTES];
                let n = f.read(&mut buf)?;
                buf.truncate(n);
                Ok(buf)
            })
            .await;
            let Ok(Ok(bytes)) = chunk_res else {
                failed = true;
                srv_bg.send_error(
                    &handle,
                    false,
                    Some(&rid_owned),
                    ErrorCode::WorkspaceFileIoFailed,
                    Some("读取文件分片失败"),
                );
                break;
            };
            if bytes.is_empty() {
                break;
            }
            let len = bytes.len() as u64;
            let data = BASE64_STD.encode(&bytes);
            if !handle.send_frame(&ServerFrame::WorkspaceFileDownloadChunk {
                request_id: rid_owned.clone(),
                path: rel_posix.clone(),
                offset,
                data,
            }) {
                failed = true;
                break;
            }
            offset += len;
        }
        if !failed && !cancel.is_cancelled() {
            handle.send_frame(&ServerFrame::WorkspaceFileDownloadEnd {
                request_id: rid_owned,
                path: rel_posix,
                size_bytes,
                sha256,
            });
        }
        conn_bg
            .active_media_transfers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&transfer_key);
    });
}

async fn handle_file_delete(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    rid: &str,
    raw_path: &str,
) {
    let Some(rel) = normalize_relative_path(raw_path, false) else {
        server.send_error(
            &conn.handle,
            false,
            Some(rid),
            ErrorCode::InvalidWorkspacePath,
            None,
        );
        return;
    };
    let (sb_root, sb_rel) = account_mobile_io_root(server, &session.account.id);
    let target = sb_root.join(&rel);
    let workspace_rel = format!("{sb_rel}/{}", format_rel_posix(&rel));
    let paths_cfg = server.config_store.paths().clone();

    let res = tokio::task::spawn_blocking(move || -> Result<(), ErrorCode> {
        let meta = fs::symlink_metadata(&target).map_err(|_| ErrorCode::WorkspaceFileNotFound)?;
        if !meta.file_type().is_file() || meta.file_type().is_symlink() {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        let check = check_path_allowed_for_write(&target, &paths_cfg, &strict_path_opts());
        if !check.allowed {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        let real_sb = fs::canonicalize(&sb_root).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        let real_tgt = fs::canonicalize(&target).map_err(|_| ErrorCode::WorkspaceFileNotFound)?;
        if !real_tgt.starts_with(&real_sb) {
            return Err(ErrorCode::InvalidWorkspacePath);
        }
        fs::remove_file(&real_tgt).map_err(|_| ErrorCode::WorkspaceFileIoFailed)?;
        Ok(())
    })
    .await;

    match res {
        Ok(Ok(())) => {
            conn.handle.send_frame(&ServerFrame::WorkspaceFileDeleted {
                request_id: rid.to_string(),
                path: workspace_rel,
            });
        }
        Ok(Err(code)) => {
            server.send_error(&conn.handle, false, Some(rid), code, None);
        }
        Err(_) => {
            server.send_error(
                &conn.handle,
                false,
                Some(rid),
                ErrorCode::WorkspaceFileIoFailed,
                None,
            );
        }
    }
}
