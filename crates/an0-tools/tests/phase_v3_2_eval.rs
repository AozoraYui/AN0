//! Phase V3-2 Tool-Level Integration & Acceptance Suite.
//!
//! Covers:
//! 1. `apply_patch` v2: Standard Unified Diff (add/update/delete/rename), Codex `*** Move to:`,
//!    3-tier fuzzy anchoring (`exact` / `whitespace_normalized` / `hint_anchored`),
//!    CRLF + no-trailing-newline preservation, and `dry_run` preview.
//! 2. `workspace_search`: real `globset` patterns (`**/*.rs`, `src/*.rs`, `!excluded/**`).
//! 3. `workspace_read`: >5 MiB streaming large-file reading + `ObservedStateGate` range CAS.
//! 4. `Turn Checkpoint` + `workspace_undo`: create/modify/delete/rename exact restore,
//!    `list_only`, `dry_run`, multi-turn rollback stack, and Unified Diff previews.
//! 5. `code_intel`: live stdio JSON-RPC 2.0 mock LSP subprocess (`diagnostics` + `didChange` cache
//!    invalidation, `definition`, `references`, `document_symbols`, `workspace_symbols`, `hover`,
//!    `status`), missing-binary graceful fallback, and automatic idle reaping.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use an0_config::{ConfigStore, ModelGroup, RuntimePaths};
use an0_llm::{
    ChatTurn, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse, ModelPoolView,
    ModelTestOutcome, ModelTestTarget, QuickIntentOptions,
};
use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
use an0_storage::An0Db;
use an0_tools::*;
use async_trait::async_trait;
use dashmap::DashMap;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

struct DummyLlm;

#[async_trait]
impl LlmBackend for DummyLlm {
    async fn make_request(
        &self,
        _turns: &[ChatTurn],
        _opts: &LlmRequestOptions,
    ) -> Result<LlmResponse, LlmError> {
        Ok(LlmResponse::default())
    }

    async fn quick_intent_request(
        &self,
        _turns: &[ChatTurn],
        _opts: &QuickIntentOptions,
        _validator: Option<&(dyn Fn(&LlmResponse) -> bool + Send + Sync)>,
    ) -> Result<Option<LlmResponse>, LlmError> {
        Ok(None)
    }

    fn has_intent_models(&self) -> bool {
        false
    }
    fn has_multimodal_intent_model(&self) -> bool {
        false
    }
    fn model_pool_view(&self) -> ModelPoolView {
        ModelPoolView {
            default_group: ModelGroup::Flash,
            available_chat: vec![ModelGroup::Flash],
            available_draw: vec![ModelGroup::Flash],
            supports_gif_output: BTreeMap::new(),
        }
    }
    fn model_group_status_snapshot(&self) -> Value {
        json!({})
    }
    fn list_model_test_targets(&self) -> Vec<ModelTestTarget> {
        Vec::new()
    }
    async fn test_model(
        &self,
        _reference: &str,
        _request_type: Option<LlmRequestType>,
        _prompt: Option<&str>,
        _timeout_ms: Option<u64>,
        _cancel: CancellationToken,
        _persist_now: bool,
    ) -> ModelTestOutcome {
        unreachable!()
    }
}

