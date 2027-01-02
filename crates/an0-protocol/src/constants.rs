/// Mobile WebSocket wire protocol version (compatible with AN0-APP v0.8.14+).
pub const MOBILE_WS_PROTOCOL: u32 = 3;
/// Progressive v4 extension identifiers advertised alongside v3 compatibility.
pub const MOBILE_WS_EXTENSIONS: &[&str] = &["task_hub_v4", "workspace_file_io_v1"];

/// Max inbound WS text frame size (8 MiB).
pub const MAX_MOBILE_WS_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Max decoded bytes per uploaded image chunk (4 MiB).
pub const MAX_MOBILE_IMAGE_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// Max decoded bytes per uploaded workspace file chunk (4 MiB).
pub const MAX_MOBILE_WORKSPACE_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// Workspace file upload/download has no fixed per-file cap (`0` = unlimited, bounded only by host
/// free disk watermark `MOBILE_WORKSPACE_MIN_FREE_DISK_BYTES`).
pub const MAX_MOBILE_WORKSPACE_FILE_BYTES: u64 = 0;
/// Minimum free disk space reserved on the target volume during mobile workspace uploads (512 MiB).
pub const MOBILE_WORKSPACE_MIN_FREE_DISK_BYTES: u64 = 512 * 1024 * 1024;
/// Raw chunk size for streaming workspace file downloads (256 KiB).
pub const MOBILE_WORKSPACE_DOWNLOAD_CHUNK_BYTES: usize = 256 * 1024;
/// Inactivity TTL for chunked workspace file uploads (5 min).
pub const MOBILE_WORKSPACE_UPLOAD_TTL_MS: u64 = 5 * 60 * 1000;
/// Max characters allowed in a cross-device synced draft payload.
pub const MAX_SYNC_DRAFT_TEXT_CHARS: usize = 32_768;
/// Max AI-generated output image size (code-verified 16 MiB).
pub const MAX_MOBILE_OUTPUT_IMAGE_BYTES: usize = 16 * 1024 * 1024;
/// Max images per single mobile chat/draw request.
pub const MAX_MOBILE_IMAGES_PER_REQUEST: usize = 20;
/// Raw chunk size for streaming AI output images (24 KiB).
pub const MOBILE_OUTPUT_IMAGE_CHUNK_BYTES: usize = 24 * 1024;
/// Raw chunk size for streaming history media images (64 KiB).
pub const MOBILE_HISTORY_MEDIA_CHUNK_BYTES: usize = 64 * 1024;

/// Fixed bucket size for differential SHA-256 history sync (DO NOT CHANGE).
pub const MOBILE_HISTORY_SYNC_BUCKET_SIZE: i64 = 200;
/// Page character budget for `chat.history` and `chat.history.around` (180 KiB).
pub const MAX_MOBILE_HISTORY_PAGE_CHARS: usize = 180 * 1024;
/// Page character budget for `chat.history.sync_range` (384 KiB).
pub const MAX_MOBILE_SYNC_RANGE_CHARS: usize = 384 * 1024;

/// Max process trace steps per assistant turn.
pub const MAX_MOBILE_PROCESS_STEPS: usize = 48;
/// Max structured entries per process step.
pub const MAX_PROCESS_STEP_ENTRIES: usize = 48;

/// Interactive approval wait timeout (180s).
pub const MOBILE_APPROVAL_TIMEOUT_MS: u64 = 180_000;
/// Disconnect grace period for detached active tasks (120s).
pub const MOBILE_DISCONNECT_GRACE_MS: u64 = 120_000;
/// Reserve time for final reply wrap-up when total timeout is finite (120s).
pub const MOBILE_AGENT_FINAL_REPLY_RESERVE_MS: u64 = 120_000;
/// Inactivity TTL for chunked image upload sessions (5 min).
pub const MOBILE_IMAGE_UPLOAD_TTL_MS: u64 = 5 * 60 * 1000;
/// Heartbeat sweep interval (15s).
pub const MOBILE_HEARTBEAT_INTERVAL_MS: u64 = 15_000;
/// Max missed pings for authenticated sockets (40 * 15s = 10 min; Doze-tolerant).
pub const MOBILE_AUTH_MAX_MISSED_PINGS: u32 = 40;
/// Max idle ms for authenticated sockets (30 min).
pub const MOBILE_AUTH_MAX_IDLE_MS: u64 = 30 * 60 * 1000;
/// Max missed pings for unauthenticated sockets (2 * 15s = 30s).
pub const MOBILE_UNAUTH_MAX_MISSED_PINGS: u32 = 2;
/// Max idle ms for unauthenticated sockets (5 min).
pub const MOBILE_UNAUTH_MAX_IDLE_MS: u64 = 5 * 60 * 1000;

/// Socket write-buffer backpressure terminate threshold (2 MiB).
pub const MOBILE_BACKPRESSURE_TERMINATE_BYTES: usize = 2 * 1024 * 1024;
/// Chunked sender yield threshold (128 KiB).
pub const MOBILE_CHUNK_YIELD_BYTES: usize = 128 * 1024;
