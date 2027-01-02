use std::collections::HashSet;
use std::sync::LazyLock;

use an0_config::ModelGroup;
use an0_llm::{
    ChatTurn, ContentPart, LlmBackend, LlmError, LlmRequestOptions, LlmRequestType,
};
use an0_tools::head_tail_truncate;
use regex::Regex;
use tokio_util::sync::CancellationToken;

/// Image fixed token budget per inline image attachment.
const IMAGE_FIXED_TOKENS: usize = 850;
/// Per-turn structural overhead in tokens.
const TURN_OVERHEAD_TOKENS: usize = 16;
/// Safety multiplier applied by `TokenEstimator` (1.15x).
const SAFETY_MULTIPLIER: f64 = 1.15;
/// Head & tail preserved characters when pruning an oversized old `tool_result`.
const PRUNE_HEAD_CHARS: usize = 1_000;
const PRUNE_TAIL_CHARS: usize = 1_000;

static CONTEXT_OVERFLOW_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)context_length_exceeded|maximum\s+context\s+length|context\s+window\s+(?:exceeded|limit)|too\s+many\s+tokens|prompt\s+is\s+too\s+long|exceeds?\s+the\s+maximum\s+(?:number\s+of\s+)?tokens|input\s+is\s+too\s+long|token\s+limit\s+exceeded|上下文(?:长度|窗口)?超限|超出最大(?:上下文|令牌|token)",
    )
    .unwrap_or_else(|e| unreachable!("valid regex: {e}"))
});

/// Detect whether an upstream `LlmError` indicates context length / token window overflow.
pub fn is_context_overflow_error(err: &LlmError) -> bool {
    match err {
        LlmError::ContextLengthExceeded(_) => true,
        LlmError::RequestFailed(msg) => CONTEXT_OVERFLOW_RE.is_match(msg),
        _ => false,
    }
}

/// Lightweight deterministic token estimator:
/// - CJK / fullwidth chars: ~1.5 chars/token
/// - ASCII / other chars: ~3.8 chars/token
/// - Inline images: fixed budget (`IMAGE_FIXED_TOKENS`)
/// - Multiplied by 1.15 safety factor.
pub struct TokenEstimator;

impl TokenEstimator {
    pub fn estimate_text_tokens(text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        let mut cjk_chars: usize = 0;
        let mut other_chars: usize = 0;
        for ch in text.chars() {
            if is_cjk_char(ch) {
                cjk_chars += 1;
            } else {
                other_chars += 1;
            }
        }
        let raw = (cjk_chars as f64 / 1.5) + (other_chars as f64 / 3.8);
        (raw * SAFETY_MULTIPLIER).ceil() as usize
    }

    pub fn estimate_turn_tokens(turn: &ChatTurn) -> usize {
        let mut total = TURN_OVERHEAD_TOKENS;
        for part in &turn.parts {
            match part {
                ContentPart::Text(s) => total += Self::estimate_text_tokens(s),
                ContentPart::Image(_) => total += IMAGE_FIXED_TOKENS,
                ContentPart::ToolCall(tc) => {
                    total += Self::estimate_text_tokens(&tc.name)
                        + Self::estimate_text_tokens(&tc.arguments_json)
                        + 12;
                }
                ContentPart::ToolResult(tr) => {
                    total += Self::estimate_text_tokens(&tr.tool_name)
                        + Self::estimate_text_tokens(&tr.content)
                        + 12;
                }
            }
        }
        if let Some(ref r) = turn.reasoning_content {
            total += Self::estimate_text_tokens(r);
        }
        total
    }

    pub fn estimate_messages_tokens(messages: &[ChatTurn]) -> usize {
        messages.iter().map(Self::estimate_turn_tokens).sum()
    }
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x2EFF
            | 0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}

/// Configuration for Stage C.1 context window governance.
#[derive(Debug, Clone, Copy)]
pub struct ContextWindowConfig {
    pub soft_limit_tokens: usize,
    pub keep_recent_steps: usize,
    pub prune_tool_result_chars: usize,
    pub max_overflow_retries: usize,
    pub compactor_model_group: ModelGroup,
}