fn make_ctx(lsp_manager: Option<Arc<LspManager>>) -> (TempDir, ToolContext) {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    let mut paths = RuntimePaths::from_root(root.clone());
    paths.config_template_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("config_template");
    let cfg = Arc::new(ConfigStore::load(paths.clone()).unwrap());
    let db = Arc::new(An0Db::open(paths.data_dir.join("database/an0.db")).unwrap());
    let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
    let checkpoint_store = Arc::new(TurnCheckpointStore::from_data_dir(&paths.data_dir));
    let ctx = ToolContext {
        paths,
        config: cfg,
        db,
        event_bus: None,
        llm: Arc::new(DummyLlm),
        vector: None,
        web_fetcher: Arc::new(WebFetchClient::new(browser)),
        web_search: Arc::new(WebSearchClient::new()),
        image_deliverer: None,
        last_resolved_paths: Arc::new(DashMap::new()),
        platform: "mobile_client".into(),
        channel_mask: ChannelMask::MOBILE,
        user_id: "admin-v32".into(),
        group_id: None,
        is_master: true,
        mobile_admin: true,
        content_safety_admin: true,
        enforce_tool_scope: false,
        authorized_tool_names: HashSet::new(),
        authorized_master_tool_names: HashSet::new(),
        user_message: "phase v3-2 test".into(),
        original_user_message: "phase v3-2 test".into(),
        request_id: "turn-001".into(),
        stage: "test".into(),
        agent_task_id: String::new(),
        confirmed_pending_action: false,
        skip_directory_safety: false,
        approved_private_origins: Vec::new(),
        allow_private_network: false,
        allowed_workspace_roots: vec![root],
        allowed_read_only_roots: Vec::new(),
        observed_state: Arc::new(ObservedStateGate::new()),
        spill_store: None,
        todo_state: TodoState::new(),
        todo_step_counter: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        job_registry: Arc::new(JobRegistry::default()),
        sandbox_mode_override: None,
        deliverables: DeliverablesTracker::new(),
        active_worktree: ActiveWorktreeState::new(),
        active_goal: ActiveGoalState::new(),
        checkpoint_store: Some(checkpoint_store),
        lsp_manager,
        subagent_depth: 0,
        progress_callback: None,
        mobile_images: Vec::new(),
        extra_inline_images: Vec::new(),
        model_group: ModelGroup::Flash,
        draw_model_group: None,
        allowed_model_groups: None,
        allowed_draw_model_groups: None,
        max_generated_image_bytes: 16 * 1024 * 1024,
        cancel: CancellationToken::new(),
    };
    (dir, ctx)
}

async fn read_into_gate(reg: &ToolRegistry, ctx: &ToolContext, path: &std::path::Path) {
    let out = reg
        .execute("workspace_read", json!({ "path": path.to_string_lossy() }), ctx)
        .await
        .unwrap();
    assert!(out.protocol.ok, "workspace_read failed: {:?}", out.data);
}

#[tokio::test]
async fn apply_patch_v2_supports_standard_unified_diff_add_update_rename_delete() {
    let (dir, ctx) = make_ctx(None);
    let reg = build_core_tool_registry();

    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let f_update = src.join("lib.rs");
    let f_rename_from = src.join("old_name.rs");
    let f_rename_to = src.join("new_name.rs");
    let f_delete = src.join("obsolete.rs");
    let f_add = src.join("added.rs");

    fs::write(
        &f_update,
        "pub fn greet() -> &'static str {\n    \"hello\"\n}\n",
    )
    .unwrap();
    fs::write(&f_rename_from, "pub const VERSION: u32 = 1;\n").unwrap();
    fs::write(&f_delete, "// remove me\n").unwrap();

    // Observe existing files first (read-before-write invariant)
    read_into_gate(&reg, &ctx, &f_update).await;
    read_into_gate(&reg, &ctx, &f_rename_from).await;
    read_into_gate(&reg, &ctx, &f_delete).await;

    let unified_patch = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,3 @@
 pub fn greet() -> &'static str {
-    \"hello\"
+    \"hello AN0 v3\"
 }
