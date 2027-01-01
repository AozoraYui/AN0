use std::sync::Arc;
use std::time::Duration;

use an0_config::{ConfigStore, ModelGroup, expand_prompt};
use an0_llm::{ChatTurn, ContentPart, LlmBackend, LlmRequestOptions, LlmRequestType};
use an0_observability::run_with_log_context;
use an0_storage::{
    An0Db, EventCategory, EventSeverity, HistoryTurnRow, NewSystemEvent, SystemEventBus,
    beijing_today_str,
};
use serde_json::json;
use an0_tools::{is_ai_error_response, update_user_profile_from_summary};
use an0_vector::{
    VectorMemoryEngine, build_checkpoint_row_vector_docs, build_summary_row_vector_docs,
};
use chrono::{Datelike, Timelike, Utc};
use chrono_tz::Asia::Shanghai;
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

pub const AUTO_SUMMARY_TURN_THRESHOLD: i64 = 16;
pub const AUTO_SUMMARY_COUNTER_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const FULL_CHECKPOINT_CHUNK_SIZE: usize = 128;
pub const SUMMARY_MAX_LENGTH: usize = 800;
pub const INCREMENTAL_SUMMARY_MAX_TOKENS: u32 = 65_536;
pub const CHECKPOINT_MAX_TOKENS: u32 = 4096;
pub const FALLBACK_DAILY_SUMMARY_MAX_CHARS: usize = 1500;
pub const FALLBACK_CHUNK_MAX_CHARS: usize = 2000;

const SPEAKER_ATTRIBUTION_RULE: &str = "【说话人归属规则】以下对话记录中标注了每条消息的发言者；只有明确归属目标用户本人的发言才可计入该用户的偏好与事实，不要把 AI 或其他人的话当作用户事实。";

