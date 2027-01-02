//! Stage D.3 / Phase V3-1: Generic Host Schedule Tools (`schedule_create`, `schedule_list`,
//! `schedule_edit`, `schedule_delete`) and authoritative 6-rule time calculator.
//!
//! Supported rule kinds:
//! - `after`: one-shot relative delay (e.g. `"30m"`, `"2h"`, `"90s"`)
//! - `at`: one-shot timestamp (RFC3339 or `"YYYY-MM-DD HH:MM"` in rule timezone)
//! - `every`: fixed interval (`>= 60s`, e.g. `"15m"`, `"1h"`, `"300s"`)
//! - `daily`: daily `"HH:MM"`
//! - `weekly`: `"Mon HH:MM"` / `"1 HH:MM"` (Mon=1..Sun=7 or Sun=0)
//! - `cron`: standard 5-field cron (`min hour dom month dow`) in explicit timezone (default `Asia/Shanghai`)

use an0_storage::{NewScheduledTask, ScheduledTaskRow};
use async_trait::async_trait;
use chrono::{
    DateTime, Datelike, FixedOffset, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc, Weekday,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult, ToolRisk};

pub const MIN_SCHEDULE_INTERVAL_SECS: i64 = 60;
pub const DEFAULT_SCHEDULE_TZ: &str = "Asia/Shanghai";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleRuleKind {
    After,
    At,
    Every,
    Daily,
    Weekly,
    Cron,
}

impl ScheduleRuleKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "after" => Some(Self::After),
            "at" => Some(Self::At),
            "every" => Some(Self::Every),
            "daily" => Some(Self::Daily),
            "weekly" => Some(Self::Weekly),
            "cron" => Some(Self::Cron),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::After => "after",
            Self::At => "at",
            Self::Every => "every",
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Cron => "cron",
        }
    }

    pub fn is_one_shot(self) -> bool {
        matches!(self, Self::After | Self::At)
    }
}

const UTC_OFFSET: FixedOffset = match FixedOffset::east_opt(0) {
    Some(v) => v,
    None => unreachable!(),
};
const CST_OFFSET: FixedOffset = match FixedOffset::east_opt(8 * 3600) {
    Some(v) => v,
    None => unreachable!(),
};
const JST_OFFSET: FixedOffset = match FixedOffset::east_opt(9 * 3600) {
    Some(v) => v,
    None => unreachable!(),
};

/// Resolve timezone name to a `FixedOffset` (defaults to `Asia/Shanghai` = UTC+8).
pub fn resolve_tz_offset(tz: &str) -> FixedOffset {
    let t = tz.trim();
    if t.eq_ignore_ascii_case("utc") || t == "Z" || t == "+00:00" {
        return UTC_OFFSET;
    }
    if t.eq_ignore_ascii_case("asia/tokyo") || t == "+09:00" {
        return JST_OFFSET;
    }
    if let Some(rest) = t.strip_prefix('+').or_else(|| t.strip_prefix('-')) {
        let sign = if t.starts_with('-') { -1 } else { 1 };
        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() == 2
            && let (Ok(h), Ok(m)) = (parts[0].parse::<i32>(), parts[1].parse::<i32>())
            && (0..=14).contains(&h)
            && (0..60).contains(&m)
            && let Some(off) = FixedOffset::east_opt(sign * (h * 3600 + m * 60))
        {
            return off;
        }
    }
    // Default Asia/Shanghai (UTC+8)
    CST_OFFSET
}

/// Format epoch milliseconds in the given timezone string.
pub fn format_epoch_ms_in_tz(ts_ms: i64, tz: &str) -> String {
    let offset = resolve_tz_offset(tz);
    DateTime::<Utc>::from_timestamp_millis(ts_ms)
        .map(|dt| {
            dt.with_timezone(&offset)
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string()
        })
        .unwrap_or_else(|| ts_ms.to_string())
}