diff --git a/src/old_name.rs b/src/new_name.rs
--- a/src/old_name.rs
+++ b/src/new_name.rs
@@ -1 +1 @@
-pub const VERSION: u32 = 1;
+pub const VERSION: u32 = 2;
diff --git a/src/added.rs b/src/added.rs
--- /dev/null
+++ b/src/added.rs
@@ -0,0 +1,2 @@
+pub fn bonus() -> usize { 42 }
+// end
diff --git a/src/obsolete.rs b/src/obsolete.rs
--- a/src/obsolete.rs
+++ /dev/null
@@ -1 +0,0 @@
-// remove me
";

    // First verify dry_run does not mutate disk
    let dry = reg
        .execute(
            "apply_patch",
            json!({ "patch": unified_patch, "dry_run": true }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(dry.protocol.ok, "dry_run failed: {:?}", dry.data);
    assert_eq!(dry.data.get("dry_run").and_then(Value::as_bool), Some(true));
    assert_eq!(dry.data.get("files").and_then(Value::as_array).unwrap().len(), 4);
    assert!(!f_add.exists(), "dry_run must not create files");
    assert!(f_delete.exists(), "dry_run must not delete files");

    // Now apply for real
    let applied = reg
        .execute("apply_patch", json!({ "patch": unified_patch }), &ctx)
        .await
        .unwrap();
    assert!(applied.protocol.ok, "apply_patch failed: {:?}", applied.data);

    assert!(fs::read_to_string(&f_update).unwrap().contains("hello AN0 v3"));
    assert!(!f_rename_from.exists());
    assert_eq!(
        fs::read_to_string(&f_rename_to).unwrap(),
        "pub const VERSION: u32 = 2;\n"
    );
    assert!(!f_delete.exists());
    assert_eq!(
        fs::read_to_string(&f_add).unwrap(),
        "pub fn bonus() -> usize { 42 }\n// end\n"
    );

    // Deliverables must have recorded unified diff previews for modified/added/renamed/deleted files
    let changes = ctx.deliverables.changes();
    assert!(changes.len() >= 4);
    assert!(
        changes
            .iter()
            .any(|c| c.path.ends_with("src/lib.rs") && c.diff_preview.as_deref().unwrap_or("").contains("hello AN0 v3")),
        "expected diff_preview for src/lib.rs: {changes:?}"
    );
}

#[tokio::test]
async fn apply_patch_v2_codex_move_fuzzy_matching_and_crlf_preservation() {
    let (dir, ctx) = make_ctx(None);
    let reg = build_core_tool_registry();

    // 1. CRLF file without trailing newline + trailing whitespace + indentation shift (Tier 2)
    let crlf_file = dir.path().join("crlf.rs");
    let crlf_orig = "fn demo() {\r\n    let x = 1;   \r\n    let y = 2;\r\n}";
    fs::write(&crlf_file, crlf_orig).unwrap();

    // 2. Repeated block file requiring Tier 3 hint-anchored match (`@@ -L`)
    let dup_file = dir.path().join("dup.rs");
    let dup_orig = "\
fn first() {
    let value = 10;
    process(value);
}

fn middle() {
    let z = 0;
}

fn second() {
    let   value  =  10;
    process(value);
}
";
    fs::write(&dup_file, dup_orig).unwrap();

    // 3. Codex Move-to pure rename (no hunks)
    let move_src = dir.path().join("alpha.txt");
    let move_dst = dir.path().join("beta.txt");
    fs::write(&move_src, "stay-same\n").unwrap();

    read_into_gate(&reg, &ctx, &crlf_file).await;
    read_into_gate(&reg, &ctx, &dup_file).await;
    read_into_gate(&reg, &ctx, &move_src).await;

    // Note: crlf.rs hunk has slightly shifted indentation (2 spaces instead of 4) and no trailing spaces;
    // dup.rs hunk targets line ~10 with single spaces while file line 11 has extra spaces -> Tier 3 hint_anchored!
    let patch = "\
*** Begin Patch
*** Update File: crlf.rs
@@
   let x = 1;
-  let y = 2;
+  let y = 99;
*** Update File: dup.rs
@@ -10,4 +10,4 @@
 fn second() {
-    let value = 10;
+    let value = 42;
     process(value);
 }
*** Update File: alpha.txt
*** Move to: beta.txt
*** End Patch";

    let out = reg
        .execute("apply_patch", json!({ "patch": patch }), &ctx)
        .await
        .unwrap();
    assert!(out.protocol.ok, "apply_patch fuzzy/crlf/move failed: {:?}", out.data);

    // Check CRLF and no-trailing-newline were preserved, and indentation re-aligned to 4 spaces!
    let crlf_after = fs::read_to_string(&crlf_file).unwrap();
    assert_eq!(
        crlf_after,
        "fn demo() {\r\n    let x = 1;\r\n    let y = 99;\r\n}",
        "CRLF, indentation, and no-trailing-newline must be preserved"
    );

    // Check dup.rs only updated `second()`, leaving `first()` untouched
    let dup_after = fs::read_to_string(&dup_file).unwrap();
    assert!(dup_after.contains("fn first() {\n    let value = 10;"));
    assert!(dup_after.contains("fn second() {\n    let value = 42;"));

    // Check Codex pure rename
    assert!(!move_src.exists());
    assert_eq!(fs::read_to_string(&move_dst).unwrap(), "stay-same\n");

    // Check strategies were reported
    let files = out.data.get("files").and_then(Value::as_array).unwrap();
    let crlf_entry = files
        .iter()
        .find(|f| f.get("path").and_then(Value::as_str).unwrap_or("").ends_with("crlf.rs"))
        .unwrap();
    let strats: Vec<&str> = crlf_entry
        .get("matchStrategies")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        strats.contains(&"whitespace_normalized"),
        "expected whitespace_normalized strategy, got {strats:?}"
    );

    let dup_entry = files
        .iter()
        .find(|f| f.get("path").and_then(Value::as_str).unwrap_or("").ends_with("dup.rs"))
        .unwrap();
    let dup_strats: Vec<&str> = dup_entry
        .get("matchStrategies")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        dup_strats.contains(&"hint_anchored"),
        "expected hint_anchored strategy, got {dup_strats:?}"
    );
}

