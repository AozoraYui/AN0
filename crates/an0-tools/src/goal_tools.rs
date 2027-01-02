//! Stage D.1 / Phase V3-1: Recoverable Goal State Machine tools
//! (`goal_create`, `goal_list`, `goal_resume`, `goal_cancel`).
//!
//! Operates on `agent_tasks` with CAS version guards and restores persisted
//! `TodoState` snapshots (`plan_json`) and conversation checkpoints on resume.

use an0_storage::{AgentTaskRow, GoalTaskCreate, GoalTaskTransition};
use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult, ToolRisk};

fn goal_row_to_json(row: &AgentTaskRow, include_checkpoint: bool) -> Value {
    let mut obj = json!({
        "task_id": row.task_id,
        "user_id": row.user_id,
        "group_id": row.group_id,
        "objective": row.objective,
        "status": row.status,
        "goal_phase": row.goal_phase,
        "risk_level": row.risk_level,
        "rounds_started": row.rounds_started,
        "max_goal_rounds": row.max_goal_rounds,
        "trigger_source": row.trigger_source,
        "version": row.version,
        "summary": row.summary,
        "last_observation": row.last_observation,
        "blocked_reason_code": row.blocked_reason_code,
        "blocked_reason_message": row.blocked_reason_message,
        "has_checkpoint": row
            .checkpoint_messages_json
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty()),
        "has_todo_plan": row
            .plan_json
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty()),
        "created_at": row.created_at,
        "updated_at": row.updated_at,
        "completed_at": row.completed_at,
    });
    if include_checkpoint && let Some(map) = obj.as_object_mut() {
        if let Some(ref ckpt) = row.checkpoint_messages_json {
            let preview: String = ckpt.chars().take(4_000).collect();
            map.insert("checkpoint_messages_json".into(), json!(preview));
        }
        if let Some(ref plan) = row.plan_json {
            map.insert("plan_json".into(), json!(plan));
        }
    }
    obj
}

// =========================================================================
// 1. goal_create
// =========================================================================

pub struct GoalCreateTool;

#[async_trait]
impl Tool for GoalCreateTool {
    fn name(&self) -> &str {
        "goal_create"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn default_risk(&self, _args: &Value) -> ToolRisk {
        ToolRisk::Low
    }

    fn description(&self) -> &str {
        "创建一个可跨轮次、跨重启恢复的持久 Goal 长目标，并自动绑定到当前会话以保存每轮检查点与任务清单。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "goal_create",
                "description": "创建持久化的多轮 Goal 目标；后续每轮自动保存检查点与 TodoState，服务重启后可通过 goal_resume 续跑。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "objective": { "type": "string", "description": "清晰可验收的长期目标描述" },
                        "max_goal_rounds": { "type": "integer", "description": "最大允许轮次（1-50），默认 6" },
                        "risk_level": {
                            "type": "string",
                            "enum": ["low", "medium", "high"],
                            "description": "目标风险等级，默认 low"
                        }
                    },
                    "required": ["objective"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let objective = args
            .get("objective")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if objective.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "objective 不能为空。",
                "recoverable": true
            })));
        }
        let max_goal_rounds = args
            .get("max_goal_rounds")
            .and_then(Value::as_i64)
            .unwrap_or(6)
            .clamp(1, 50);
        let risk_level = args
            .get("risk_level")
            .and_then(Value::as_str)
            .unwrap_or("low")
            .trim();
        let task_id = format!("goal-{}", &Uuid::new_v4().simple().to_string()[..12]);
        let plan_json = ctx.todo_state.to_plan_json();

        ctx.db
            .create_goal_task(GoalTaskCreate {
                task_id: &task_id,
                user_id: &ctx.user_id,
                group_id: ctx.group_id.as_deref(),
                objective,
                risk_level,
                max_goal_rounds,
                trigger_source: "user",
                plan_json: plan_json.as_deref(),
                scene_id: None,
            })
            .await
            .map_err(|e| ToolError::Failed(format!("创建 Goal 失败: {e}")))?;

        let row = ctx
            .db
            .get_agent_task(&task_id)
            .await
            .map_err(|e| ToolError::Failed(format!("回读 Goal 失败: {e}")))?
            .ok_or_else(|| ToolError::Failed("创建 Goal 后回读为空".into()))?;

        // Bind to current session so NativeAgentEngine persists end-of-round checkpoint & TodoState.
        ctx.active_goal.set(Some(task_id.clone()));

        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "changed": true,
            "goal": goal_row_to_json(&row, false),
            "summary": format!("已创建并绑定持久目标 {task_id}（最大 {max_goal_rounds} 轮）：{}", row.objective)
        })))
    }
}