/// Parse duration expressions like `"90s"`, `"15m"`, `"2h"`, `"1d"`.
pub fn parse_duration_secs(expr: &str) -> Result<i64, String> {
    let s = expr.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("空的时间间隔表达式".to_string());
    }
    let (num_str, mult) = if let Some(v) = s.strip_suffix('s') {
        (v, 1_i64)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, 60_i64)
    } else if let Some(v) = s.strip_suffix('h') {
        (v, 3600_i64)
    } else if let Some(v) = s.strip_suffix('d') {
        (v, 86400_i64)
    } else {
        (s.as_str(), 1_i64)
    };
    let n: i64 = num_str
        .trim()
        .parse()
        .map_err(|_| format!("无效的时间间隔: {expr}"))?;
    if n <= 0 {
        return Err("时间间隔必须大于 0".to_string());
    }
    n.checked_mul(mult)
        .ok_or_else(|| "时间间隔溢出".to_string())
}

fn parse_hh_mm(raw: &str) -> Result<NaiveTime, String> {
    let parts: Vec<&str> = raw.trim().split(':').collect();
    if parts.len() != 2 {
        return Err(format!("无效的 HH:MM 时间: {raw}"));
    }
    let h: u32 = parts[0]
        .parse()
        .map_err(|_| format!("无效的小时: {raw}"))?;
    let m: u32 = parts[1]
        .parse()
        .map_err(|_| format!("无效的分钟: {raw}"))?;
    NaiveTime::from_hms_opt(h, m, 0).ok_or_else(|| format!("时间越界: {raw}"))
}

fn parse_weekday(raw: &str) -> Result<Weekday, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mon" | "monday" | "1" | "周一" => Ok(Weekday::Mon),
        "tue" | "tuesday" | "2" | "周二" => Ok(Weekday::Tue),
        "wed" | "wednesday" | "3" | "周三" => Ok(Weekday::Wed),
        "thu" | "thursday" | "4" | "周四" => Ok(Weekday::Thu),
        "fri" | "friday" | "5" | "周五" => Ok(Weekday::Fri),
        "sat" | "saturday" | "6" | "周六" => Ok(Weekday::Sat),
        "sun" | "sunday" | "0" | "7" | "周日" | "周天" => Ok(Weekday::Sun),
        _ => Err(format!("无效的星期字段: {raw}")),
    }
}

