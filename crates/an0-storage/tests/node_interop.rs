#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use an0_protocol::{
    HistoryImageRef, HistoryUsage, MobileHistoryItem, compute_history_sync_buckets,
    compute_mobile_history_sync_canonical, compute_owner_key,
};
use an0_storage::{
    AccountStore, An0Db, HandshakeScope, HistoryTurnInput, StateStore, mobile_memory_user_id,
};
use serde_json::{Value, json};
use tempfile::TempDir;

/// M0/M4 Golden Interop Proof (pure-Rust, zero runtime Node.js dependency):
/// 1. Loads frozen SQLite databases (`node_account.db`, `node_an0.db`) and expected sync hashes
///    (`node_golden.json`) generated directly by the legacy Node.js `MobileAccountStore`,
///    `AIDatabase`, and `mobile_ws.js` sync hasher before legacy JS removal.
/// 2. Copies them into a clean TempDir and opens them with Rust (`AccountStore`, `An0Db`).
/// 3. Proves byte-for-byte compatibility across:
///    - `scrypt-v2` password hashes & constant-time verification
///    - Server access keys, session token rotation, backup sessions, and UTC daily quotas
///    - `user_histories` + `draw_only` exclusion
///    - 13-field `\u001f` canonical sync string + 200-row `\u001e` SHA-256 bucket digests
#[tokio::test]
async fn rust_opens_node_generated_databases_and_matches_sync_hashes_byte_for_byte() {
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let tmp = TempDir::new().unwrap();
    let account_db_path = tmp.path().join("account.db");
    let an0_db_path = tmp.path().join("an0.db");
    fs::copy(fixtures_dir.join("node_account.db"), &account_db_path).unwrap();
    fs::copy(fixtures_dir.join("node_an0.db"), &an0_db_path).unwrap();

    let golden_raw = fs::read_to_string(fixtures_dir.join("node_golden.json")).unwrap();
    let node_data: Value = serde_json::from_str(&golden_raw).unwrap();
    let now = 1_798_718_400_000_i64;

    // 1. Open Node-generated account.db in Rust and verify EVERY cryptographic & DB contract
    let rust_accounts = AccountStore::open(&account_db_path).unwrap();
    let access_tok = node_data["accessToken"].as_str().unwrap();
    let handshake = rust_accounts
        .verify_handshake_credential(&format!("Bearer {access_tok}"), now + 1000)
        .await
        .unwrap()
        .expect("Rust must accept Node-generated server access key");
    assert_eq!(handshake.scope, HandshakeScope::Global);

    // Rust verifies Node's scrypt-v2 password hash directly
    let logged_in = rust_accounts
        .login("interop_user", "NodeToRust#2026!", "RustPhone", "AN0 0.8.14 (Build 71)", None, None, now + 2000)
        .await
        .expect("Rust must authenticate Node scrypt-v2 password hash");
    assert_eq!(logged_in.account.id, node_data["accountId"].as_str().unwrap());
    assert_eq!(logged_in.account.qq_user_id, "956753394");
    assert_eq!(mobile_memory_user_id(&logged_in.account), "956753394");

    // Rust resumes Node's backup session token and promotes it
    let backup_tok = node_data["backupToken"].as_str().unwrap();
    let resumed = rust_accounts
        .resume_session(backup_tok, Some("RustRestored"), "", None, now + 3000)
        .await
        .expect("Rust must resume Node backup session token");
    assert_eq!(resumed.session_kind, "device");
    assert_eq!(resumed.token_version, 2);

    // Rust reads Node's exact persisted UTC quota (1 -> 2)
    let next_quota = rust_accounts
        .reserve_chat_quota(&resumed.session_id, resumed.token_version, "956753394", 100, 1000, now + 4000)
        .await
        .unwrap();
    assert_eq!(next_quota.account_attempts, 2);
    assert_eq!(next_quota.server_attempts, 2);

    // 2. Open Node-generated an0.db in Rust and verify rows + draw_only filter
    let rust_db = Arc::new(An0Db::open(&an0_db_path).unwrap());
    assert_eq!(rust_db.get_conversation_history("956753394").await.unwrap().len(), 2);
    assert_eq!(rust_db.get_mobile_history_rows("956753394", true, None, None, 20).await.unwrap().len(), 3);

    // 3. Verify BYTE-FOR-BYTE sync canonical string & 200-bucket SHA-256 hash parity
    let items = vec![
        MobileHistoryItem {
            id: 1,
            role: "user".into(),
            text: "你好 AN0".into(),
            format: "plain".into(),
            date: "2026-12-31".into(),
            created_at: String::new(),
            created_at_ms: Some(now),
            source: "mobile".into(),
            draw_only: false,
            images: vec![],
            process_steps: vec![],
            model_id: None,
            elapsed_ms: None,
            usage: None,
        },
        MobileHistoryItem {
            id: 2,
            role: "assistant".into(),
            text: "## 你好\n\n来自 **Node** 的回复".into(),
            format: "markdown".into(),
            date: "2026-12-31".into(),
            created_at: String::new(),
            created_at_ms: Some(now + 1000),
            source: "mobile".into(),
            draw_only: false,
            images: vec![HistoryImageRef {
                id: "550e8400-e29b-41d4-a716-446655440000".into(),
                mime_type: "image/png".into(),
                size_bytes: 2048,
                caption: Some("图1".into()),
            }],
            process_steps: vec![],
            model_id: Some("flash-1".into()),
            elapsed_ms: Some(420),
            usage: Some(HistoryUsage {
                input_tokens: Some(15),
                output_tokens: Some(28),
                incomplete: false,
                model_calls: None,
                missing_model_calls: None,
            }),
        },
    ];
    assert_eq!(compute_mobile_history_sync_canonical(&items[0]), node_data["c0"].as_str().unwrap());
    assert_eq!(compute_mobile_history_sync_canonical(&items[1]), node_data["c1"].as_str().unwrap());
    assert_eq!(compute_owner_key("956753394"), node_data["ownerKey"].as_str().unwrap());
    let buckets = compute_history_sync_buckets(&items);
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0].hash, node_data["bucketHash"].as_str().unwrap());

    // 4. Concurrent interleaved appends via StateStore (simulating QQ + Mobile concurrency) lose ZERO rows
    let state = Arc::new(StateStore::new(Arc::clone(&rust_db)));
    let mut handles = Vec::new();
    for i in 0..20 {
        let st = Arc::clone(&state);
        handles.push(tokio::spawn(async move {
            st.append_user_history(
                "956753394",
                vec![
                    HistoryTurnInput {
                        role: "user".into(),
                        parts: json!([{"text": format!("q-{i}")}]),
                        meta: json!({"source": if i % 2 == 0 { "mobile_chat" } else { "direct_chat" }}),
                        date_str: Some("2026-12-31".into()),
                        created_at: None,
                    },
                    HistoryTurnInput {
                        role: "model".into(),
                        parts: json!([{"text": format!("a-{i}")}]),
                        meta: json!({"source": if i % 2 == 0 { "mobile_chat" } else { "direct_chat" }}),
                        date_str: Some("2026-12-31".into()),
                        created_at: None,
                    },
                ],
            )
            .await
            .unwrap();
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    // 2 initial non-draw_only turns + 20 * 2 concurrent turns = 42 intact rows
    let final_history = state.get_user_history("956753394").await.unwrap();
    assert_eq!(final_history.len(), 42);
}