#[tokio::test]
async fn workspace_search_supports_real_globset_patterns_and_exclusions() {
    let (dir, ctx) = make_ctx(None);
    let reg = build_core_tool_registry();

    fs::create_dir_all(dir.path().join("crates/core/src")).unwrap();
    fs::create_dir_all(dir.path().join("crates/gen/src")).unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("crates/core/src/engine.rs"), "pub const NEEDLE: &str = \"v32\";\n").unwrap();
    fs::write(dir.path().join("crates/gen/src/auto.rs"), "pub const NEEDLE: &str = \"v32\";\n").unwrap();
    fs::write(dir.path().join("src/main.rs"), "const NEEDLE: &str = \"v32\";\n").unwrap();
    fs::write(dir.path().join("src/notes.md"), "NEEDLE in markdown\n").unwrap();

    // 1. `**/*.rs` with exclusion `!crates/gen/**`
    let out1 = reg
        .execute(
            "workspace_search",
            json!({
                "pattern": "NEEDLE",
                "path": dir.path().to_string_lossy(),
                "glob": "**/*.rs, !crates/gen/**"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out1.protocol.ok, "search failed: {:?}", out1.data);
    let hits1: Vec<String> = out1
        .data
        .get("matches")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|m| m.get("file").and_then(Value::as_str).map(ToString::to_string))
        .collect();
    assert!(hits1.iter().any(|p| p.ends_with("crates/core/src/engine.rs")));
    assert!(hits1.iter().any(|p| p.ends_with("src/main.rs")));
    assert!(!hits1.iter().any(|p| p.contains("crates/gen")));
    assert!(!hits1.iter().any(|p| p.ends_with(".md")));

    // 2. Direct single-directory pattern `src/*.rs` (should match src/main.rs, NOT crates/core/src/engine.rs)
    let out2 = reg
        .execute(
            "workspace_search",
            json!({
                "pattern": "NEEDLE",
                "path": dir.path().to_string_lossy(),
                "glob": "src/*.rs"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out2.protocol.ok);
    let hits2: Vec<String> = out2
        .data
        .get("matches")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|m| m.get("file").and_then(Value::as_str).map(ToString::to_string))
        .collect();
    assert_eq!(hits2.len(), 1, "expected only src/main.rs, got {hits2:?}");
    assert!(hits2[0].ends_with("src/main.rs"));
}

#[tokio::test]
async fn workspace_read_streams_over_5mib_file_with_range_cas_tracking() {
    let (dir, ctx) = make_ctx(None);
    let reg = build_core_tool_registry();

    let big_file = dir.path().join("server.log");
    {
        use std::io::Write as _;
        let mut f = fs::File::create(&big_file).unwrap();
        // ~100,000 lines * ~60 bytes ≈ 6.0 MiB (> 5 MiB and > 2 MiB streaming threshold)
        for i in 1..=100_000usize {
            writeln!(f, "2027-01-03T02:00:00Z [INFO] line-{i:06} payload=0123456789abcdef").unwrap();
        }
    }
    let sz = fs::metadata(&big_file).unwrap().len();
    assert!(sz > 5 * 1024 * 1024, "expected >5 MiB file, got {sz}");

    let out = reg
        .execute(
            "workspace_read",
            json!({
                "path": big_file.to_string_lossy(),
                "start_line": 75_000,
                "max_lines": 5
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(out.protocol.ok, "large streaming read failed: {:?}", out.data);
    assert_eq!(out.data.get("streaming").and_then(Value::as_bool), Some(true));
    assert_eq!(out.data.get("totalLines").and_then(Value::as_u64), Some(100_000));
    assert_eq!(out.data.get("startLine").and_then(Value::as_u64), Some(75_000));
    assert_eq!(out.data.get("endLine").and_then(Value::as_u64), Some(75_004));
    let content = out.data.get("content").and_then(Value::as_str).unwrap();
    assert!(content.contains("line-075000"));
    assert!(content.contains("line-075004"));

    // ObservedStateGate recorded a `range:` fingerprint that passes CAS while unchanged
    let canonical = fs::canonicalize(&big_file).unwrap();
    assert!(ctx.observed_state.verify_observed_present_and_fresh(&canonical).is_ok());

    // Appending bytes externally invalidates the range CAS fingerprint
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new().append(true).open(&big_file).unwrap();
        writeln!(f, "external modification").unwrap();
    }
    let stale = ctx.observed_state.verify_observed_present_and_fresh(&canonical);
    assert!(stale.is_err(), "range CAS must detect external file mutation");
}

#[tokio::test]
async fn turn_checkpoint_and_workspace_undo_restore_create_modify_delete_rename_and_stack() {
    let (dir, mut ctx) = make_ctx(None);
    let reg = build_core_tool_registry();

    let f_mod = dir.path().join("mod.txt");
    let f_del = dir.path().join("del.txt");
    let f_ren_old = dir.path().join("ren_old.txt");
    let f_ren_new = dir.path().join("ren_new.txt");
    let f_new = dir.path().join("created.txt");

    fs::write(&f_mod, "v0\n").unwrap();
    fs::write(&f_del, "keep-me\n").unwrap();
    fs::write(&f_ren_old, "move-me\n").unwrap();

    // --- Turn 1: create + modify + delete + rename ---
    ctx.request_id = "turn-001".into();
    read_into_gate(&reg, &ctx, &f_mod).await;
    read_into_gate(&reg, &ctx, &f_del).await;
    read_into_gate(&reg, &ctx, &f_ren_old).await;

    let w = reg
        .execute(
            "workspace_write",
            json!({ "path": f_new.to_string_lossy(), "content": "brand new\n" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(w.protocol.ok);

    let p = reg
        .execute(
            "workspace_patch",
            json!({ "path": f_mod.to_string_lossy(), "old_text": "v0", "new_text": "v1" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(p.protocol.ok);

    let ap = reg
        .execute(
            "apply_patch",
            json!({
                "patch": "*** Begin Patch\n*** Delete File: del.txt\n*** Update File: ren_old.txt\n*** Move to: ren_new.txt\n@@\n-move-me\n+moved-v1\n*** End Patch"
            }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(ap.protocol.ok, "apply_patch failed: {:?}", ap.data);

    // --- Turn 2: modify f_mod again (v1 -> v2) ---
    ctx.request_id = "turn-002".into();
    let p2 = reg
        .execute(
            "workspace_patch",
            json!({ "path": f_mod.to_string_lossy(), "old_text": "v1", "new_text": "v2" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(p2.protocol.ok);
    assert_eq!(fs::read_to_string(&f_mod).unwrap(), "v2\n");

    // List checkpoints: should see turn-002 and turn-001
    let listed = reg
        .execute("workspace_undo", json!({ "list_only": true }), &ctx)
        .await
        .unwrap();
    assert!(listed.protocol.ok);
    assert_eq!(listed.data.get("count").and_then(Value::as_u64), Some(2));

    // Dry-run undo of latest (turn-002) must NOT alter disk
    let dry = reg
        .execute("workspace_undo", json!({ "dry_run": true }), &ctx)
        .await
        .unwrap();
    assert!(dry.protocol.ok);
    assert_eq!(fs::read_to_string(&f_mod).unwrap(), "v2\n");

    // Undo latest (turn-002) -> f_mod returns to v1
    let u2 = reg.execute("workspace_undo", json!({}), &ctx).await.unwrap();
    assert!(u2.protocol.ok, "undo turn-002 failed: {:?}", u2.data);
    assert_eq!(u2.data.get("turn_id").and_then(Value::as_str), Some("turn-002"));
    assert_eq!(fs::read_to_string(&f_mod).unwrap(), "v1\n");

    // Undo turn-001 -> all 4 operations revert cleanly to baseline!
    let u1 = reg
        .execute("workspace_undo", json!({ "turn_id": "turn-001" }), &ctx)
        .await
        .unwrap();
    assert!(u1.protocol.ok, "undo turn-001 failed: {:?}", u1.data);
    assert_eq!(fs::read_to_string(&f_mod).unwrap(), "v0\n");
    assert!(!f_new.exists(), "created file must be deleted on undo");
    assert_eq!(fs::read_to_string(&f_del).unwrap(), "keep-me\n");
    assert_eq!(fs::read_to_string(&f_ren_old).unwrap(), "move-me\n");
    assert!(!f_ren_new.exists(), "renamed destination must be removed on undo");
}

const MOCK_LSP_PYTHON: &str = r#"
import json, sys

def send(obj):
    body = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + body)
    sys.stdout.buffer.flush()

def recv():
    content_len = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("ascii", errors="ignore").strip()
        if not s:
            break
        if s.lower().startswith("content-length:"):
            content_len = int(s.split(":", 1)[1].strip())
    if content_len is None:
        return None
    data = sys.stdin.buffer.read(content_len)
    if not data:
        return None
    return json.loads(data.decode("utf-8"))

docs = {}

def publish_for(uri, text):
    diags = []
    for idx, line in enumerate(text.splitlines()):
        if "BROKEN_SYMBOL" in line:
            diags.append({
                "range": {"start": {"line": idx, "character": 4}, "end": {"line": idx, "character": 17}},
                "severity": 1,
                "code": "E0425",
                "source": "mock-ra",
                "message": "cannot find value `BROKEN_SYMBOL` in this scope"
            })
    send({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {"uri": uri, "diagnostics": diags}
    })

while True:
    msg = recv()
    if msg is None:
        break
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "capabilities": {
                    "textDocumentSync": 1,
                    "definitionProvider": True,
                    "referencesProvider": True,
                    "documentSymbolProvider": True,
                    "workspaceSymbolProvider": True,
                    "hoverProvider": True
                }
            }
        })
    elif method == "textDocument/didOpen":
        td = params["textDocument"]
        docs[td["uri"]] = td["text"]
        publish_for(td["uri"], td["text"])
    elif method == "textDocument/didChange":
        uri = params["textDocument"]["uri"]
        text = params["contentChanges"][-1]["text"]
        docs[uri] = text
        publish_for(uri, text)
    elif method == "textDocument/definition":
        uri = params["textDocument"]["uri"]
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [{
                "uri": uri,
                "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 14}}
            }]
        })
    elif method == "textDocument/references":
        uri = params["textDocument"]["uri"]
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [
                {"uri": uri, "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 14}}},
                {"uri": uri, "range": {"start": {"line": 4, "character": 4}, "end": {"line": 4, "character": 11}}}
            ]
        })
    elif method == "textDocument/documentSymbol":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": [{
                "name": "compute",
                "kind": 12,
                "detail": "fn(u32) -> u32",
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 2, "character": 1}},
                "selectionRange": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 14}},
                "children": []
            }]
        })
    elif method == "workspace/symbol":
        q = params.get("query", "")
        any_uri = next(iter(docs.keys()), "file:///tmp/lib.rs")
        res = []
        if "compute" in q.lower() or not q:
            res.append({
                "name": "compute",
                "kind": 12,
                "location": {
                    "uri": any_uri,
                    "range": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 14}}
                }
            })
        send({"jsonrpc": "2.0", "id": req_id, "result": res})
    elif method == "textDocument/hover":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "contents": {"kind": "markdown", "value": "```rust\npub fn compute(n: u32) -> u32\n```"}
            }
        })
    elif method == "shutdown":
        send({"jsonrpc": "2.0", "id": req_id, "result": None})
    elif method == "exit":
        break
