use an0_storage::{EventCategory, EventQuery, EventSeverity};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use chrono_tz::Asia::Shanghai;
use serde_json::{Value, json};

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult};

pub struct SystemEventsQueryTool;

fn format_beijing_ts(ts_ms: i64) -> String {
    Shanghai
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| ts_ms.to_string())
}

#[async_trait]
impl Tool for SystemEventsQueryTool {
    fn name(&self) -> &'static str {
        "system_events_query"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn description(&self) -> &'static str {
        "只读查询服务端结构化系统事件与运维审计记录（登录审计、模型容灾/冷却、子系统报错、定时总结与主机告警），并支持统计汇总。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "system_events_query",
                "description": "只读查询 AN0 服务端结构化系统事件（events.db），涵盖登录审计(auth)、安全拦截(security)、模型容灾与冷却(llm_failover)、运行报错(runtime_error)、向量库(vector)、定时总结(scheduler)、渠道插件(channel)、系统状态(system)。回答谁登录过、哪个模型挂了/冷却了、服务器最近有没有报错时优先使用本工具。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "since_minutes": {
                            "type": "integer",
                            "description": "查询最近多少分钟内的事件（默认 1440 即 24 小时，最大 43200 即 30 天；传 0 表示不限时间）。"
                        },
                        "category": {
                            "type": "string",
                            "enum": ["auth", "llm_failover", "runtime_error", "vector", "scheduler", "channel", "security", "system"],
                            "description": "按事件类别精确过滤（可选）。"
                        },
                        "severity": {
                            "type": "string",
                            "enum": ["info", "warn", "error", "critical"],
                            "description": "按事件级别精确过滤（可选）。"
                        },
                        "min_severity": {
                            "type": "string",
                            "enum": ["info", "warn", "error", "critical"],
                            "description": "按最低事件级别过滤（例如传 warn 返回 warn/error/critical，可选）。"
                        },
                        "unacked_only": {
                            "type": "boolean",
                            "description": "是否仅返回尚未确认（未读）的事件（默认 false）。"
                        },
                        "keyword": {
                            "type": "string",
                            "description": "按摘要、来源或载荷关键词模糊筛选（可选）。"
                        },
                        "limit": {
                            "type": "integer",
                            "description": "最多返回多少条明细（默认 30，最大 100）。"
                        },
                        "include_stats": {
                            "type": "boolean",
                            "description": "是否附带时间窗口内的分类与级别统计汇总（默认 true）。"
                        }
                    }
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let Some(ref bus) = ctx.event_bus else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "status": "failed",
                "error": "当前实例未启用系统事件总线（events.db）",
                "summary": "当前实例未启用系统事件总线，无法查询系统事件。",
            })));
        };

        let since_minutes = args
            .get("since_minutes")
            .and_then(Value::as_i64)
            .unwrap_or(1440)
            .clamp(0, 43_200);
        let since_ms = if since_minutes > 0 {
            Some(Utc::now().timestamp_millis().saturating_sub(since_minutes * 60 * 1000))
        } else {
            None
        };

        let category = match args.get("category").and_then(Value::as_str).map(str::trim) {
            Some("") | None => None,
            Some(raw) => match EventCategory::parse(raw) {
                Some(c) => Some(c),
                None => {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "status": "failed",
                        "error": format!("不支持的 category: {raw}"),
                        "summary": format!("不支持的事件类别 {raw}。"),
                    })));
                }
            },
        };
        let severity = match args.get("severity").and_then(Value::as_str).map(str::trim) {
            Some("") | None => None,
            Some(raw) => match EventSeverity::parse(raw) {
                Some(s) => Some(s),
                None => {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "status": "failed",
                        "error": format!("不支持的 severity: {raw}"),
                        "summary": format!("不支持的事件级别 {raw}。"),
                    })));
                }
            },
        };
        let min_severity = match args.get("min_severity").and_then(Value::as_str).map(str::trim) {
            Some("") | None => None,
            Some(raw) => EventSeverity::parse(raw),
        };
        let unacked_only = args
            .get("unacked_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let keyword = args
            .get("keyword")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(1, 100) as usize;
        let include_stats = args
            .get("include_stats")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let query = EventQuery {
            since_ms,
            category,
            severity,
            min_severity,
            unacked_only,
            keyword: keyword.clone(),
            limit,
        };
        let bus_clone = std::sync::Arc::clone(bus);
        let (rows, stats) = tokio::task::spawn_blocking(move || {
            let rows = bus_clone.query(&query)?;
            let stats = if include_stats {
                Some(bus_clone.stats(query.since_ms)?)
            } else {
                None
            };
            Ok::<_, an0_storage::EventStoreError>((rows, stats))
        })
        .await
        .map_err(|e| ToolError::Failed(format!("system_events_query join error: {e}")))?
        .map_err(|e| ToolError::Failed(format!("读取系统事件库失败: {e}")))?;

        let items: Vec<Value> = rows
            .iter()
            .map(|r| {
                let payload_parsed = r
                    .payload_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                json!({
                    "id": r.id,
                    "first_seen": format_beijing_ts(r.ts_ms),
                    "last_seen": format_beijing_ts(r.last_ts_ms),
                    "category": r.category,
                    "severity": r.severity,
                    "source": r.source,
                    "count": r.count,
                    "summary": r.summary,
                    "acked": r.acked_at_ms.is_some(),
                    "acked_by": r.acked_by,
                    "payload": payload_parsed,
                })
            })
            .collect();

        let summary = if items.is_empty() {
            format!("在最近 {since_minutes} 分钟内未查询到符合条件的系统事件。")
        } else {
            let alert_note = stats
                .as_ref()
                .map(|s| format!("（窗口内共 {} 条，未读告警 {} 条）", s.total, s.unacked_alert_count))
                .unwrap_or_default();
            format!("查询到 {} 条系统事件{alert_note}。", items.len())
        };

        let payload_val = json!({
            "ok": true,
            "status": "success_verified",
            "verified": true,
            "changed": false,
            "summary": summary,
            "facts": {
                "window_minutes": since_minutes,
                "returned": items.len(),
                "stats": stats,
                "events": items,
            }
        });
        let raw_pretty = serde_json::to_string_pretty(&payload_val).unwrap_or_default();
        let spill_budget = ctx.config.get().models.features.agent_spill_inline_chars;
        let spill_out = ctx.effective_spill_store().spill_if_oversized(
            &ctx.user_id,
            &ctx.spill_scope_key(),
            "system_events_query",
            &raw_pretty,
            spill_budget,
        );
        let mut final_val = payload_val;
        if let Some(obj) = final_val.as_object_mut() {
            obj.insert("_formatted".into(), Value::String(spill_out.inline_text));
            if let Some(sp) = spill_out.spilled {
                obj.insert("next_hints".into(), json!([sp.retrieval_hint]));
                obj.insert("spill".into(), serde_json::to_value(sp).unwrap_or(Value::Null));
            }
        }
        Ok(ToolRawResult::Json(final_val))
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn format_result(&self, raw: &ToolRawResult) -> String {
        let v = raw.as_value();
        if let Some(fmt) = v.get("_formatted").and_then(Value::as_str) {
            return fmt.to_string();
        }
        serde_json::to_string_pretty(&v).unwrap_or_default()
    }
}