impl Default for ContextWindowConfig {
    fn default() -> Self {
        Self {
            soft_limit_tokens: 64_000,
            keep_recent_steps: 2,
            prune_tool_result_chars: 3_000,
            max_overflow_retries: 2,
            compactor_model_group: ModelGroup::Flash,
        }
    }
}

/// Result of running deterministic `ToolResultPruner`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PruneReport {
    pub pruned_count: usize,
    pub chars_saved: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
}

/// An atomic, indivisible unit of the ReAct tool conversation:
/// `[assistant(tool_calls), tool(result_1), ..., tool(result_k), optional trailing <system-reminder>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtomicToolStep {
    /// Inclusive start index in `messages`.
    pub start: usize,
    /// Exclusive end index in `messages`.
    pub end: usize,
    pub tool_call_ids: Vec<String>,
}

/// Identify all atomic `[assistant(tool_calls) + matching tool(result)s]` blocks in `messages`
/// starting at `search_from` (typically `frozen_prefix_len` so we never mutate the cache-safe prefix).
pub fn identify_atomic_tool_steps(
    messages: &[ChatTurn],
    search_from: usize,
) -> Vec<AtomicToolStep> {
    let mut steps = Vec::new();
    let mut i = search_from.min(messages.len());
    while i < messages.len() {
        let call_ids = assistant_tool_call_ids(&messages[i]);
        if !call_ids.is_empty() {
            let start = i;
            let expected: HashSet<&str> = call_ids.iter().map(String::as_str).collect();
            let mut j = i + 1;
            while j < messages.len() {
                if let Some(tid) = tool_result_call_id(&messages[j])
                    && (expected.contains(tid) || messages[j].role == "tool")
                {
                    j += 1;
                    continue;
                }
                break;
            }
            // Also absorb an immediately following in-loop `<system-reminder>` user turn belonging
            // to this step so we don't leave orphaned reminders after compaction.
            if j < messages.len() && is_step_system_reminder(&messages[j]) {
                j += 1;
            }
            steps.push(AtomicToolStep {
                start,
                end: j,
                tool_call_ids: call_ids,
            });
            i = j;
        } else {
            i += 1;
        }
    }
    steps
}

fn assistant_tool_call_ids(turn: &ChatTurn) -> Vec<String> {
    if turn.role != "model" && turn.role != "assistant" {
        return Vec::new();
    }
    turn.parts
        .iter()
        .filter_map(|p| match p {
            ContentPart::ToolCall(tc) => Some(tc.id.clone()),
            _ => None,
        })
        .collect()
}

fn tool_result_call_id(turn: &ChatTurn) -> Option<&str> {
    turn.parts.iter().find_map(|p| match p {
        ContentPart::ToolResult(tr) => Some(tr.tool_call_id.as_str()),
        _ => None,
    })
}

fn is_step_system_reminder(turn: &ChatTurn) -> bool {
    if turn.role != "user" || turn.parts.len() != 1 {
        return false;
    }
    matches!(&turn.parts[0], ContentPart::Text(s) if s.trim_start().starts_with("<system-reminder>") && s.trim_end().ends_with("</system-reminder>"))
}

/// Extract any `SpillRef` / spill file path hints from a tool result so pruning never loses them.
fn extract_spill_hint_lines(content: &str) -> Vec<String> {
    let mut hints = Vec::new();
    for line in content.lines() {
        let t = line.trim();
        if (t.contains("spill/")
            || t.contains("完整输出已保存")
            || t.contains("retrieval_hint")
            || t.contains("workspace_read")
            || t.contains("workspace_search"))
            && t.len() <= 300
            && !hints.iter().any(|h: &String| h == t)
        {
            hints.push(t.to_string());
            if hints.len() >= 3 {
                break;
            }
        }
    }
    hints
}