fn extract_turn_text(row: &HistoryTurnRow) -> String {
    row.parts
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

pub fn build_history_text_for_summary(
    rows: &[HistoryTurnRow],
    ai_name: &str,
    default_user_id: &str,
) -> String {
    let mut lines = Vec::new();
    for row in rows {
        if row.meta.get("draw_only").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let text = extract_turn_text(row);
        if text.is_empty() {
            continue;
        }
        let speaker = if row.role == "model" {
            ai_name.to_string()
        } else {
            let nick = row
                .meta
                .get("nickname")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let uid = row
                .meta
                .get("user_id")
                .and_then(Value::as_str)
                .unwrap_or(default_user_id)
                .trim();
            if nick.is_empty() {
                format!("用户({uid})")
            } else {
                format!("{nick}({uid})")
            }
        };
        lines.push(format!("[{}] {speaker}: {text}", row.created_at));
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("{SPEAKER_ATTRIBUTION_RULE}\n{}\n", lines.join("\n"))
    }
}

fn beijing_now_display() -> String {
    Utc::now()
        .with_timezone(&Shanghai)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// Create a daily incremental summary for `user_id` on `date_str`, persist to `summary_cache`,
/// update `user_profiles`, index into `VectorMemoryEngine`, and reset `auto_summary_counters`.
#[allow(clippy::too_many_arguments)]
pub async fn create_incremental_checkpoint(
    db: &An0Db,
    llm: &dyn LlmBackend,
    vector: Option<&VectorMemoryEngine>,
    config_store: &ConfigStore,
    user_id: &str,
    date_str: &str,
    model_group: ModelGroup,
    cancel: CancellationToken,
) -> Result<bool, String> {
    let today_rows = db
        .get_conversation_history_by_date(user_id, date_str)
        .await
        .map_err(|e| format!("读取当日对话失败: {e}"))?;
    if today_rows.is_empty() {
        return Ok(false);
    }

    let cfg = config_store.get();
    let today_content = build_history_text_for_summary(&today_rows, &cfg.ai_name, user_id);
    if today_content.trim().is_empty() {
        return Ok(false);
    }

    let full_cp = match db.get_full_checkpoint_by_date(user_id, date_str).await {
        Ok(Some(cp)) => Some(cp),
        _ => db.get_latest_checkpoint(user_id, Some("full")).await.ok().flatten(),
    };

    let now_str = beijing_now_display();
    let summary_prompt = if let Some((ref cp_date, ref cp_content)) = full_cp {
        let tpl = "你是一位专业的档案管理员。现在是【{current_time}】。\n请将以下这段发生在【{date}】的对话概括为一个简短的摘要（{summary_max_length}字以内）。\n重点记录：用户做了什么、讨论了什么话题、用户的情绪或重要偏好。\n直接输出摘要内容，不要加\"好的\"等客套话。请使用纯文本，严禁使用 Markdown 格式。\n\n以下是之前的核心记忆存档，供你参考上下文（不需要重复总结这些内容）：\n=== 【核心记忆存档 (截止于 {checkpoint_date})】 ===";
        let max_len = SUMMARY_MAX_LENGTH.to_string();
        let expanded = expand_prompt(
            tpl,
            &[
                ("current_time", now_str.as_str()),
                ("date", date_str),
                ("summary_max_length", max_len.as_str()),
                ("checkpoint_date", cp_date.as_str()),
            ],
        );
        format!("{expanded}\n{cp_content}\n\n今天的对话内容：\n{today_content}")
    } else {
        let tpl = "你是一位专业的档案管理员。现在是【{current_time}】。\n请将以下这段发生在【{date}】的对话概括为一个简短的摘要（{summary_max_length}字以内）。\n重点记录：用户做了什么、讨论了什么话题、用户的情绪或重要偏好。\n直接输出摘要内容，不要加\"好的\"等客套话。请使用纯文本，严禁使用 Markdown 格式。\n\n对话内容：";
        let max_len = SUMMARY_MAX_LENGTH.to_string();
        let expanded = expand_prompt(
            tpl,
            &[
                ("current_time", now_str.as_str()),
                ("date", date_str),
                ("summary_max_length", max_len.as_str()),
            ],
        );
        format!("{expanded}\n{today_content}")
    };

    let opts = LlmRequestOptions {
        request_type: LlmRequestType::Chat,
        model_group,
        max_tokens: INCREMENTAL_SUMMARY_MAX_TOKENS,
        stage: "incremental_summary".into(),
        cancel: cancel.clone(),
        ..Default::default()
    };
    let turns = vec![ChatTurn {
        role: "user".into(),
        parts: vec![ContentPart::Text(summary_prompt)],
        reasoning_content: None
    }];
    let summary_text = match llm.make_request(&turns, &opts).await {
        Ok(resp) if !is_ai_error_response(&resp.data) => resp.data.trim().to_string(),
        Ok(_) | Err(_) => {
            let head: String = today_content
                .chars()
                .take(FALLBACK_DAILY_SUMMARY_MAX_CHARS)
                .collect();
            format!("【{date_str} 原始片段】: {head}...")
        }
    };

    let base_date = full_cp.as_ref().map(|(d, _)| d.as_str());
    db.save_summary_cache(user_id, &summary_text, date_str, base_date)
        .await
        .map_err(|e| format!("保存增量摘要失败: {e}"))?;

    if let Some(vec_eng) = vector
        && vec_eng.is_enabled()
        && let Ok(Some(row)) = db.get_latest_summary_cache(user_id).await
    {
        let docs = build_summary_row_vector_docs(&row);
        if let Err(err) = vec_eng.index_documents(&docs, None).await {
            warn!(user_id, error = %err, "failed to vector-index incremental summary");
        }
    }

    let _ = update_user_profile_from_summary(
        db,
        llm,
        vector,
        user_id,
        &summary_text,
        "incremental",
        Some(date_str),
        model_group,
        cfg.models.features.user_profile_max_chars,
        cfg.models.features.user_profile_output_max_tokens,
        None,
        "summary_profile_update",
        cancel,
    )
    .await;

    let now_ms = Utc::now().timestamp_millis();
    let _ = db
        .reset_auto_summary_counter(user_id, AUTO_SUMMARY_COUNTER_TTL_MS, now_ms)
        .await;
    info!(user_id, date = date_str, "incremental checkpoint saved");
    Ok(true)
}

/// Create a full memory checkpoint (single-chunk if <= 128 turns; 128-turn chunked recursive merge if > 128 turns),
/// persist to `memory_checkpoints`, update `user_profiles`, and index into `VectorMemoryEngine`.
pub async fn create_full_checkpoint(
    db: &An0Db,
    llm: &dyn LlmBackend,
    vector: Option<&VectorMemoryEngine>,
    config_store: &ConfigStore,
    user_id: &str,
    date_str: &str,
    cancel: CancellationToken,
) -> Result<bool, String> {
    let all_rows = db
        .get_conversation_history(user_id)
        .await
        .map_err(|e| format!("读取全量历史失败: {e}"))?;
    if all_rows.is_empty() {
        return Ok(false);
    }

    let cfg = config_store.get();
    let now_str = beijing_now_display();
    let full_summary = if all_rows.len() <= FULL_CHECKPOINT_CHUNK_SIZE {
        let history_text = build_history_text_for_summary(&all_rows, &cfg.ai_name, user_id);
        if history_text.trim().is_empty() {
            return Ok(false);
        }
        let prompt = format!(
            "你是一位专业的传记作家和档案管理员。现在是【{now_str}】。\n请将以下这些原始对话整合成一份完整的、精炼的核心记忆存档。\n要求：\n1. 保留所有重要的用户信息（性格、偏好、技术能力、重要经历等）\n2. 按主题分类整理\n3. 去除重复内容，保留核心内容\n4. 直接输出整合后的记忆存档，严禁使用 Markdown 格式，请使用纯文本\n\n原始对话记录：\n{history_text}"
        );
        let opts = LlmRequestOptions {
            request_type: LlmRequestType::Chat,
            model_group: ModelGroup::Flash,
            max_tokens: CHECKPOINT_MAX_TOKENS,
            stage: "full_summary_single".into(),
            cancel: cancel.clone(),
            ..Default::default()
        };
        let turns = vec![ChatTurn {
            role: "user".into(),
            parts: vec![ContentPart::Text(prompt)],
            reasoning_content: None
        }];
        match llm.make_request(&turns, &opts).await {
            Ok(resp) if !is_ai_error_response(&resp.data) => resp.data.trim().to_string(),
            _ => history_text.chars().take(FALLBACK_CHUNK_MAX_CHARS).collect(),
        }
    } else {
        let chunks: Vec<&[HistoryTurnRow]> = all_rows.chunks(FULL_CHECKPOINT_CHUNK_SIZE).collect();
        let total_chunks = chunks.len();
        let mut chunk_summaries = Vec::with_capacity(total_chunks);
        for (i, chunk) in chunks.into_iter().enumerate() {
            let chunk_text = build_history_text_for_summary(chunk, &cfg.ai_name, user_id);
            if chunk_text.trim().is_empty() {
                continue;
            }
            let prompt = format!(
                "请将以下这段对话记录概括为一个详细的摘要（这是第 {}/{} 段）。\n重点记录：用户做了什么、讨论了什么话题、用户的情绪或重要偏好、重要的个人信息。\n直接输出摘要内容，不要加客套话，严禁使用 Markdown 格式，请使用纯文本。\n\n对话记录：\n{chunk_text}",
                i + 1,
                total_chunks
            );
            let opts = LlmRequestOptions {
                request_type: LlmRequestType::Chat,
                model_group: ModelGroup::Flash,
                max_tokens: CHECKPOINT_MAX_TOKENS,
                stage: format!("full_summary_chunk_{}", i + 1),
                cancel: cancel.clone(),
                ..Default::default()
            };
            let turns = vec![ChatTurn {
                role: "user".into(),
                parts: vec![ContentPart::Text(prompt)],
                reasoning_content: None
            }];
            match llm.make_request(&turns, &opts).await {
                Ok(resp) if !is_ai_error_response(&resp.data) => {
                    chunk_summaries.push(resp.data.trim().to_string());
                }
                _ => {
                    chunk_summaries.push(
                        chunk_text
                            .chars()
                            .take(FALLBACK_CHUNK_MAX_CHARS)
                            .collect(),
                    );
                }
            }
        }
        if chunk_summaries.is_empty() {
            return Ok(false);
        }
        let merged_input = chunk_summaries
            .iter()
            .enumerate()
            .map(|(i, s)| format!("=== 第{}段 ===\n{s}", i + 1))
            .collect::<Vec<_>>()
            .join("\n\n");
        let merge_prompt = format!(
            "请将以下 {} 个分段的对话摘要整合成一份完整的、精炼的核心记忆存档。\n要求：\n1. 保留所有重要的用户信息（性格、偏好、技术能力、重要经历等）\n2. 按主题分类整理\n3. 去除重复内容，保留核心内容\n4. 直接输出整合后的记忆存档，严禁使用 Markdown 格式，请使用纯文本\n{SPEAKER_ATTRIBUTION_RULE}\n\n以下是各分段摘要：\n{merged_input}",
            chunk_summaries.len()
        );
        let opts = LlmRequestOptions {
            request_type: LlmRequestType::Chat,
            model_group: ModelGroup::Flash,
            max_tokens: CHECKPOINT_MAX_TOKENS,
            stage: "full_summary_merge".into(),
            cancel: cancel.clone(),
            ..Default::default()
        };
        let turns = vec![ChatTurn {
            role: "user".into(),
            parts: vec![ContentPart::Text(merge_prompt)],
            reasoning_content: None
        }];
        match llm.make_request(&turns, &opts).await {
            Ok(resp) if !is_ai_error_response(&resp.data) => resp.data.trim().to_string(),
            _ => chunk_summaries.join("\n\n"),
        }
    };

    db.save_checkpoint(user_id, &full_summary, date_str, 0, "full")
        .await
        .map_err(|e| format!("保存全量锚点失败: {e}"))?;

    if let Some(vec_eng) = vector
        && vec_eng.is_enabled()
        && let Ok(rows) = db.get_vector_checkpoint_rows_after(0, 500).await
        && let Some(row) = rows
            .into_iter()
            .rev()
            .find(|r| r.user_id == user_id && r.date_str == date_str && r.checkpoint_type == "full")
    {
        let docs = build_checkpoint_row_vector_docs(&row);
        if let Err(err) = vec_eng.index_documents(&docs, None).await {
            warn!(user_id, error = %err, "failed to vector-index full checkpoint");
        }
    }

    let _ = update_user_profile_from_summary(
        db,
        llm,
        vector,
        user_id,
        &full_summary,
        "full",
        Some(date_str),
        ModelGroup::Flash,
        cfg.models.features.user_profile_max_chars,
        cfg.models.features.user_profile_output_max_tokens,
        None,
        "summary_profile_update",
        cancel,
    )
    .await;

    info!(
        user_id,
        date = date_str,
        turns = all_rows.len(),
        "full checkpoint saved"
    );
    Ok(true)
}

/// Increment `auto_summary_counters`; once the counter reaches 16 turns, trigger an incremental summary.
pub async fn maybe_run_auto_summary(
    db: &An0Db,
    llm: &dyn LlmBackend,
    vector: Option<&VectorMemoryEngine>,
    config_store: &ConfigStore,
    user_id: &str,
    cancel: CancellationToken,
) -> bool {
    let now_ms = Utc::now().timestamp_millis();
    let count = match db
        .advance_auto_summary_counter(user_id, 1, AUTO_SUMMARY_COUNTER_TTL_MS, now_ms)
        .await
    {
        Ok(c) => c,
        Err(err) => {
            warn!(user_id, error = %err, "failed to advance auto summary counter");
            return false;
        }
    };
    if count < AUTO_SUMMARY_TURN_THRESHOLD {
        return false;
    }
    let today = beijing_today_str();
    match create_incremental_checkpoint(
        db,
        llm,
        vector,
        config_store,
        user_id,
        &today,
        ModelGroup::Flash,
        cancel,
    )
    .await
    {
        Ok(ran) => ran,
        Err(err) => {
            warn!(user_id, error = %err, "auto summary incremental checkpoint failed");
            false
        }
    }
}

/// Background Beijing-time (`Asia/Shanghai`) scheduler:
/// - Daily at `23:50`: incremental summary (`summary_cache` + `user_profiles`)
/// - Monthly on 1st at `02:00`: 128-turn chunked full checkpoint (`memory_checkpoints` + `user_profiles`)
pub struct SummaryScheduler {
    cancel: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl SummaryScheduler {
    pub fn start(
        db: Arc<An0Db>,
        llm: Arc<dyn LlmBackend>,
        vector: Option<Arc<VectorMemoryEngine>>,
        config_store: Arc<ConfigStore>,
    ) -> Self {
        Self::start_with_events(db, llm, vector, config_store, None)
    }

    pub fn start_with_events(
        db: Arc<An0Db>,
        llm: Arc<dyn LlmBackend>,
        vector: Option<Arc<VectorMemoryEngine>>,
        config_store: Arc<ConfigStore>,
        event_bus: Option<Arc<SystemEventBus>>,
    ) -> Self {
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let handle = tokio::spawn(async move {
            let mut last_daily_date = String::new();
            let mut last_monthly_date = String::new();
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            info!("定时总结调度器已启动 (Asia/Shanghai): 每日 23:50 增量锚点, 每月 1 日 02:00 全量锚点");

            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = interval.tick() => {
                        let now_bj = Utc::now().with_timezone(&Shanghai);
                        let today = now_bj.format("%Y-%m-%d").to_string();
                        let hour = now_bj.hour();
                        let minute = now_bj.minute();
                        let day = now_bj.day();

                        if hour == 23 && minute == 50 && last_daily_date != today {
                            last_daily_date = today.clone();
                            let db_c = Arc::clone(&db);
                            let llm_c = Arc::clone(&llm);
                            let vec_c = vector.clone();
                            let cfg_c = Arc::clone(&config_store);
                            let bus_c = event_bus.clone();
                            let stop_c = stop.clone();
                            let d = today.clone();
                            tokio::spawn(run_with_log_context(None, async move {
                                run_daily_incremental_all(&db_c, llm_c.as_ref(), vec_c.as_deref(), &cfg_c, bus_c.as_deref(), &d, stop_c).await;
                            }));
                        }

                        if day == 1 && hour == 2 && minute == 0 && last_monthly_date != today {
                            last_monthly_date = today.clone();
                            let db_c = Arc::clone(&db);
                            let llm_c = Arc::clone(&llm);
                            let vec_c = vector.clone();
                            let cfg_c = Arc::clone(&config_store);
                            let bus_c = event_bus.clone();
                            let stop_c = stop.clone();
                            let d = today.clone();
                            tokio::spawn(run_with_log_context(None, async move {
                                run_monthly_full_all(&db_c, llm_c.as_ref(), vec_c.as_deref(), &cfg_c, bus_c.as_deref(), &d, stop_c).await;
                            }));
                        }
                    }
                }
            }
            info!("定时总结调度器已停止");
        });

        Self {
            cancel,
            handle: Some(handle),
        }
    }

    pub async fn stop(mut self) {
        self.cancel.cancel();
        if let Some(h) = self.handle.take() {
            let _ = h.await;
        }
    }
}

pub async fn run_daily_incremental_all(
    db: &An0Db,
    llm: &dyn LlmBackend,
    vector: Option<&VectorMemoryEngine>,
    config_store: &ConfigStore,
    event_bus: Option<&SystemEventBus>,
    today: &str,
    cancel: CancellationToken,
) {
    let user_ids = match db.get_all_user_ids().await {
        Ok(ids) => ids,
        Err(err) => {
            error!(error = %err, "failed to list users for daily incremental summary");
            if let Some(bus) = event_bus {
                bus.emit(
                    NewSystemEvent::new(
                        EventCategory::Scheduler,
                        EventSeverity::Error,
                        "scheduler",
                        format!("每日增量总结拉取用户列表失败: {err}"),
                    )
                    .with_dedup_key("scheduler:daily:list_users"),
                );
            }
            return;
        }
    };
    let mut ok_count = 0usize;
    let mut fail_count = 0usize;
    for uid in user_ids {
        if cancel.is_cancelled() {
            break;
        }
        match create_incremental_checkpoint(
            db,
            llm,
            vector,
            config_store,
            &uid,
            today,
            ModelGroup::Flash,
            cancel.clone(),
        )
        .await
        {
            Ok(true) => ok_count += 1,
            Ok(false) => {}
            Err(err) => {
                fail_count += 1;
                error!(user_id = %uid, error = %err, "daily incremental checkpoint failed");
                if let Some(bus) = event_bus {
                    bus.emit(
                        NewSystemEvent::new(
                            EventCategory::Scheduler,
                            EventSeverity::Error,
                            "scheduler",
                            format!("每日增量总结失败 (user={uid}, date={today}): {err}"),
                        )
                        .with_dedup_key(format!("scheduler:daily:fail:{today}:{uid}"))
                        .with_payload(json!({ "user_id": uid, "date": today, "error": err })),
                    );
                }
            }
        }
    }
    if let Some(bus) = event_bus
        && (ok_count > 0 || fail_count > 0)
    {
        let sev = if fail_count > 0 { EventSeverity::Warn } else { EventSeverity::Info };
        bus.emit(
            NewSystemEvent::new(
                EventCategory::Scheduler,
                sev,
                "scheduler",
                format!("每日增量总结完成 ({today}): 成功 {ok_count}，失败 {fail_count}"),
            )
            .with_payload(json!({ "date": today, "ok": ok_count, "failed": fail_count })),
        );
    }
}

pub async fn run_monthly_full_all(
    db: &An0Db,
    llm: &dyn LlmBackend,
    vector: Option<&VectorMemoryEngine>,
    config_store: &ConfigStore,
    event_bus: Option<&SystemEventBus>,
    today: &str,
    cancel: CancellationToken,
) {
    let user_ids = match db.get_all_user_ids().await {
        Ok(ids) => ids,
        Err(err) => {
            error!(error = %err, "failed to list users for monthly full checkpoint");
            if let Some(bus) = event_bus {
                bus.emit(
                    NewSystemEvent::new(
                        EventCategory::Scheduler,
                        EventSeverity::Error,
                        "scheduler",
                        format!("月度全量总结拉取用户列表失败: {err}"),
                    )
                    .with_dedup_key("scheduler:monthly:list_users"),
                );
            }
            return;
        }
    };
    let mut ok_count = 0usize;
    let mut fail_count = 0usize;
    for uid in user_ids {
        if cancel.is_cancelled() {
            break;
        }
        match create_full_checkpoint(db, llm, vector, config_store, &uid, today, cancel.clone())
            .await
        {
            Ok(true) => ok_count += 1,
            Ok(false) => {}
            Err(err) => {
                fail_count += 1;
                error!(user_id = %uid, error = %err, "monthly full checkpoint failed");
                if let Some(bus) = event_bus {
                    bus.emit(
                        NewSystemEvent::new(
                            EventCategory::Scheduler,
                            EventSeverity::Error,
                            "scheduler",
                            format!("月度全量总结失败 (user={uid}, date={today}): {err}"),
                        )
                        .with_dedup_key(format!("scheduler:monthly:fail:{today}:{uid}"))
                        .with_payload(json!({ "user_id": uid, "date": today, "error": err })),
                    );
                }
            }
        }
    }
    if let Some(bus) = event_bus
        && (ok_count > 0 || fail_count > 0)
    {
        let sev = if fail_count > 0 { EventSeverity::Warn } else { EventSeverity::Info };
        bus.emit(
            NewSystemEvent::new(
                EventCategory::Scheduler,
                sev,
                "scheduler",
                format!("月度全量总结完成 ({today}): 成功 {ok_count}，失败 {fail_count}"),
            )
            .with_payload(json!({ "date": today, "ok": ok_count, "failed": fail_count })),
        );
    }
}