// =========================================================================
// 2. goal_list
// =========================================================================

pub struct GoalListTool;

#[async_trait]
impl Tool for GoalListTool {
    fn name(&self) -> &str {
        "goal_list"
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
        "查看持久化 Goal 长目标列表、阶段状态（active/paused/blocked/complete）、已用轮次及检查点状态（只读）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "goal_list",
                "description": "查询持久化 Goal 目标列表，可用于查找服务重启后置为 paused 的待续跑目标。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "phase": {
                            "type": "string",
                            "enum": ["active", "paused", "blocked", "complete"],
                            "description": "可选，按 goal_phase 过滤"
                        },
                        "all_users": { "type": "boolean", "description": "是否列出全部账号的目标，默认 false" },
                        "limit": { "type": "integer", "description": "返回数量上限（1-50），默认 20" }
                    },
                    "required": []
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let phase = args
            .get("phase")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let all_users = args
            .get("all_users")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, 50))
            .unwrap_or(20);
        let user_filter = (!all_users && !ctx.user_id.trim().is_empty())
            .then_some(ctx.user_id.as_str());
        let rows = ctx
            .db
            .list_goal_tasks(user_filter, phase, limit)
            .await
            .map_err(|e| ToolError::Failed(format!("查询 Goal 列表失败: {e}")))?;
        let items: Vec<Value> = rows.iter().map(|r| goal_row_to_json(r, false)).collect();
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "count": items.len(),
            "goals": items,
            "summary": format!("共查询到 {} 个 Goal 目标", rows.len())
        })))
    }
}

// =========================================================================
// 3. goal_resume
// =========================================================================

pub struct GoalResumeTool;

#[async_trait]
impl Tool for GoalResumeTool {
    fn name(&self) -> &str {
        "goal_resume"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn default_risk(&self, _args: &Value) -> ToolRisk {
        ToolRisk::Low
    }

    fn description(&self) -> &str {
        "通过 CAS 乐观锁恢复处于 paused 状态的目标（如服务重启暂停），加载其持久化检查点与 Todo 清单并继续执行。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "goal_resume",
                "description": "续跑一个处于 paused 状态的 Goal 目标，恢复未完成上下文与 Todo 清单。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "要恢复的 Goal task_id" }
                    },
                    "required": ["task_id"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let task_id = args
            .get("task_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if task_id.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少 task_id。",
                "recoverable": true
            })));
        }
        let Some(task) = ctx
            .db
            .get_agent_task(task_id)
            .await
            .map_err(|e| ToolError::Failed(format!("查询 Goal 失败: {e}")))?
        else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("未找到 Goal 目标: {task_id}"),
                "recoverable": true
            })));
        };

        let phase = task.goal_phase.trim().to_ascii_lowercase();
        if phase != "paused" && phase != "waiting" {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("目标 {task_id} 当前处于 `{}` 状态，仅 paused 状态可恢复。", task.goal_phase),
                "recoverable": true
            })));
        }

        ctx.db
            .transition_goal_task_cas(GoalTaskTransition {
                task_id: &task.task_id,
                expected_version: task.version,
                goal_phase: "active",
                rounds_started: task.rounds_started,
                summary: task.summary.as_deref(),
                last_observation: task.last_observation.as_deref(),
                blocked_reason_code: None,
                blocked_reason_message: None,
                checkpoint_messages_json: None,
                plan_json: None,
            })
            .await
            .map_err(|e| ToolError::Failed(format!("CAS 恢复 Goal 失败: {e}")))?;

        let resumed = ctx
            .db
            .get_agent_task(task_id)
            .await
            .map_err(|e| ToolError::Failed(format!("回读恢复后的 Goal 失败: {e}")))?
            .ok_or_else(|| ToolError::Failed("恢复 Goal 后回读为空".into()))?;

        // Restore saved TodoState checklist into the active session
        let restored_todos = resumed
            .plan_json
            .as_deref()
            .map(|p| ctx.todo_state.restore_from_plan_json(p))
            .unwrap_or(0);

        // Attach to active session so end-of-round checkpoint & completion persist automatically
        ctx.active_goal.set(Some(task_id.to_string()));

        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "changed": true,
            "restored_todos": restored_todos,
            "goal": goal_row_to_json(&resumed, true),
            "summary": format!(
                "已恢复目标 {task_id}（第 {}/{} 轮，恢复 {} 项 Todo）：{}",
                resumed.rounds_started,
                resumed.max_goal_rounds,
                restored_todos,
                resumed.objective
            )
        })))
    }
}