fn match_cron_field(
    field: &str,
    value: u32,
    min: u32,
    max: u32,
    is_dow: bool,
) -> Result<bool, String> {
    for part in field.split(',') {
        let p = part.trim();
        if p.is_empty() {
            return Err(format!("无效的 cron 字段: {field}"));
        }
        let (range_part, step) = if let Some((l, r)) = p.split_once('/') {
            let st: u32 = r
                .parse()
                .map_err(|_| format!("无效的 cron 步长: {p}"))?;
            if st == 0 {
                return Err("cron 步长不能为 0".to_string());
            }
            (l, st)
        } else {
            (p, 1)
        };

        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let mut s: u32 = a.parse().map_err(|_| format!("无效的 cron 起点: {p}"))?;
            let mut e: u32 = b.parse().map_err(|_| format!("无效的 cron 终点: {p}"))?;
            if is_dow && s == 7 {
                s = 0;
            }
            if is_dow && e == 7 {
                e = 0;
            }
            if s < min || e > max || s > e {
                return Err(format!("cron 范围越界: {p}"));
            }
            (s, e)
        } else {
            let mut v: u32 = range_part
                .parse()
                .map_err(|_| format!("无效的 cron 数值: {p}"))?;
            if is_dow && v == 7 {
                v = 0;
            }
            if v < min || v > max {
                return Err(format!("cron 数值越界: {p}"));
            }
            (v, v)
        };

        if value >= start && value <= end && (value - start).is_multiple_of(step) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Compute the next fire timestamp (epoch ms) strictly after `now_ms`.
/// Returns `Ok(None)` when a one-shot rule has no future occurrence.
pub fn compute_next_run_ms(
    kind: ScheduleRuleKind,
    expr: &str,
    tz: &str,
    now_ms: i64,
) -> Result<Option<i64>, String> {
    let offset = resolve_tz_offset(tz);
    let now_utc = DateTime::<Utc>::from_timestamp_millis(now_ms)
        .ok_or_else(|| "无效的当前时间戳".to_string())?;
    let now_local = now_utc.with_timezone(&offset);

    match kind {
        ScheduleRuleKind::After => {
            let secs = parse_duration_secs(expr)?;
            Ok(Some(now_ms + secs * 1000))
        }
        ScheduleRuleKind::At => {
            let trimmed = expr.trim();
            let target_ms = if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
                dt.timestamp_millis()
            } else if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M")
                .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S"))
            {
                offset
                    .from_local_datetime(&ndt)
                    .single()
                    .ok_or_else(|| format!("无效的本地时间: {expr}"))?
                    .timestamp_millis()
            } else {
                return Err(format!(
                    "无效的 at 时间格式（支持 RFC3339 或 YYYY-MM-DD HH:MM）: {expr}"
                ));
            };
            if target_ms <= now_ms {
                Ok(None)
            } else {
                Ok(Some(target_ms))
            }
        }
        ScheduleRuleKind::Every => {
            let secs = parse_duration_secs(expr)?;
            if secs < MIN_SCHEDULE_INTERVAL_SECS {
                return Err(format!(
                    "every 间隔不能小于 {MIN_SCHEDULE_INTERVAL_SECS} 秒"
                ));
            }
            Ok(Some(now_ms + secs * 1000))
        }
        ScheduleRuleKind::Daily => {
            let time = parse_hh_mm(expr)?;
            let today_ndt = now_local.date_naive().and_time(time);
            let mut candidate = offset
                .from_local_datetime(&today_ndt)
                .single()
                .ok_or_else(|| "无法解析当日目标时间".to_string())?;
            if candidate.timestamp_millis() <= now_ms {
                let tomorrow = now_local
                    .date_naive()
                    .succ_opt()
                    .ok_or_else(|| "日期溢出".to_string())?
                    .and_time(time);
                candidate = offset
                    .from_local_datetime(&tomorrow)
                    .single()
                    .ok_or_else(|| "无法解析次日目标时间".to_string())?;
            }
            Ok(Some(candidate.timestamp_millis()))
        }
        ScheduleRuleKind::Weekly => {
            let parts: Vec<&str> = expr.split_whitespace().collect();
            if parts.len() != 2 {
                return Err(format!("weekly 格式应为 '<weekday> HH:MM'，收到: {expr}"));
            }
            let target_wd = parse_weekday(parts[0])?;
            let time = parse_hh_mm(parts[1])?;
            for day_offset in 0..=7_i64 {
                let date = now_local.date_naive() + chrono::Duration::days(day_offset);
                if date.weekday() == target_wd {
                    let cand = offset
                        .from_local_datetime(&date.and_time(time))
                        .single()
                        .ok_or_else(|| "无法解析周计划时间".to_string())?;
                    if cand.timestamp_millis() > now_ms {
                        return Ok(Some(cand.timestamp_millis()));
                    }
                }
            }
            Err("无法计算下次周计划执行时间".to_string())
        }
        ScheduleRuleKind::Cron => {
            let fields: Vec<&str> = expr.split_whitespace().collect();
            if fields.len() != 5 {
                return Err(format!(
                    "cron 必须为 5 字段 (min hour dom month dow)，收到: {expr}"
                ));
            }
            let _ = match_cron_field(fields[0], 0, 0, 59, false)?;
            let _ = match_cron_field(fields[1], 0, 0, 23, false)?;
            let _ = match_cron_field(fields[2], 1, 1, 31, false)?;
            let _ = match_cron_field(fields[3], 1, 1, 12, false)?;
            let _ = match_cron_field(fields[4], 0, 0, 6, true)?;

            let start_min_ts = ((now_ms / 60_000) + 1) * 60_000;
            let max_steps = 366 * 24 * 60_i64;
            for step in 0..max_steps {
                let ts = start_min_ts + step * 60_000;
                let Some(utc) = DateTime::<Utc>::from_timestamp_millis(ts) else {
                    break;
                };
                let loc = utc.with_timezone(&offset);
                let dow = loc.weekday().num_days_from_sunday();
                if match_cron_field(fields[3], loc.month(), 1, 12, false)?
                    && match_cron_field(fields[2], loc.day(), 1, 31, false)?
                    && match_cron_field(fields[4], dow, 0, 6, true)?
                    && match_cron_field(fields[1], loc.hour(), 0, 23, false)?
                    && match_cron_field(fields[0], loc.minute(), 0, 59, false)?
                {
                    return Ok(Some(ts));
                }
            }
            Ok(None)
        }
    }
}

