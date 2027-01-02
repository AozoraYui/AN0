use std::sync::Arc;
use std::time::Duration;

use an0_protocol::frames::InlineImageInput;
use an0_protocol::{
    ErrorCode, MAX_MOBILE_IMAGE_CHUNK_BYTES, MAX_MOBILE_IMAGES_PER_REQUEST,
    MOBILE_IMAGE_UPLOAD_TTL_MS, ServerFrame, UploadImageDecl, detect_image_mime,
    is_allowed_mobile_upload_mime, normalize_image_mime,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::state::{
    ConnSession, ConnState, ImageUploadSession, ServerInner, UploadStatus, UploadedImageSlot,
};

const MAX_MOBILE_FRAME_LIMIT_BYTES: usize = 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// Strict canonical standard Base64 decoder matching `mobile_ws.js:decodeCanonicalBase64`:
/// rejects whitespace, URL-safe variants, non-canonical trailing bits, and empty output.
pub fn decode_canonical_base64(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let len = bytes.len();
    if len < 4 || !len.is_multiple_of(4) {
        return None;
    }
    let mut padding = 0usize;
    if bytes[len - 1] == b'=' {
        padding = 1;
        if bytes[len - 2] == b'=' {
            padding = 2;
        }
    }
    let content_len = len - padding;
    for &b in &bytes[..content_len] {
        let valid = b.is_ascii_alphanumeric() || b == b'+' || b == b'/';
        if !valid {
            return None;
        }
    }
    for &b in &bytes[content_len..] {
        if b != b'=' {
            return None;
        }
    }
    let decoded = BASE64_STD.decode(value).ok()?;
    if decoded.is_empty() || BASE64_STD.encode(&decoded) != value {
        return None;
    }
    Some(decoded)
}

fn arm_upload_timer(server: &Arc<ServerInner>, conn: &Arc<ConnState>, upload_id: String, request_id: String) -> CancellationToken {
    let cancel = CancellationToken::new();
    let c_timer = cancel.clone();
    let srv = Arc::clone(server);
    let cn = Arc::clone(conn);
    tokio::spawn(async move {
        tokio::select! {
            _ = c_timer.cancelled() => return,
            _ = srv.shutdown_token.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(MOBILE_IMAGE_UPLOAD_TTL_MS)) => {}
        }
        srv.release_image_upload(&cn, &upload_id);
        srv.send_error(&cn.handle, true, Some(&request_id), ErrorCode::ImageUploadTimeout, None);
    });
    cancel
}

pub fn handle_upload_start(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    images: Vec<UploadImageDecl>,
) {
    let Some(rid) = req_id else {
        server.send_error(&conn.handle, true, None, ErrorCode::RequestIdRequired, None);
        return;
    };
    if !conn.image_uploads.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
        server.send_error(&conn.handle, true, Some(rid), ErrorCode::ImageUploadInProgress, None);
        return;
    }
    if !server.rate_limiter.allow("image-upload-account", &session.account.id, 3, 60_000) {
        server.send_error(&conn.handle, true, Some(rid), ErrorCode::RateLimited, None);
        return;
    }
    if images.is_empty() || images.len() > MAX_MOBILE_IMAGES_PER_REQUEST {
        server.send_error(&conn.handle, true, Some(rid), ErrorCode::InvalidImageInput, None);
        return;
    }

    let cfg = server.ws_config();
    let mut total_bytes: usize = 0;
    let mut slots = Vec::with_capacity(images.len());
    for decl in images {
        let Some(canonical_mime) =
            normalize_image_mime(&decl.mime_type).filter(|m| is_allowed_mobile_upload_mime(m))
        else {
            server.send_error(&conn.handle, true, Some(rid), ErrorCode::InvalidImageInput, None);
            return;
        };
        if decl.size_bytes == 0 {
            server.send_error(&conn.handle, true, Some(rid), ErrorCode::InvalidImageInput, None);
            return;
        }
        let Ok(sz) = usize::try_from(decl.size_bytes) else {
            server.send_error(&conn.handle, true, Some(rid), ErrorCode::ImageUploadTooLarge, None);
            return;
        };
        let Some(next_total) = total_bytes.checked_add(sz) else {
            server.send_error(&conn.handle, true, Some(rid), ErrorCode::ImageUploadTooLarge, None);
            return;
        };
        if next_total > cfg.max_message_bytes {
            server.send_error(&conn.handle, true, Some(rid), ErrorCode::ImageUploadTooLarge, None);
            return;
        }
        total_bytes = next_total;
        slots.push(UploadedImageSlot {
            mime_type: canonical_mime.to_string(),
            size_bytes: sz,
            chunks: Vec::new(),
            assembled: None,
            received: 0,
        });
    }

    let global_cap = MAX_MOBILE_FRAME_LIMIT_BYTES.min(cfg.max_message_bytes.saturating_mul(2));
    {
        let mut res = server.reserved_upload_bytes.lock().unwrap_or_else(|e| e.into_inner());
        let acct_reserved = res.1.get(&session.account.id).copied().unwrap_or(0);
        if acct_reserved.saturating_add(total_bytes) > cfg.max_message_bytes
            || res.0.saturating_add(total_bytes) > global_cap
        {
            server.send_error(&conn.handle, true, Some(rid), ErrorCode::ImageUploadCapacity, None);
            return;
        }
        res.0 += total_bytes;
        res.1.insert(session.account.id.clone(), acct_reserved + total_bytes);
    }

    let upload_id = Uuid::new_v4().to_string();
    let timer_cancel = arm_upload_timer(server, conn, upload_id.clone(), rid.to_string());
    let upload = ImageUploadSession {
        id: upload_id.clone(),
        request_id: rid.to_string(),
        session_id: session.session_id.clone(),
        account_id: session.account.id.clone(),
        images: slots,
        total_bytes,
        next_image_index: 0,
        status: UploadStatus::Uploading,
        timer_cancel,
    };
    conn.image_uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(upload_id.clone(), upload);

    conn.handle.send_frame(&ServerFrame::ChatImageUploadReady {
        request_id: rid.to_string(),
        upload_id,
        image_index: 0,
        next_offset: 0,
    });
}