/// First line of defense (zero LLM cost):
/// - Keeps the most recent `keep_recent_steps` atomic tool steps completely untouched.
/// - For earlier steps, any `ToolResult` whose content exceeds `prune_tool_result_chars` is trimmed
///   to head 1,000 chars + tail 1,000 chars while preserving any `SpillRef` retrieval hint.
/// - Never deletes messages, so 100% of `tool_call_id` pairings remain valid.
pub struct ToolResultPruner;

impl ToolResultPruner {
    pub fn prune(
        messages: &mut [ChatTurn],
        frozen_prefix_len: usize,
        keep_recent_steps: usize,
        prune_tool_result_chars: usize,
    ) -> PruneReport {
        let tokens_before = TokenEstimator::estimate_messages_tokens(messages);
        let steps = identify_atomic_tool_steps(messages, frozen_prefix_len);
        if steps.len() <= keep_recent_steps {
            return PruneReport {
                pruned_count: 0,
                chars_saved: 0,
                tokens_before,
                tokens_after: tokens_before,
            };
        }

        let prune_until_step = steps.len().saturating_sub(keep_recent_steps);
        let mut pruned_count = 0usize;
        let mut chars_saved = 0usize;

        for step in &steps[..prune_until_step] {
            for turn in &mut messages[step.start..step.end] {
                for part in &mut turn.parts {
                    if let ContentPart::ToolResult(tr) = part {
                        let orig_chars = tr.content.chars().count();
                        if orig_chars > prune_tool_result_chars {
                            let spill_hints = extract_spill_hint_lines(&tr.content);
                            let head: String = tr.content.chars().take(PRUNE_HEAD_CHARS).collect();
                            let tail: String = tr
                                .content
                                .chars()
                                .rev()
                                .take(PRUNE_TAIL_CHARS)
                                .collect::<String>()
                                .chars()
                                .rev()
                                .collect();
                            let omitted = orig_chars.saturating_sub(PRUNE_HEAD_CHARS + PRUNE_TAIL_CHARS);
                            let spill_note = if spill_hints.is_empty() {
                                String::new()
                            } else {
                                format!("\n[SpillRef 保留]\n{}", spill_hints.join("\n"))
                            };
                            let replacement = format!(
                                "{head}\n\n...[历史工具结果已确定性剪枝：省略 {omitted} 字符，原始共 {orig_chars} 字符]{spill_note}\n\n{tail}"
                            );
                            let new_chars = replacement.chars().count();
                            if new_chars < orig_chars {
                                chars_saved += orig_chars - new_chars;
                                tr.content = replacement;
                                pruned_count += 1;
                            }
                        }
                    }
                }
            }
        }

        let tokens_after = TokenEstimator::estimate_messages_tokens(messages);
        PruneReport {
            pruned_count,
            chars_saved,
            tokens_before,
            tokens_after,
        }
    }
}

/// Result of running `BalancedStepCompactor`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionReport {
    pub compacted: bool,
    pub steps_compacted: usize,
    pub used_llm_summary: bool,
    pub tokens_before: usize,
    pub tokens_after: usize,
}

/// Second line of defense:
/// Splits conversation strictly on `[assistant(tool_calls) + all matching tool(result)s]` atomic
/// step boundaries, preserves the frozen prefix and the most recent `keep_recent_steps` atomic steps,
/// and compacts earlier steps into a single `<system-reminder>` progress summary via `Flash` model
/// (falling back to a deterministic structural digest if the summarizer call fails).
pub struct BalancedStepCompactor;