fn schedule_row_to_json(row: &ScheduledTaskRow) -> Value {
    let receipts: Vec<Value> = serde_json::from_str::<Vec<Value>>(&row.receipts_json)
        .unwrap_or_default();
    let recent_receipts: Vec<Value> = receipts.into_iter().rev().take(5).collect();
    json!({
        "schedule_id": row.schedule_id,
        "owner_user_id": row.owner_user_id,
        "name": row.name,
        "prompt": row.prompt,
        "rule_kind": row.rule_kind,
        "rule_expr": row.rule_expr,
        "timezone": row.timezone,
        "enabled": row.enabled,
        "read_only": row.read_only,
        "next_run_ms": row.next_run_ms,
        "next_run_local": row.next_run_ms.map(|ms| format_epoch_ms_in_tz(ms, &row.timezone)),
        "last_run_ms": row.last_run_ms,
        "last_run_local": row.last_run_ms.map(|ms| format_epoch_ms_in_tz(ms, &row.timezone)),
        "run_count": row.run_count,
        "recent_receipts": recent_receipts,
    })
}

// =========================================================================
// 1. schedule_create
// =========================================================================

pub struct ScheduleCreateTool;

#[async_trait]
impl Tool for ScheduleCreateTool {
    fn name(&self) -> &str {
        "schedule_create"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn default_risk(&self, args: &Value) -> ToolRisk {
        if args.get("read_only").and_then(Value::as_bool) == Some(false) {
            ToolRisk::High
        } else {
            ToolRisk::Medium
        }
    }

    fn description(&self) -> &str {
        "创建宿主定时日程任务（支持 after/at/every/daily/weekly/cron 六种规则与显式时区，默认只读安全执行）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "schedule_create",
                "description": "创建一条持久化定时任务；到点后由宿主调度器驱动只读 Agent 执行 prompt 并写入对话流与系统事件。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "日程名称（简短清晰）" },
                        "prompt": { "type": "string", "description": "到点触发时要执行的指令或巡检提示词" },
                        "rule_kind": {
                            "type": "string",
                            "enum": ["after", "at", "every", "daily", "weekly", "cron"],
                            "description": "时间规则类型"
                        },
                        "rule_expr": {
                            "type": "string",
                            "description": "规则表达式：after 如 '30m'/'2h'；at 如 '2027-01-03 09:00' 或 RFC3339；every 如 '15m'（>=60s）；daily 如 '08:30'；weekly 如 'Mon 09:00'；cron 如 '0 9 * * 1-5'"
                        },
                        "timezone": { "type": "string", "description": "可选时区，默认 Asia/Shanghai（支持 UTC、Asia/Tokyo、+08:00 等）" },
                        "read_only": { "type": "boolean", "description": "是否强制只读沙箱执行，默认 true" }
                    },
                    "required": ["name", "prompt", "rule_kind", "rule_expr"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        if !ctx.config.get().models.features.agent_schedule_enabled {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "日程调度器未启用（agent_schedule_enabled = false）。"
            })));
        }
        let name = args.get("name").and_then(Value::as_str).unwrap_or("").trim();
        let prompt = args.get("prompt").and_then(Value::as_str).unwrap_or("").trim();
        let kind_raw = args.get("rule_kind").and_then(Value::as_str).unwrap_or("").trim();
        let expr = args.get("rule_expr").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() || prompt.is_empty() || expr.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "name、prompt 和 rule_expr 均不能为空。",
                "recoverable": true
            })));
        }
        let Some(kind) = ScheduleRuleKind::parse(kind_raw) else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("不支持的 rule_kind: {kind_raw}（仅支持 after/at/every/daily/weekly/cron）"),
                "recoverable": true
            })));
        };
        let tz = args
            .get("timezone")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SCHEDULE_TZ);
        let read_only = args.get("read_only").and_then(Value::as_bool).unwrap_or(true);
        let now_ms = Utc::now().timestamp_millis();

        let next_run_ms = match compute_next_run_ms(kind, expr, tz, now_ms) {
            Ok(Some(ts)) => ts,
            Ok(None) => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "error": "规则没有未来的触发时刻，请检查时间参数（例如 at 不能是过去时间）。",
                    "recoverable": true
                })));
            }
            Err(err) => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "error": err,
                    "recoverable": true
                })));
            }
        };

        let schedule_id = format!("sched-{}", &Uuid::new_v4().simple().to_string()[..12]);
        ctx.db
            .create_scheduled_task(NewScheduledTask {
                schedule_id: schedule_id.clone(),
                owner_user_id: ctx.user_id.clone(),
                name: name.to_string(),
                prompt: prompt.to_string(),
                rule_kind: kind.as_str().to_string(),
                rule_expr: expr.to_string(),
                timezone: tz.to_string(),
                enabled: true,
                read_only,
                next_run_ms: Some(next_run_ms),
                now_ms,
            })
            .await
            .map_err(|e| ToolError::Failed(format!("创建日程失败: {e}")))?;

        let row = ctx
            .db
            .get_scheduled_task(&schedule_id)
            .await
            .map_err(|e| ToolError::Failed(format!("回读日程失败: {e}")))?
            .ok_or_else(|| ToolError::Failed("创建日程后回读为空".into()))?;
        let next_str = format_epoch_ms_in_tz(next_run_ms, tz);
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "changed": true,
            "schedule": schedule_row_to_json(&row),
            "summary": format!("已创建日程「{}」({schedule_id})，下次触发：{next_str}", row.name)
        })))
    }
}

