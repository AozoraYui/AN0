//! Stage D.3: Generic Host Schedule Service (`ScheduleService`) + 6 authoritative time rules.
//!
//! Supports:
//! - `after`: one-shot relative delay (e.g. `"30m"`, `"2h"`, `"90s"`)
//! - `at`: one-shot timestamp (RFC3339 or `"YYYY-MM-DD HH:MM"` in rule timezone)
//! - `every`: fixed interval (`>= 60s`, e.g. `"15m"`, `"1h"`, `"300s"`)
//! - `daily`: daily `"HH:MM"`
//! - `weekly`: `"Mon HH:MM"` / `"1 HH:MM"` (Mon=1..Sun=7 or Sun=0)
//! - `cron`: standard 5-field cron (`min hour dom month dow`) in explicit timezone (default `Asia/Shanghai`)
//!
//! Anti-replay-storm guarantees:
//! - Catch-up after downtime fires at most ONCE and advances `next_run_ms` strictly past `now_ms`.
//! - Minimum delivery interval per schedule is enforced at 60 seconds.
//! - Retains up to 50 delivery receipts in `scheduled_tasks.receipts_json`.

use std::sync::Arc;
use std::time::Duration;

use an0_storage::{
    An0Db, EventCategory, EventSeverity, NewScheduledTask, NewSystemEvent, ScheduledTaskRow,
    StorageError, SystemEventBus,
};
use chrono::{
    DateTime, Datelike, FixedOffset, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc, Weekday,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tracing::warn;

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

fn match_cron_field(field: &str, value: u32, min: u32, max: u32, is_dow: bool) -> Result<bool, String> {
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
                return Err(format!("无效的 at 时间格式（支持 RFC3339 或 YYYY-MM-DD HH:MM）: {expr}"));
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
                return Err(format!("cron 必须为 5 字段 (min hour dom month dow)，收到: {expr}"));
            }
            // Validate syntax upfront
            let _ = match_cron_field(fields[0], 0, 0, 59, false)?;
            let _ = match_cron_field(fields[1], 0, 0, 23, false)?;
            let _ = match_cron_field(fields[2], 1, 1, 31, false)?;
            let _ = match_cron_field(fields[3], 1, 1, 12, false)?;
            let _ = match_cron_field(fields[4], 0, 0, 6, true)?;

            // Advance to next minute boundary strictly after now_ms
            let start_min_ts = ((now_ms / 60_000) + 1) * 60_000;
            // Scan up to 366 days (527,040 minutes)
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

/// Callback executed when a scheduled task fires.
pub type ScheduleFireCallback = Arc<
    dyn Fn(ScheduledTaskRow) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

pub struct ScheduleService {
    db: Arc<An0Db>,
    event_bus: Option<Arc<SystemEventBus>>,
}

impl ScheduleService {
    pub fn new(db: Arc<An0Db>, event_bus: Option<Arc<SystemEventBus>>) -> Self {
        Self { db, event_bus }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_schedule(
        &self,
        owner_user_id: &str,
        name: &str,
        prompt: &str,
        kind: ScheduleRuleKind,
        expr: &str,
        timezone: Option<&str>,
        read_only: bool,
        now_ms: i64,
    ) -> Result<ScheduledTaskRow, String> {
        let tz = timezone
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SCHEDULE_TZ);
        let next_run_ms = compute_next_run_ms(kind, expr, tz, now_ms)?;
        if next_run_ms.is_none() {
            return Err("规则没有未来的触发时刻，请检查时间参数".to_string());
        }
        let schedule_id = format!("sched-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        self.db
            .create_scheduled_task(NewScheduledTask {
                schedule_id: schedule_id.clone(),
                owner_user_id: owner_user_id.to_string(),
                name: name.trim().to_string(),
                prompt: prompt.trim().to_string(),
                rule_kind: kind.as_str().to_string(),
                rule_expr: expr.trim().to_string(),
                timezone: tz.to_string(),
                enabled: true,
                read_only,
                next_run_ms,
                now_ms,
            })
            .await
            .map_err(|e| e.to_string())?;
        self.db
            .get_scheduled_task(&schedule_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "创建日程后回读失败".to_string())
    }

    pub async fn list_schedules(
        &self,
        owner_user_id: Option<&str>,
    ) -> Result<Vec<ScheduledTaskRow>, StorageError> {
        self.db.list_scheduled_tasks(owner_user_id).await
    }

    pub async fn delete_schedule(&self, schedule_id: &str) -> Result<bool, StorageError> {
        self.db.delete_scheduled_task(schedule_id).await
    }

    /// Evaluate all due schedules at `now_ms`, firing each at most ONCE (anti-replay-storm)
    /// and respecting the 60s minimum delivery interval.
    pub async fn tick_once(
        &self,
        now_ms: i64,
        on_fire: Option<&ScheduleFireCallback>,
    ) -> Result<usize, StorageError> {
        let due = self.db.list_due_scheduled_tasks(now_ms).await?;
        let mut fired = 0usize;
        for task in due {
            // Enforce 60s minimum delivery interval
            if let Some(last) = task.last_run_ms
                && now_ms - last < MIN_SCHEDULE_INTERVAL_SECS * 1000
            {
                continue;
            }
            let kind = ScheduleRuleKind::parse(&task.rule_kind).unwrap_or(ScheduleRuleKind::After);
            // Compute next run strictly AFTER `now_ms` so downtime never causes replay storms
            let (next_run_ms, enabled_after) = if kind.is_one_shot() {
                (None, false)
            } else {
                match compute_next_run_ms(kind, &task.rule_expr, &task.timezone, now_ms) {
                    Ok(Some(ts)) => (Some(ts), true),
                    _ => (None, false),
                }
            };

            let outcome = if let Some(cb) = on_fire {
                cb(task.clone()).await
            } else {
                Ok(format!("日程 '{}' 已触发", task.name))
            };

            let (ok, detail) = match outcome {
                Ok(msg) => (true, msg),
                Err(err) => (false, err),
            };
            let receipt = json!({
                "fired_at_ms": now_ms,
                "ok": ok,
                "detail": detail.chars().take(400).collect::<String>(),
            });
            let _ = self
                .db
                .record_scheduled_task_delivery(
                    &task.schedule_id,
                    now_ms,
                    next_run_ms,
                    enabled_after,
                    receipt,
                )
                .await;

            if let Some(ref bus) = self.event_bus {
                let _ = bus.emit(
                    NewSystemEvent::new(
                        EventCategory::Scheduler,
                        if ok { EventSeverity::Info } else { EventSeverity::Warn },
                        "schedule-service",
                        format!(
                            "日程任务 [{}] {}: {}",
                            task.name,
                            if ok { "执行完成" } else { "执行异常" },
                            detail.chars().take(200).collect::<String>()
                        ),
                    )
                    .with_dedup_key(format!("schedule:{}", task.schedule_id))
                    .with_payload(json!({
                        "schedule_id": task.schedule_id,
                        "owner_user_id": task.owner_user_id,
                        "ok": ok,
                    })),
                );
            }
            fired += 1;
        }
        Ok(fired)
    }

    /// Spawn background 15s polling loop until `shutdown` is cancelled.
    pub fn spawn_loop(
        self: Arc<Self>,
        on_fire: Option<ScheduleFireCallback>,
        shutdown: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(15));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        let now_ms = Utc::now().timestamp_millis();
                        if let Err(err) = self.tick_once(now_ms, on_fire.as_ref()).await {
                            warn!(error = %err, "ScheduleService tick failed");
                        }
                    }
                }
            }
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn computes_all_six_schedule_rule_kinds() {
        // 2027-01-01 08:00:00+08:00 (Friday)
        let base_ms = DateTime::parse_from_rfc3339("2027-01-01T08:00:00+08:00")
            .unwrap()
            .timestamp_millis();

        // after
        let t_after = compute_next_run_ms(ScheduleRuleKind::After, "30m", DEFAULT_SCHEDULE_TZ, base_ms)
            .unwrap()
            .unwrap();
        assert_eq!(t_after - base_ms, 30 * 60 * 1000);

        // at
        let t_at = compute_next_run_ms(
            ScheduleRuleKind::At,
            "2027-01-01 09:30",
            DEFAULT_SCHEDULE_TZ,
            base_ms,
        )
        .unwrap()
        .unwrap();
        assert_eq!(t_at - base_ms, 90 * 60 * 1000);

        // every (<60s rejected)
        assert!(compute_next_run_ms(ScheduleRuleKind::Every, "30s", DEFAULT_SCHEDULE_TZ, base_ms).is_err());
        let t_every = compute_next_run_ms(ScheduleRuleKind::Every, "5m", DEFAULT_SCHEDULE_TZ, base_ms)
            .unwrap()
            .unwrap();
        assert_eq!(t_every - base_ms, 5 * 60 * 1000);

        // daily (past 08:00 today -> tomorrow 07:30)
        let t_daily = compute_next_run_ms(ScheduleRuleKind::Daily, "07:30", DEFAULT_SCHEDULE_TZ, base_ms)
            .unwrap()
            .unwrap();
        assert_eq!(t_daily - base_ms, (23 * 60 + 30) * 60 * 1000);

        // weekly (Mon 09:00 -> 3 days + 1 hour later)
        let t_weekly = compute_next_run_ms(ScheduleRuleKind::Weekly, "Mon 09:00", DEFAULT_SCHEDULE_TZ, base_ms)
            .unwrap()
            .unwrap();
        assert_eq!(t_weekly - base_ms, (3 * 24 + 1) * 3600 * 1000);

        // cron: every 15 minutes
        let t_cron = compute_next_run_ms(ScheduleRuleKind::Cron, "*/15 * * * *", DEFAULT_SCHEDULE_TZ, base_ms)
            .unwrap()
            .unwrap();
        assert_eq!(t_cron - base_ms, 15 * 60 * 1000);
    }

    #[tokio::test]
    async fn anti_replay_storm_fires_once_after_downtime_and_persists_receipt() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(An0Db::open(dir.path().join("an0.db")).unwrap());
        let svc = ScheduleService::new(Arc::clone(&db), None);
        let t0 = DateTime::parse_from_rfc3339("2027-01-01T08:00:00+08:00")
            .unwrap()
            .timestamp_millis();

        let created = svc
            .create_schedule(
                "admin-1",
                "磁盘巡检",
                "检查磁盘空间",
                ScheduleRuleKind::Every,
                "10m",
                None,
                true,
                t0,
            )
            .await
            .unwrap();

        // Simulate 3 hours of downtime (18 missed ticks) -> must fire ONLY ONCE
        let t_after_downtime = t0 + 3 * 3600 * 1000;
        let fired1 = svc.tick_once(t_after_downtime, None).await.unwrap();
        assert_eq!(fired1, 1);

        // Immediate second tick must fire 0 times (advanced strictly past now_ms)
        let fired2 = svc.tick_once(t_after_downtime + 1000, None).await.unwrap();
        assert_eq!(fired2, 0);

        let updated = db
            .get_scheduled_task(&created.schedule_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.run_count, 1);
        assert!(updated.next_run_ms.unwrap() > t_after_downtime);
        assert!(updated.receipts_json.contains("fired_at_ms"));
    }
}