impl BalancedStepCompactor {
    pub async fn compact(
        messages: &mut Vec<ChatTurn>,
        frozen_prefix_len: usize,
        keep_recent_steps: usize,
        llm: &dyn LlmBackend,
        model_group: ModelGroup,
        stage: &str,
        cancel: CancellationToken,
    ) -> CompactionReport {
        let tokens_before = TokenEstimator::estimate_messages_tokens(messages);
        let prefix_len = frozen_prefix_len.min(messages.len());
        let steps = identify_atomic_tool_steps(messages, prefix_len);
        if steps.len() <= keep_recent_steps {
            return CompactionReport {
                compacted: false,
                steps_compacted: 0,
                used_llm_summary: false,
                tokens_before,
                tokens_after: tokens_before,
            };
        }

        let compact_count = steps.len().saturating_sub(keep_recent_steps);
        let compact_start = steps[0].start;
        let compact_end = steps[compact_count - 1].end;
        let slice_to_compact = &messages[compact_start..compact_end];

        let digest_input = build_compaction_transcript(slice_to_compact);
        let (summary_text, used_llm_summary) =
            match summarize_with_llm(llm, model_group, stage, &digest_input, cancel).await {
                Some(s) if !s.trim().is_empty() => (s, true),
                _ => (deterministic_fallback_summary(slice_to_compact), false),
            };

        let summary_turn = ChatTurn::user(format!(
            "<system-reminder>\n【上下文平衡压缩摘要（已压缩较早的 {compact_count} 个工具执行步骤，保留完整 tool_call/tool_result 配对边界）】\n{}\n</system-reminder>",
            summary_text.trim()
        ));

        let mut rebuilt = Vec::with_capacity(messages.len() - (compact_end - compact_start) + 1);
        rebuilt.extend_from_slice(&messages[..compact_start]);
        rebuilt.push(summary_turn);
        rebuilt.extend_from_slice(&messages[compact_end..]);
        *messages = rebuilt;

        let tokens_after = TokenEstimator::estimate_messages_tokens(messages);
        CompactionReport {
            compacted: true,
            steps_compacted: compact_count,
            used_llm_summary,
            tokens_before,
            tokens_after,
        }
    }
}

/// Verify that every `ToolCall` in `messages` has a matching `ToolResult` and vice versa
/// (100% tool-pairing invariant check).
pub fn verify_tool_pairing_invariant(messages: &[ChatTurn]) -> Result<(), String> {
    let mut call_ids = HashSet::new();
    let mut result_ids = HashSet::new();
    for turn in messages {
        for part in &turn.parts {
            match part {
                ContentPart::ToolCall(tc) => {
                    call_ids.insert(tc.id.clone());
                }
                ContentPart::ToolResult(tr) => {
                    if !call_ids.contains(&tr.tool_call_id) {
                        return Err(format!(
                            "orphaned tool_result without preceding tool_call: {}",
                            tr.tool_call_id
                        ));
                    }
                    result_ids.insert(tr.tool_call_id.clone());
                }
                _ => {}
            }
        }
    }
    for cid in &call_ids {
        if !result_ids.contains(cid) {
            return Err(format!("dangling tool_call without tool_result: {cid}"));
        }
    }
    Ok(())
}

fn build_compaction_transcript(turns: &[ChatTurn]) -> String {
    let mut lines = Vec::new();
    for turn in turns {
        for part in &turn.parts {
            match part {
                ContentPart::Text(t) if !t.trim().is_empty() => {
                    lines.push(format!(
                        "[{}] {}",
                        turn.role,
                        head_tail_truncate(t.trim(), 800, "...")
                    ));
                }
                ContentPart::ToolCall(tc) => {
                    lines.push(format!(
                        "[tool_call] {}({})",
                        tc.name,
                        head_tail_truncate(&tc.arguments_json, 300, "...")
                    ));
                }
                ContentPart::ToolResult(tr) => {
                    let status = if tr.is_error { "error" } else { "ok" };
                    lines.push(format!(
                        "[tool_result:{}:{status}] {}",
                        tr.tool_name,
                        head_tail_truncate(&tr.content, 1_000, "\n...[省略]...\n")
                    ));
                }
                _ => {}
            }
        }
    }
    head_tail_truncate(&lines.join("\n"), 12_000, "\n...[中间步骤已折叠]...\n")
}