// =========================================================================
// 2. schedule_list
// =========================================================================

pub struct ScheduleListTool;

#[async_trait]
impl Tool for ScheduleListTool {
    fn name(&self) -> &str {
        "schedule_list"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn is_concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    fn default_risk(&self, _args: &Value) -> ToolRisk {
        ToolRisk::Low
    }

    fn description(&self) -> &str {
        "查看宿主日程任务列表、启停状态、下次触发时间及最近执行回执（只读）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "schedule_list",
                "description": "列出当前管理员或全宿主持久化日程任务及最近 5 条执行回执。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "all_owners": { "type": "boolean", "description": "是否列出全部管理员的日程，默认 false（仅当前账号）" }
                    },
                    "required": []
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let all_owners = args
            .get("all_owners")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let owner_filter = (!all_owners && !ctx.user_id.trim().is_empty())
            .then_some(ctx.user_id.as_str());
        let rows = ctx
            .db
            .list_scheduled_tasks(owner_filter)
            .await
            .map_err(|e| ToolError::Failed(format!("查询日程列表失败: {e}")))?;
        let items: Vec<Value> = rows.iter().map(schedule_row_to_json).collect();
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "count": items.len(),
            "schedules": items,
            "summary": format!("共查询到 {} 条日程任务", rows.len())
        })))
    }
}

// =========================================================================
// 3. schedule_edit
// =========================================================================

pub struct ScheduleEditTool;

