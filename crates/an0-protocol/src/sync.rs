use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::constants::MOBILE_HISTORY_SYNC_BUCKET_SIZE;
use crate::process_trace::{ProcessStep, estimate_process_steps_chars};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryImageRef {
    pub id: String,
    pub mime_type: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryUsage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub incomplete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_calls: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_model_calls: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MobileHistoryItem {
    pub id: i64,
    pub role: String,
    pub text: String,
    pub format: String,
    pub date: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    pub source: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub draw_only: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<HistoryImageRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub process_steps: Vec<ProcessStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<HistoryUsage>,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySyncBucket {
    pub bucket: i64,
    pub start_id: i64,
    pub end_id: i64,
    pub count: usize,
    pub hash: String,
}

/// Exact mapping from `user_histories.meta` fields to Android/WS `source` code.
pub fn mobile_history_source_code(
    meta_source: &str,
    meta_scope: &str,
    meta_group_id: &str,
) -> &'static str {
    let is_group = meta_scope == "group" || !meta_group_id.trim().is_empty();
    match meta_source {
        "mobile_chat" => "mobile",
        "qq_official_bot" => {
            if is_group {
                "qq_official_group"
            } else {
                "qq_official_private"
            }
        }
        "fast_chat" => "qq_group",
        "direct" | "direct_chat" => {
            if is_group {
                "qq_group"
            } else {
                "qq_private"
            }
        }
        _ => {
            if is_group {
                "qq_group"
            } else {
                "other"
            }
        }
    }
}

/// BYTE-FOR-BYTE canonical serialization matching `mobile_ws.js:computeMobileHistorySyncCanonical`
/// and `AN0-APP/AnoLocalHistoryStore.kt:computeSyncItemCanonical`.
///
/// INVARIANT: 13 fields joined by ASCII Unit Separator `\u{001f}` (0x1F).
/// `process_steps`, `format`, and `created_at` (string) are INTENTIONALLY excluded.
pub fn compute_mobile_history_sync_canonical(item: &MobileHistoryItem) -> String {
    let role = if item.role == "assistant" { "assistant" } else { "user" };
    let source = if item.source.is_empty() { "mobile" } else { item.source.as_str() };
    let created_at_ms = item.created_at_ms.map(|v| v.to_string()).unwrap_or_default();
    let draw_only = if item.draw_only { "1" } else { "0" };
    let model_id = item.model_id.as_deref().unwrap_or("");
    let input_tokens = item
        .usage
        .as_ref()
        .and_then(|u| u.input_tokens)
        .map(|v| v.to_string())
        .unwrap_or_default();
    let output_tokens = item
        .usage
        .as_ref()
        .and_then(|u| u.output_tokens)
        .map(|v| v.to_string())
        .unwrap_or_default();
    let elapsed_ms = item.elapsed_ms.map(|v| v.to_string()).unwrap_or_default();
    let usage_incomplete = if item.usage.as_ref().is_some_and(|u| u.incomplete) { "1" } else { "0" };
    let images = item
        .images
        .iter()
        .map(|img| {
            format!(
                "{}:{}:{}:{}",
                img.id,
                img.mime_type,
                img.size_bytes,
                img.caption.as_deref().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join(",");

    [
        item.id.to_string(),
        role.to_string(),
        source.to_string(),
        item.date.clone(),
        created_at_ms,
        draw_only.to_string(),
        model_id.to_string(),
        input_tokens,
        output_tokens,
        elapsed_ms,
        usage_incomplete.to_string(),
        images,
        item.text.clone(),
    ]
    .join("\u{001f}")
}

/// First 16 lowercase hex chars of SHA-256(owner).
pub fn compute_owner_key(owner: &str) -> String {
    let digest = Sha256::digest(owner.as_bytes());
    hex::encode(&digest[..8])
}

/// Compute 200-row ID buckets with SHA-256 prefix-16 hashes over items in strictly ascending `id` order.
/// Adjacent canonical strings in the same bucket are separated by ASCII Record Separator `\u{001e}` (0x1E).
pub fn compute_history_sync_buckets(items: &[MobileHistoryItem]) -> Vec<HistorySyncBucket> {
    let mut sorted: Vec<&MobileHistoryItem> = items.iter().filter(|i| i.id >= 1).collect();
    sorted.sort_by_key(|i| i.id);

    let mut out: Vec<HistorySyncBucket> = Vec::new();
    let mut cur_bucket: Option<i64> = None;
    let mut cur_count: usize = 0;
    let mut hasher = Sha256::new();

    let flush = |bucket_idx: i64, count: usize, h: Sha256, out: &mut Vec<HistorySyncBucket>| {
        let digest = h.finalize();
        out.push(HistorySyncBucket {
            bucket: bucket_idx,
            start_id: bucket_idx * MOBILE_HISTORY_SYNC_BUCKET_SIZE + 1,
            end_id: (bucket_idx + 1) * MOBILE_HISTORY_SYNC_BUCKET_SIZE,
            count,
            hash: hex::encode(&digest[..8]),
        });
    };

    for item in sorted {
        let b = (item.id - 1) / MOBILE_HISTORY_SYNC_BUCKET_SIZE;
        if cur_bucket != Some(b) {
            if let Some(prev) = cur_bucket {
                let finished = std::mem::take(&mut hasher);
                flush(prev, cur_count, finished, &mut out);
            }
            cur_bucket = Some(b);
            cur_count = 0;
        } else {
            hasher.update(b"\x1e");
        }
        let canonical = compute_mobile_history_sync_canonical(item);
        hasher.update(canonical.as_bytes());
        cur_count += 1;
    }

    if let Some(last) = cur_bucket {
        flush(last, cur_count, hasher, &mut out);
    }
    out
}

pub fn estimate_history_item_budget_chars(item: &MobileHistoryItem) -> usize {
    item.text.encode_utf16().count() + estimate_process_steps_chars(&item.process_steps)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::process_trace::{ProcessStepKind, ProcessStepStatus};

    #[test]
    fn canonical_hash_excludes_process_steps_and_buckets_independently() {
        let mut item1 = MobileHistoryItem {
            id: 1,
            role: "user".into(),
            text: "你好".into(),
            format: "plain".into(),
            date: "2026-12-31".into(),
            created_at: "2026-12-31 12:00:00".into(),
            created_at_ms: Some(1_798_718_400_000),
            source: "mobile".into(),
            draw_only: false,
            images: vec![],
            process_steps: vec![],
            model_id: None,
            elapsed_ms: None,
            usage: None,
        };
        let mut item2 = MobileHistoryItem {
            id: 2,
            role: "assistant".into(),
            text: "你好呀".into(),
            format: "markdown".into(),
            date: "2026-12-31".into(),
            created_at: "2026-12-31 12:00:01".into(),
            created_at_ms: Some(1_798_718_401_000),
            source: "mobile".into(),
            draw_only: false,
            images: vec![HistoryImageRef {
                id: "550e8400-e29b-41d4-a716-446655440000".into(),
                mime_type: "image/png".into(),
                size_bytes: 1234,
                caption: Some("cap".into()),
            }],
            process_steps: vec![],
            model_id: Some("flash".into()),
            elapsed_ms: Some(500),
            usage: Some(HistoryUsage {
                input_tokens: Some(10),
                output_tokens: Some(20),
                incomplete: false,
                model_calls: Some(1),
                missing_model_calls: Some(0),
            }),
        };
        let item201 = MobileHistoryItem { id: 201, ..item1.clone() };

        let b_before = compute_history_sync_buckets(&[item1.clone(), item2.clone(), item201]);
        assert_eq!(b_before.len(), 2);
        assert_eq!(b_before[0].bucket, 0);
        assert_eq!(b_before[0].start_id, 1);
        assert_eq!(b_before[0].end_id, 200);
        assert_eq!(b_before[1].bucket, 1);
        assert_eq!(b_before[1].start_id, 201);
        assert_eq!(b_before[1].end_id, 400);

        // Adding process_steps and removing bucket 1 MUST NOT alter bucket 0 hash
        item2.process_steps.push(ProcessStep {
            id: "s1".into(),
            kind: ProcessStepKind::Generation,
            status: ProcessStepStatus::Completed,
            round: None,
            tool: None,
            title: "生成完成".into(),
            summary: None,
            detail: Some("full detail".into()),
            entries: vec![],
            args_preview: None,
            result_preview: None,
            elapsed_ms: None,
            approval_status: None,
            approval_risk: None,
            approval_wait_ms: None,
            approval_id: None,
            ts_ms: None,
        });
        item1.created_at = "different".into();
        let b_after = compute_history_sync_buckets(&[item1, item2]);
        assert_eq!(b_after.len(), 1);
        assert_eq!(b_after[0].hash, b_before[0].hash);
    }
}