async fn summarize_with_llm(
    llm: &dyn LlmBackend,
    model_group: ModelGroup,
    stage: &str,
    transcript: &str,
    cancel: CancellationToken,
) -> Option<String> {
    let turns = vec![
        ChatTurn::system(
            "你是上下文压缩器。请将以下较早的工具调用与观察结果压缩为紧凑、客观的中文进展摘要（≤600字）。\
            必须保留：已查明的关键事实、已修改/校验的文件路径、未解决的报错、Spill 文件路径与下一步待办。禁止编造任何未出现的数据。",
        ),
        ChatTurn::user(transcript.to_string()),
    ];
    let resp = llm
        .make_request(
            &turns,
            &LlmRequestOptions {
                request_type: LlmRequestType::Chat,
                model_group,
                max_tokens: 1024,
                stage: format!("{stage}_compact"),
                suppress_error_details: true,
                cancel,
                ..Default::default()
            },
        )
        .await
        .ok()?;
    Some(resp.data)
}

fn deterministic_fallback_summary(turns: &[ChatTurn]) -> String {
    let mut items = Vec::new();
    for turn in turns {
        for part in &turn.parts {
            if let ContentPart::ToolResult(tr) = part {
                let status = if tr.is_error { "失败" } else { "成功" };
                let snippet: String = tr
                    .content
                    .lines()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" / ")
                    .chars()
                    .take(180)
                    .collect();
                items.push(format!("- `{}` ({status}): {snippet}", tr.tool_name));
            }
        }
    }
    if items.is_empty() {
        "较早步骤已完成并折叠，请依据最近步骤继续推进。".to_string()
    } else {
        items.join("\n")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;

    use an0_llm::{
        LlmResponse, ModelPoolView, ModelTestOutcome, ModelTestTarget, QuickIntentOptions,
        ToolCallBlock, ToolResultBlock,
    };
    use async_trait::async_trait;
    use serde_json::Value;

    use super::*;

    struct MockCompactorLlm;
    #[async_trait]
    impl LlmBackend for MockCompactorLlm {
        async fn make_request(
            &self,
            _turns: &[ChatTurn],
            _opts: &LlmRequestOptions,
        ) -> Result<LlmResponse, LlmError> {
            Ok(LlmResponse {
                data: "已完成前序文件读取与日志排查，定位到配置缺失。".into(),
                model_id: "flash-mock".into(),
                provider_id: "mock".into(),
                finish_reason: Some("stop".into()),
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
                available_draw: Vec::new(),
                supports_gif_output: BTreeMap::new(),
            }
        }
        fn model_group_status_snapshot(&self) -> Value {
            Value::Null
        }
        fn list_model_test_targets(&self) -> Vec<ModelTestTarget> {
            Vec::new()
        }
        async fn test_model(
            &self,
            _: &str,
            _: Option<LlmRequestType>,
            _: Option<&str>,
            _: Option<u64>,
            _: CancellationToken,
            _: bool,
        ) -> ModelTestOutcome {
            unreachable!()
        }
    }

    fn mk_step_turns(step: usize, result_body: String) -> Vec<ChatTurn> {
        let id = format!("call_{step}");
        vec![
            ChatTurn::assistant_with_tool_calls(
                None,
                vec![ToolCallBlock {
                    id: id.clone(),
                    name: "workspace_read".into(),
                    arguments_json: format!(r#"{{"path":"file_{step}.rs"}}"#),
                    provider_extra: None,
                }],
                None,
            ),
            ChatTurn::tool_result(ToolResultBlock {
                tool_call_id: id,
                tool_name: "workspace_read".into(),
                content: result_body,
                is_error: false,
            }),
        ]
    }

    #[test]
    fn token_estimator_accounts_for_cjk_ascii_and_safety_factor() {
        let ascii = TokenEstimator::estimate_text_tokens(&"a".repeat(380));
        let cjk = TokenEstimator::estimate_text_tokens(&"中".repeat(150));
        assert!((110..=125).contains(&ascii), "ascii={ascii}");
        assert!((110..=125).contains(&cjk), "cjk={cjk}");
    }

    #[test]
    fn tool_result_pruner_keeps_recent_two_steps_and_preserves_spill_ref_and_pairing() {
        let mut msgs = vec![ChatTurn::system("static"), ChatTurn::user("go")];
        let frozen = msgs.len();

        let big_body = format!(
            "HEAD_MARKER_{}\n完整输出已保存至 /tmp/spill/u1/s1/out.txt (可用 workspace_read 查阅)\n{}_TAIL_MARKER",
            "x".repeat(4_500),
            "y".repeat(4_500)
        );
        msgs.extend(mk_step_turns(1, big_body.clone()));
        msgs.extend(mk_step_turns(2, big_body.clone()));
        msgs.extend(mk_step_turns(3, big_body.clone()));
        msgs.extend(mk_step_turns(4, big_body.clone()));

        let report = ToolResultPruner::prune(&mut msgs, frozen, 2, 3_000);
        assert_eq!(report.pruned_count, 2);
        assert!(report.chars_saved > 10_000);
        assert!(report.tokens_after < report.tokens_before);
        verify_tool_pairing_invariant(&msgs).unwrap();

        // Step 1 pruned: keeps head, tail, and SpillRef
        let ContentPart::ToolResult(ref tr1) = msgs[frozen + 1].parts[0] else {
            panic!("expected tool result");
        };
        assert!(tr1.content.contains("HEAD_MARKER_"));
        assert!(tr1.content.contains("_TAIL_MARKER"));
        assert!(tr1.content.contains("/tmp/spill/u1/s1/out.txt"));
        assert!(tr1.content.contains("历史工具结果已确定性剪枝"));

        // Step 3 & Step 4 untouched
        let ContentPart::ToolResult(ref tr3) = msgs[frozen + 5].parts[0] else {
            panic!("expected tool result");
        };
        assert_eq!(tr3.content, big_body);
        let ContentPart::ToolResult(ref tr4) = msgs[frozen + 7].parts[0] else {
            panic!("expected tool result");
        };
        assert_eq!(tr4.content, big_body);
    }

    #[tokio::test]
    async fn balanced_step_compactor_preserves_atomic_tool_pairing_and_prefix() {
        let mut msgs = vec![ChatTurn::system("static"), ChatTurn::user("go")];
        let frozen = msgs.len();
        for s in 1..=4 {
            msgs.extend(mk_step_turns(s, format!("result_body_{s}_{}", "z".repeat(1200))));
        }

        let llm = MockCompactorLlm;
        let report = BalancedStepCompactor::compact(
            &mut msgs,
            frozen,
            2,
            &llm,
            ModelGroup::Flash,
            "test",
            CancellationToken::new(),
        )
        .await;

        assert!(report.compacted);
        assert_eq!(report.steps_compacted, 2);
        assert!(report.used_llm_summary);
        assert!(report.tokens_after < report.tokens_before);
        verify_tool_pairing_invariant(&msgs).unwrap();

        // Frozen prefix untouched
        assert_eq!(msgs[0].role, "system");
        assert_eq!(msgs[1].role, "user");
        // Summary reminder inserted at index `frozen`
        assert!(is_step_system_reminder(&msgs[frozen]));
        // Recent 2 steps preserved (4 turns)
        assert_eq!(msgs.len(), frozen + 1 + 4);
    }

    #[test]
    fn overflow_detector_matches_standard_and_chinese_messages() {
        assert!(is_context_overflow_error(&LlmError::RequestFailed(
            "HTTP 400: context_length_exceeded: maximum context length is 128000".into()
        )));
        assert!(is_context_overflow_error(&LlmError::RequestFailed(
            "上下文长度超限，请缩短输入".into()
        )));
        assert!(!is_context_overflow_error(&LlmError::RequestFailed(
            "HTTP 503: service unavailable".into()
        )));
    }
}