"#;

#[tokio::test]
async fn code_intel_mock_stdio_lsp_end_to_end_and_idle_reap() {
    let lsp_mgr = Arc::new(LspManager::new(Duration::from_millis(300)));
    let (dir, ctx) = make_ctx(Some(Arc::clone(&lsp_mgr)));
    let reg = build_core_tool_registry();

    // Write mock stdio LSP python script in temp dir
    let script_path = dir.path().join("mock_lsp.py");
    fs::write(&script_path, MOCK_LSP_PYTHON).unwrap();
    lsp_mgr.set_override(
        LspLanguage::Rust,
        LspServerOverride {
            program: "python3".into(),
            args: vec!["-u".into(), script_path.to_string_lossy().to_string()],
        },
    );

    // Create a minimal Cargo workspace layout
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    let rs_file = dir.path().join("src/lib.rs");
    fs::write(
        &rs_file,
        "pub fn compute(n: u32) -> u32 {\n    BROKEN_SYMBOL + n\n}\n\npub fn call() {\n    let _ = compute(1);\n}\n",
    )
    .unwrap();

    // 1. diagnostics -> finds E0425 on line 2
    let diag1 = reg
        .execute(
            "code_intel",
            json!({ "action": "diagnostics", "path": rs_file.to_string_lossy() }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(diag1.protocol.ok, "diagnostics failed: {:?}", diag1.data);
    assert_eq!(diag1.data.get("errorCount").and_then(Value::as_u64), Some(1));
    let first_diag = &diag1.data["diagnostics"][0];
    assert_eq!(first_diag["code"].as_str(), Some("E0425"));
    assert_eq!(first_diag["line"].as_u64(), Some(2));
    assert_eq!(lsp_mgr.active_session_count().await, 1);

    // 2. Fix file on disk & re-run diagnostics -> didChange invalidates cache -> 0 errors!
    fs::write(
        &rs_file,
        "pub fn compute(n: u32) -> u32 {\n    n + 1\n}\n\npub fn call() {\n    let _ = compute(1);\n}\n",
    )
    .unwrap();
    let diag2 = reg
        .execute(
            "code_intel",
            json!({ "action": "diagnostics", "path": rs_file.to_string_lossy() }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(diag2.protocol.ok);
    assert_eq!(
        diag2.data.get("errorCount").and_then(Value::as_u64),
        Some(0),
        "didChange must refresh diagnostics after disk edit: {:?}",
        diag2.data
    );

    // 3. definition, references, document_symbols, workspace_symbols, hover, status
    let def = reg
        .execute(
            "code_intel",
            json!({ "action": "definition", "path": rs_file.to_string_lossy(), "line": 6, "character": 13 }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(def.protocol.ok);
    assert_eq!(def.data["locations"][0]["line"].as_u64(), Some(1));

    let refs = reg
        .execute(
            "code_intel",
            json!({ "action": "references", "path": rs_file.to_string_lossy(), "line": 1, "character": 8 }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(refs.protocol.ok);
    assert_eq!(refs.data["count"].as_u64(), Some(2));

    let dsym = reg
        .execute(
            "code_intel",
            json!({ "action": "document_symbols", "path": rs_file.to_string_lossy() }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(dsym.protocol.ok);
    assert_eq!(dsym.data["symbols"][0]["name"].as_str(), Some("compute"));

    let wsym = reg
        .execute(
            "code_intel",
            json!({ "action": "workspace_symbols", "path": dir.path().to_string_lossy(), "query": "compute" }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(wsym.protocol.ok);
    assert_eq!(wsym.data["symbols"][0]["name"].as_str(), Some("compute"));

    let hov = reg
        .execute(
            "code_intel",
            json!({ "action": "hover", "path": rs_file.to_string_lossy(), "line": 1, "character": 8 }),
            &ctx,
        )
        .await
        .unwrap();
    assert!(hov.protocol.ok);
    assert!(hov.data["hover"].as_str().unwrap().contains("fn compute"));

    let status = reg
        .execute("code_intel", json!({ "action": "status" }), &ctx)
        .await
        .unwrap();
    assert!(status.protocol.ok);
    let rust_entry = status.data["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["language"] == "rust")
        .unwrap();
    assert_eq!(rust_entry["available"].as_bool(), Some(true));
    assert_eq!(rust_entry["active_sessions"].as_u64(), Some(1));

    // 4. Missing-binary graceful degradation (point Kotlin to non-existent binary or default unset)
    let kt_file = dir.path().join("Main.kt");
    fs::write(&kt_file, "fun main() {}\n").unwrap();
    let kt_res = reg
        .execute(
            "code_intel",
            json!({ "action": "diagnostics", "path": kt_file.to_string_lossy() }),
            &ctx,
        )
        .await
        .unwrap();
    // If host happens to lack kotlin-language-server, must gracefully report lsp_unavailable
    if kt_res.data.get("ok").and_then(Value::as_bool) == Some(false) {
        assert_eq!(kt_res.data.get("status").and_then(Value::as_str), Some("lsp_unavailable"));
        assert_eq!(kt_res.data.get("recoverable").and_then(Value::as_bool), Some(true));
    }

    // 5. Idle auto-reaping: wait > idle_ttl (300ms) + reaper tick (~150ms) and verify session reaped!
    let mut reaped = false;
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(80)).await;
        if lsp_mgr.active_session_count().await == 0 {
            reaped = true;
            break;
        }
    }
    assert!(reaped, "idle LSP server should be automatically reaped after idle_ttl");
    lsp_mgr.shutdown_all().await;
}

// Keep unused Mutex silence check happy if needed
#[allow(dead_code)]
fn _assert_send_sync() {
    fn is_send<T: Send + Sync>() {}
    is_send::<TurnCheckpointStore>();
    is_send::<LspManager>();
    let _ = Mutex::new(());
}