#[async_trait]
impl Tool for ScheduleEditTool {
    fn name(&self) -> &str {
        "schedule_edit"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn default_risk(&self, args: &Value) -> ToolRisk {
        if args.get("read_only").and_then(Value::as_bool) == Some(false) {
            ToolRisk::High
        } else {
            ToolRisk::Medium
        }
    }

    fn description(&self) -> &str {
        "修改已有日程任务的启停状态、时间规则、时区或触发指令，并自动重算下次触发时间。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "schedule_edit",
                "description": "编辑已有持久化日程（支持启停、改名、改规则、改提示词、改只读标记）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "schedule_id": { "type": "string", "description": "要修改的日程 ID" },
                        "name": { "type": "string", "description": "可选，新名称" },
                        "prompt": { "type": "string", "description": "可选，新指令内容" },
                        "rule_kind": {
                            "type": "string",
                            "enum": ["after", "at", "every", "daily", "weekly", "cron"],
                            "description": "可选，新时间规则类型"
                        },
                        "rule_expr": { "type": "string", "description": "可选，新规则表达式" },
                        "timezone": { "type": "string", "description": "可选，新时区" },
                        "enabled": { "type": "boolean", "description": "可选，启用/暂停该日程" },
                        "read_only": { "type": "boolean", "description": "可选，只读沙箱标记" }
                    },
                    "required": ["schedule_id"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let schedule_id = args
            .get("schedule_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if schedule_id.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少 schedule_id。",
                "recoverable": true
            })));
        }
        let Some(existing) = ctx
            .db
            .get_scheduled_task(schedule_id)
            .await
            .map_err(|e| ToolError::Failed(format!("查询日程失败: {e}")))?
        else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("未找到日程: {schedule_id}"),
                "recoverable": true
            })));
        };

        let new_name = args.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let new_prompt = args.get("prompt").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let new_kind_raw = args.get("rule_kind").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let new_expr = args.get("rule_expr").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let new_tz = args.get("timezone").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let new_enabled = args.get("enabled").and_then(Value::as_bool);
        let new_read_only = args.get("read_only").and_then(Value::as_bool);

        let eff_kind_str = new_kind_raw.unwrap_or(&existing.rule_kind);
        let Some(eff_kind) = ScheduleRuleKind::parse(eff_kind_str) else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("不支持的 rule_kind: {eff_kind_str}"),
                "recoverable": true
            })));
        };
        let eff_expr = new_expr.unwrap_or(&existing.rule_expr);
        let eff_tz = new_tz.unwrap_or(&existing.timezone);
        let eff_enabled = new_enabled.unwrap_or(existing.enabled);
        let now_ms = Utc::now().timestamp_millis();

        let recompute_needed = new_kind_raw.is_some()
            || new_expr.is_some()
            || new_tz.is_some()
            || (new_enabled == Some(true) && (!existing.enabled || existing.next_run_ms.is_none()));

        let next_run_override = if !eff_enabled {
            Some(None)
        } else if recompute_needed {
            match compute_next_run_ms(eff_kind, eff_expr, eff_tz, now_ms) {
                Ok(Some(ts)) => Some(Some(ts)),
                Ok(None) => {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": "更新后的规则没有未来触发时刻，请重新指定时间。",
                        "recoverable": true
                    })));
                }
                Err(err) => {
                    return Ok(ToolRawResult::Json(json!({
                        "ok": false,
                        "error": err,
                        "recoverable": true
                    })));
                }
            }
        } else {
            None
        };

        let updated = ctx
            .db
            .update_scheduled_task(
                schedule_id,
                new_name,
                new_prompt,
                new_kind_raw.map(|_| eff_kind.as_str()),
                new_expr,
                new_tz,
                new_enabled,
                new_read_only,
                next_run_override,
                now_ms,
            )
            .await
            .map_err(|e| ToolError::Failed(format!("更新日程失败: {e}")))?;

        if !updated {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("日程 {schedule_id} 更新未生效。")
            })));
        }
        let row = ctx
            .db
            .get_scheduled_task(schedule_id)
            .await
            .map_err(|e| ToolError::Failed(format!("回读日程失败: {e}")))?
            .ok_or_else(|| ToolError::Failed("回读更新后日程失败".into()))?;
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "changed": true,
            "schedule": schedule_row_to_json(&row),
            "summary": format!("已更新日程「{}」({schedule_id})，enabled={}", row.name, row.enabled)
        })))
    }
}

// =========================================================================
// 4. schedule_delete
// =========================================================================

pub struct ScheduleDeleteTool;

#[async_trait]
impl Tool for ScheduleDeleteTool {
    fn name(&self) -> &str {
        "schedule_delete"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn default_risk(&self, _args: &Value) -> ToolRisk {
        ToolRisk::Medium
    }

    fn description(&self) -> &str {
        "永久删除指定的宿主日程任务。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "schedule_delete",
                "description": "根据 schedule_id 删除一条持久化日程任务。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "schedule_id": { "type": "string", "description": "要删除的日程 ID" }
                    },
                    "required": ["schedule_id"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let schedule_id = args
            .get("schedule_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if schedule_id.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少 schedule_id。",
                "recoverable": true
            })));
        }
        let deleted = ctx
            .db
            .delete_scheduled_task(schedule_id)
            .await
            .map_err(|e| ToolError::Failed(format!("删除日程失败: {e}")))?;
        if !deleted {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("未找到日程: {schedule_id}"),
                "recoverable": true
            })));
        }
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "changed": true,
            "schedule_id": schedule_id,
            "summary": format!("已删除日程 {schedule_id}")
        })))
    }
}