// =========================================================================
// 4. goal_cancel
// =========================================================================

pub struct GoalCancelTool;

#[async_trait]
impl Tool for GoalCancelTool {
    fn name(&self) -> &str {
        "goal_cancel"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn default_risk(&self, _args: &Value) -> ToolRisk {
        ToolRisk::Medium
    }

    fn description(&self) -> &str {
        "取消/关闭一个处于 active 或 paused 状态的 Goal 长目标。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "goal_cancel",
                "description": "中止并关闭指定的 Goal 目标（使用 CAS 乐观锁置为 blocked/cancelled_by_admin）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "task_id": { "type": "string", "description": "要取消的 Goal task_id" },
                        "reason": { "type": "string", "description": "可选，取消原因说明" }
                    },
                    "required": ["task_id"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let task_id = args
            .get("task_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if task_id.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少 task_id。",
                "recoverable": true
            })));
        }
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("由管理员手动取消");
        let Some(task) = ctx
            .db
            .get_agent_task(task_id)
            .await
            .map_err(|e| ToolError::Failed(format!("查询 Goal 失败: {e}")))?
        else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("未找到 Goal 目标: {task_id}"),
                "recoverable": true
            })));
        };
        if task.goal_phase.eq_ignore_ascii_case("complete") {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("目标 {task_id} 已完成（complete），无需取消。"),
                "recoverable": false
            })));
        }

        ctx.db
            .transition_goal_task_cas(GoalTaskTransition {
                task_id: &task.task_id,
                expected_version: task.version,
                goal_phase: "blocked",
                rounds_started: task.rounds_started,
                summary: task.summary.as_deref(),
                last_observation: task.last_observation.as_deref(),
                blocked_reason_code: Some("cancelled_by_admin"),
                blocked_reason_message: Some(reason),
                checkpoint_messages_json: None,
                plan_json: None,
            })
            .await
            .map_err(|e| ToolError::Failed(format!("取消 Goal 失败: {e}")))?;

        if ctx.active_goal.current().as_deref() == Some(task_id) {
            ctx.active_goal.set(None);
        }

        let cancelled = ctx
            .db
            .get_agent_task(task_id)
            .await
            .map_err(|e| ToolError::Failed(format!("回读 Goal 失败: {e}")))?;
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "changed": true,
            "task_id": task_id,
            "goal": cancelled.as_ref().map(|r| goal_row_to_json(r, false)),
            "summary": format!("已取消目标 {task_id}（原因：{reason}）")
        })))
    }
}