#[allow(clippy::too_many_arguments)]
pub fn handle_upload_chunk(
    server: &Arc<ServerInner>,
    conn: &Arc<ConnState>,
    session: &ConnSession,
    req_id: Option<&str>,
    upload_id: &str,
    image_index: u64,
    offset: u64,
    data: &str,
) {
    let max_b64_len = MAX_MOBILE_IMAGE_CHUNK_BYTES.div_ceil(3) * 4;
    let mut should_release = false;
    let mut response_frame: Option<ServerFrame> = None;
    let mut err_code: Option<ErrorCode> = None;

    {
        let mut uploads = conn.image_uploads.lock().unwrap_or_else(|e| e.into_inner());
        let Some(upload) = uploads.get_mut(upload_id) else {
            server.send_error(&conn.handle, true, req_id, ErrorCode::ImageUploadNotFound, None);
            return;
        };
        if req_id != Some(upload.request_id.as_str())
            || upload.session_id != session.session_id
            || upload.account_id != session.account.id
            || upload.status != UploadStatus::Uploading
        {
            server.send_error(&conn.handle, true, req_id, ErrorCode::ImageUploadNotFound, None);
            return;
        }
        let img_idx = usize::try_from(image_index).unwrap_or(usize::MAX);
        let off = usize::try_from(offset).unwrap_or(usize::MAX);

        if img_idx != upload.next_image_index
            || img_idx >= upload.images.len()
            || off != upload.images[img_idx].received
            || data.len() < 4
            || data.len() > max_b64_len
        {
            server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidImageChunk, None);
            return;
        }

        let Some(chunk) = decode_canonical_base64(data) else {
            server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidImageChunk, None);
            return;
        };
        let slot = &mut upload.images[img_idx];
        if chunk.len() > MAX_MOBILE_IMAGE_CHUNK_BYTES || chunk.len() > slot.size_bytes.saturating_sub(slot.received) {
            server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidImageChunk, None);
            return;
        }

        slot.received += chunk.len();
        slot.chunks.push(chunk);

        if slot.received == slot.size_bytes {
            let mut assembled = Vec::with_capacity(slot.size_bytes);
            for c in slot.chunks.drain(..) {
                assembled.extend_from_slice(&c);
            }
            if detect_image_mime(&assembled) != Some(slot.mime_type.as_str()) {
                should_release = true;
                err_code = Some(ErrorCode::InvalidImageInput);
            } else {
                slot.assembled = Some(assembled);
                upload.next_image_index += 1;
            }
        }

        if !should_release {
            upload.timer_cancel.cancel();
            upload.timer_cancel = arm_upload_timer(server, conn, upload.id.clone(), upload.request_id.clone());
            if upload.next_image_index == upload.images.len() {
                upload.status = UploadStatus::Complete;
                response_frame = Some(ServerFrame::ChatImageUploadCompleted {
                    request_id: upload.request_id.clone(),
                    upload_id: upload.id.clone(),
                    total_bytes: upload.total_bytes as u64,
                });
            } else {
                let next_idx = upload.next_image_index;
                let next_off = upload.images[next_idx].received as u64;
                response_frame = Some(ServerFrame::ChatImageUploadChunkAccepted {
                    request_id: upload.request_id.clone(),
                    upload_id: upload.id.clone(),
                    image_index: next_idx,
                    next_offset: next_off,
                });
            }
        }
    }

    if should_release {
        server.release_image_upload(conn, upload_id);
        if let Some(code) = err_code {
            server.send_error(&conn.handle, true, req_id, code, None);
        }
        return;
    }
    if let Some(frame) = response_frame {
        conn.handle.send_frame(&frame);
    }
}

pub fn decode_inline_images(
    server: &ServerInner,
    conn: &ConnState,
    req_id: Option<&str>,
    input: Option<Vec<InlineImageInput>>,
) -> Option<Vec<DecodedImage>> {
    let Some(items) = input else {
        return Some(Vec::new());
    };
    if items.len() > MAX_MOBILE_IMAGES_PER_REQUEST {
        server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidImageInput, None);
        return None;
    }
    let cfg = server.ws_config();
    let mut out = Vec::with_capacity(items.len());
    let mut total = 0usize;
    for item in items {
        let Some(canonical_mime) =
            normalize_image_mime(&item.mime_type).filter(|m| is_allowed_mobile_upload_mime(m))
        else {
            server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidImageInput, None);
            return None;
        };
        if item.data.len() < 4 {
            server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidImageInput, None);
            return None;
        }
        let Some(bytes) = decode_canonical_base64(&item.data) else {
            server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidImageInput, None);
            return None;
        };
        if detect_image_mime(&bytes) != Some(canonical_mime) {
            server.send_error(&conn.handle, true, req_id, ErrorCode::InvalidImageInput, None);
            return None;
        }
        total = total.saturating_add(bytes.len());
        if total > cfg.max_message_bytes {
            server.send_error(&conn.handle, true, req_id, ErrorCode::ImageUploadTooLarge, None);
            return None;
        }
        out.push(DecodedImage { mime_type: canonical_mime.to_string(), bytes });
    }
    Some(out)
}
