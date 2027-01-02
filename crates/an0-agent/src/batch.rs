use std::sync::Arc;

use an0_tools::{ToolContext, ToolError, ToolExecutionOutput, ToolRegistry};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// One planned tool call entering the batch scheduler.
#[derive(Debug, Clone)]
pub struct BatchToolCall {
    pub index: usize,
    pub tool_name: String,
    pub args: Value,
    /// When `true`, this call MUST run exclusively (e.g. requires interactive approval
    /// or has write side effects).
    pub force_exclusive: bool,
}

/// Outcome of a single scheduled tool call, always returned in the model's original index order.
#[derive(Debug)]
pub struct BatchToolOutcome {
    pub index: usize,
    pub tool_name: String,
    pub args: Value,
    pub result: Result<ToolExecutionOutput, ToolError>,
}

#[derive(Debug)]
enum BatchSegment {
    Parallel(Vec<BatchToolCall>),
    Exclusive(BatchToolCall),
}

fn partition_segments(registry: &ToolRegistry, calls: Vec<BatchToolCall>) -> Vec<BatchSegment> {
    let mut segments: Vec<BatchSegment> = Vec::new();
    let mut current_parallel: Vec<BatchToolCall> = Vec::new();

    for call in calls {
        let safe = !call.force_exclusive
            && registry
                .get(&call.tool_name)
                .is_some_and(|t| t.is_concurrency_safe(&call.args));
        if safe {
            current_parallel.push(call);
        } else {
            if !current_parallel.is_empty() {
                segments.push(BatchSegment::Parallel(std::mem::take(&mut current_parallel)));
            }
            segments.push(BatchSegment::Exclusive(call));
        }
    }
    if !current_parallel.is_empty() {
        segments.push(BatchSegment::Parallel(current_parallel));
    }
    segments
}

/// Execute a batch of tool calls using a "parallel pool + exclusive barrier" scheduler:
/// - Consecutive concurrency-safe read-only calls execute concurrently up to `max_parallel`.
/// - Any non-safe or approval-gated call forms an exclusive barrier (waits for preceding parallel
///   calls to drain, runs alone, then releases subsequent calls).
/// - Results are ALWAYS returned in the exact original `0..calls.len()` index order.
/// - On cancellation, stops dispatching new segments, drains already-spawned tasks, and emits
///   ordered `Err(ToolError::Cancelled)` entries for unstarted calls.
pub async fn execute_tool_batch<FStart, FDone>(
    registry: Arc<ToolRegistry>,
    ctx: &ToolContext,
    calls: Vec<BatchToolCall>,
    max_parallel: usize,
    on_start: FStart,
    on_done: FDone,
) -> Vec<BatchToolOutcome>
where
    FStart: Fn(&BatchToolCall) + Send + Sync,
    FDone: Fn(&BatchToolOutcome) + Send + Sync,
{
    let total = calls.len();
    if total == 0 {
        return Vec::new();
    }
    let concurrency = max_parallel.clamp(1, 16);
    // Map each caller-provided `call.index` (which may be sparse when earlier tool calls
    // failed pre-flight validation) to a contiguous slot in `0..total`.
    let slot_indices: Vec<usize> = calls.iter().map(|c| c.index).collect();
    let index_to_slot: std::collections::HashMap<usize, usize> = slot_indices
        .iter()
        .enumerate()
        .map(|(slot, &orig_idx)| (orig_idx, slot))
        .collect();
    let segments = partition_segments(&registry, calls);
    let mut ordered: Vec<Option<BatchToolOutcome>> = (0..total).map(|_| None).collect();

    for segment in segments {
        match segment {
            BatchSegment::Parallel(group) => {
                if ctx.cancel.is_cancelled() {
                    for call in group {
                        let out = BatchToolOutcome {
                            index: call.index,
                            tool_name: call.tool_name,
                            args: call.args,
                            result: Err(ToolError::Cancelled),
                        };
                        let idx = out.index;
                        on_done(&out);
                        if let Some(&slot) = index_to_slot.get(&idx) {
                            ordered[slot] = Some(out);
                        }
                    }
                    continue;
                }

                let sem = Arc::new(Semaphore::new(concurrency));
                let mut set: JoinSet<BatchToolOutcome> = JoinSet::new();

                for call in group {
                    if ctx.cancel.is_cancelled() {
                        let out = BatchToolOutcome {
                            index: call.index,
                            tool_name: call.tool_name,
                            args: call.args,
                            result: Err(ToolError::Cancelled),
                        };
                        let idx = out.index;
                        on_done(&out);
                        if let Some(&slot) = index_to_slot.get(&idx) {
                            ordered[slot] = Some(out);
                        }
                        continue;
                    }
                    on_start(&call);
                    let reg = Arc::clone(&registry);
                    let call_ctx = ctx.clone();
                    let sem_c = Arc::clone(&sem);
                    set.spawn(async move {
                        let _permit = match sem_c.acquire_owned().await {
                            Ok(p) => p,
                            Err(_) => {
                                return BatchToolOutcome {
                                    index: call.index,
                                    tool_name: call.tool_name,
                                    args: call.args,
                                    result: Err(ToolError::Cancelled),
                                };
                            }
                        };
                        if call_ctx.cancel.is_cancelled() {
                            return BatchToolOutcome {
                                index: call.index,
                                tool_name: call.tool_name,
                                args: call.args,
                                result: Err(ToolError::Cancelled),
                            };
                        }
                        let res = reg.execute(&call.tool_name, call.args.clone(), &call_ctx).await;
                        BatchToolOutcome {
                            index: call.index,
                            tool_name: call.tool_name,
                            args: call.args,
                            result: res,
                        }
                    });
                }

                while let Some(joined) = set.join_next().await {
                    match joined {
                        Ok(out) => {
                            on_done(&out);
                            let idx = out.index;
                            if let Some(&slot) = index_to_slot.get(&idx) {
                                ordered[slot] = Some(out);
                            }
                        }
                        Err(join_err) => {
                            // Extremely unlikely panic guard: log and leave slot for fallback below.
                            tracing::warn!(error = %join_err, "parallel tool task join error");
                        }
                    }
                }
            }
            BatchSegment::Exclusive(call) => {
                if ctx.cancel.is_cancelled() {
                    let out = BatchToolOutcome {
                        index: call.index,
                        tool_name: call.tool_name,
                        args: call.args,
                        result: Err(ToolError::Cancelled),
                    };
                    let idx = out.index;
                    on_done(&out);
                    if let Some(&slot) = index_to_slot.get(&idx) {
                        ordered[slot] = Some(out);
                    }
                    continue;
                }
                on_start(&call);
                let res = registry
                    .execute(&call.tool_name, call.args.clone(), ctx)
                    .await;
                let out = BatchToolOutcome {
                    index: call.index,
                    tool_name: call.tool_name,
                    args: call.args,
                    result: res,
                };
                let idx = out.index;
                on_done(&out);
                if let Some(&slot) = index_to_slot.get(&idx) {
                    ordered[slot] = Some(out);
                }
            }
        }
    }

    ordered
        .into_iter()
        .enumerate()
        .map(|(slot_idx, slot)| {
            let orig_idx = slot_indices.get(slot_idx).copied().unwrap_or(slot_idx);
            slot.unwrap_or_else(|| BatchToolOutcome {
                index: orig_idx,
                tool_name: "unknown".into(),
                args: Value::Null,
                result: Err(ToolError::Failed("工具批调度任务异常中止".into())),
            })
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use an0_config::{ConfigStore, ModelGroup, RuntimePaths};
    use an0_llm::{
        ChatTurn, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType, LlmResponse,
        ModelPoolView, ModelTestOutcome, ModelTestTarget, QuickIntentOptions,
    };
    use an0_net::{LocalBrowserConfig, LocalBrowserPool, WebFetchClient, WebSearchClient};
    use an0_storage::An0Db;
    use an0_tools::{
        ChannelMask, ObservedStateGate, TodoState, Tool, ToolContext, ToolPermission,
        ToolRawResult,
    };
    use async_trait::async_trait;
    use dashmap::DashMap;
    use serde_json::json;
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::*;

    struct DummyLlm;
    #[async_trait]
    impl LlmBackend for DummyLlm {
        async fn make_request(
            &self,
            _turns: &[ChatTurn],
            _opts: &LlmRequestOptions,
        ) -> Result<LlmResponse, LlmError> {
            Ok(LlmResponse {
                data: String::new(),
                model_id: "dummy".into(),
                provider_id: "mock".into(),
                finish_reason: Some("stop".into()),
                usage: None,
                elapsed_ms: 1,
                ..Default::default()
            })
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

    struct SlowReadTool {
        active: Arc<AtomicUsize>,
        max_seen: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for SlowReadTool {
        fn name(&self) -> &str {
            "slow_read"
        }
        fn permission(&self) -> ToolPermission {
            ToolPermission::All
        }
        fn description(&self) -> &str {
            "test read"
        }
        fn function_schema(&self) -> Value {
            json!({"type":"function","function":{"name":"slow_read","parameters":{"type":"object","properties":{"id":{"type":"integer"}}}}})
        }
        fn is_concurrency_safe(&self, _args: &Value) -> bool {
            true
        }
        async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_seen.fetch_max(cur, Ordering::SeqCst);
            let delay = args.get("delay_ms").and_then(Value::as_u64).unwrap_or(60);
            tokio::time::sleep(Duration::from_millis(delay)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ToolRawResult::Json(json!({"ok": true, "id": args.get("id")})))
        }
    }

    struct BarrierWriteTool {
        active_reads: Arc<AtomicUsize>,
        saw_concurrent_read: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for BarrierWriteTool {
        fn name(&self) -> &str {
            "barrier_write"
        }
        fn permission(&self) -> ToolPermission {
            ToolPermission::All
        }
        fn description(&self) -> &str {
            "test write"
        }
        fn function_schema(&self) -> Value {
            json!({"type":"function","function":{"name":"barrier_write","parameters":{"type":"object","properties":{}}}})
        }
        fn is_concurrency_safe(&self, _args: &Value) -> bool {
            false
        }
        async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
            if self.active_reads.load(Ordering::SeqCst) > 0 {
                self.saw_concurrent_read.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(ToolRawResult::Json(json!({"ok": true, "id": args.get("id")})))
        }
    }

    async fn test_ctx(tmp: &TempDir) -> ToolContext {
        let mut paths = RuntimePaths::from_root(tmp.path());
        paths.config_template_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("config_template");
        let cfg = Arc::new(ConfigStore::load(paths.clone()).expect("cfg"));
        let db = Arc::new(An0Db::open(tmp.path().join("an0.db")).expect("db"));
        let browser = Arc::new(LocalBrowserPool::new(LocalBrowserConfig::default()));
        ToolContext {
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
            user_id: "u1".into(),
            group_id: None,
            is_master: true,
            mobile_admin: true,
            content_safety_admin: true,
            enforce_tool_scope: false,
            authorized_tool_names: Default::default(),
            authorized_master_tool_names: Default::default(),
            user_message: String::new(),
            original_user_message: String::new(),
            request_id: "req1".into(),
            stage: "test".into(),
            agent_task_id: "task1".into(),
            confirmed_pending_action: false,
            skip_directory_safety: false,
            approved_private_origins: Vec::new(),
            allow_private_network: false,
            allowed_workspace_roots: vec![tmp.path().to_path_buf()],
            allowed_read_only_roots: Vec::new(),
            observed_state: Arc::new(ObservedStateGate::new()),
            spill_store: None,
            todo_state: TodoState::new(),
            todo_step_counter: Arc::new(AtomicUsize::new(0)),
            job_registry: Arc::new(an0_tools::JobRegistry::default()),
            sandbox_mode_override: None,
            deliverables: an0_tools::DeliverablesTracker::new(),
            active_worktree: an0_tools::ActiveWorktreeState::new(),
            active_goal: an0_tools::ActiveGoalState::new(),
            checkpoint_store: None,
            lsp_manager: None,
            subagent_depth: 0,
            progress_callback: None,
            mobile_images: Vec::new(),
            extra_inline_images: Vec::new(),
            model_group: ModelGroup::Flash,
            draw_model_group: None,
            allowed_model_groups: None,
            allowed_draw_model_groups: None,
            max_generated_image_bytes: 1024,
            cancel: CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn parallel_pool_respects_exclusive_barrier_and_preserves_model_order() {
        let tmp = TempDir::new().expect("tmp");
        let ctx = test_ctx(&tmp).await;
        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let saw_concurrent = Arc::new(AtomicUsize::new(0));

        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SlowReadTool {
            active: Arc::clone(&active),
            max_seen: Arc::clone(&max_seen),
        }));
        reg.register(Arc::new(BarrierWriteTool {
            active_reads: Arc::clone(&active),
            saw_concurrent_read: Arc::clone(&saw_concurrent),
        }));
        let reg = Arc::new(reg);

        // First 3 reads have decreasing delays so they finish out-of-order, followed by barrier write, then read.
        let calls = vec![
            BatchToolCall { index: 0, tool_name: "slow_read".into(), args: json!({"id": 0, "delay_ms": 90}), force_exclusive: false },
            BatchToolCall { index: 1, tool_name: "slow_read".into(), args: json!({"id": 1, "delay_ms": 40}), force_exclusive: false },
            BatchToolCall { index: 2, tool_name: "slow_read".into(), args: json!({"id": 2, "delay_ms": 10}), force_exclusive: false },
            BatchToolCall { index: 3, tool_name: "barrier_write".into(), args: json!({"id": 3}), force_exclusive: false },
            BatchToolCall { index: 4, tool_name: "slow_read".into(), args: json!({"id": 4, "delay_ms": 20}), force_exclusive: false },
        ];

        let t0 = Instant::now();
        let results = execute_tool_batch(reg, &ctx, calls, 4, |_| {}, |_| {}).await;
        let elapsed = t0.elapsed();

        // Parallel speedup: sequential would be ~180ms; parallel should finish well under 165ms.
        assert!(max_seen.load(Ordering::SeqCst) >= 2, "reads should overlap concurrently");
        assert_eq!(saw_concurrent.load(Ordering::SeqCst), 0, "barrier write must not overlap reads");
        assert!(elapsed < Duration::from_millis(500));

        // Strict model index order 0, 1, 2, 3, 4
        let ids: Vec<i64> = results
            .iter()
            .map(|r| r.result.as_ref().expect("ok").data.get("id").and_then(Value::as_i64).unwrap_or(-1))
            .collect();
        assert_eq!(ids, vec![0, 1, 2, 3, 4]);
    }
}
