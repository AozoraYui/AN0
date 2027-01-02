//! Stage D.6 / Phase V3-1: Approval-gated Episodic Lessons tools
//! (`lesson_propose`, `lesson_list`, `lesson_review`).
//!
//! Only lessons explicitly approved by an admin (`status = 'approved'`) are automatically
//! recalled into `RuntimeContextTracker` dynamic context blocks.

use an0_storage::{EpisodicLessonRow, NewEpisodicLesson};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::protocol::{Tool, ToolContext, ToolError, ToolPermission, ToolRawResult, ToolRisk};

fn lesson_row_to_json(row: &EpisodicLessonRow) -> Value {
    json!({
        "id": row.id,
        "domain": row.domain,
        "trigger_pattern": row.trigger_pattern,
        "lesson_text": row.lesson_text,
        "evidence_event_id": row.evidence_event_id,
        "status": row.status,
        "hit_count": row.hit_count,
        "reviewed_by": row.reviewed_by,
        "created_at_ms": row.created_at_ms,
        "updated_at_ms": row.updated_at_ms,
    })
}

// =========================================================================
// 1. lesson_propose
// =========================================================================

pub struct LessonProposeTool;

#[async_trait]
impl Tool for LessonProposeTool {
    fn name(&self) -> &str {
        "lesson_propose"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn default_risk(&self, _args: &Value) -> ToolRisk {
        ToolRisk::Low
    }

    fn description(&self) -> &str {
        "提交一条待审批的历史经验教训提案（状态为 proposed，需经管理员 lesson_review 批准后才会在后续对话自动召回）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "lesson_propose",
                "description": "提议沉淀一条可复用的排障/开发经验教训（初始状态为 proposed，未审批前不会生效）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "domain": { "type": "string", "description": "所属领域，如 ops / coding / network / memory / deploy" },
                        "trigger_pattern": { "type": "string", "description": "触发关键词或错误特征（可用逗号分隔多个关键词）" },
                        "lesson_text": { "type": "string", "description": "清晰可执行的经验教训正文" },
                        "evidence_event_id": { "type": "integer", "description": "可选，关联的 events.db 系统事件 ID" }
                    },
                    "required": ["domain", "trigger_pattern", "lesson_text"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let domain = args.get("domain").and_then(Value::as_str).unwrap_or("").trim();
        let trigger_pattern = args
            .get("trigger_pattern")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let lesson_text = args
            .get("lesson_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if domain.is_empty() || trigger_pattern.is_empty() || lesson_text.is_empty() {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "domain、trigger_pattern 和 lesson_text 均不能为空。",
                "recoverable": true
            })));
        }
        let evidence_event_id = args.get("evidence_event_id").and_then(Value::as_i64);
        let id = ctx
            .db
            .propose_episodic_lesson(NewEpisodicLesson {
                domain,
                trigger_pattern,
                lesson_text,
                evidence_event_id,
            })
            .await
            .map_err(|e| ToolError::Failed(format!("提交经验提案失败: {e}")))?;
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "changed": true,
            "id": id,
            "status": "proposed",
            "domain": domain,
            "trigger_pattern": trigger_pattern,
            "summary": format!("已提交经验提案 #{id}（domain={domain}，状态=proposed，等待管理员审核批准）")
        })))
    }
}

// =========================================================================
// 2. lesson_list
// =========================================================================

pub struct LessonListTool;

#[async_trait]
impl Tool for LessonListTool {
    fn name(&self) -> &str {
        "lesson_list"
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
        "查看历史经验教训列表（支持按 proposed/approved/rejected/retired 状态过滤，只读）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "lesson_list",
                "description": "查询已沉淀或待审批的经验教训条目及其命中次数。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "status": {
                            "type": "string",
                            "enum": ["proposed", "approved", "rejected", "retired"],
                            "description": "可选，按审批状态过滤"
                        },
                        "limit": { "type": "integer", "description": "返回上限（1-100），默认 30" }
                    },
                    "required": []
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let status = args
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, 100))
            .unwrap_or(30);
        let rows = ctx
            .db
            .list_episodic_lessons(status, limit)
            .await
            .map_err(|e| ToolError::Failed(format!("查询经验列表失败: {e}")))?;
        let items: Vec<Value> = rows.iter().map(lesson_row_to_json).collect();
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "count": items.len(),
            "lessons": items,
            "summary": format!("共查询到 {} 条经验教训", rows.len())
        })))
    }
}

// =========================================================================
// 3. lesson_review
// =========================================================================

pub struct LessonReviewTool;

#[async_trait]
impl Tool for LessonReviewTool {
    fn name(&self) -> &str {
        "lesson_review"
    }

    fn permission(&self) -> ToolPermission {
        ToolPermission::Master
    }

    fn default_risk(&self, _args: &Value) -> ToolRisk {
        ToolRisk::Medium
    }

    fn description(&self) -> &str {
        "审批或退役一条历史经验教训（approve 批准生效 / reject 拒绝 / retire 退役停用）。"
    }

    fn function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "lesson_review",
                "description": "管理员审批经验提案：approve 后将自动召回注入匹配场景上下文，reject/retire 则停止生效。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer", "description": "经验教训 ID" },
                        "decision": {
                            "type": "string",
                            "enum": ["approve", "reject", "retire"],
                            "description": "审批结论"
                        }
                    },
                    "required": ["id", "decision"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolRawResult, ToolError> {
        ctx.check_cancelled()?;
        let Some(id) = args.get("id").and_then(Value::as_i64) else {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": "缺少有效的整数 id。",
                "recoverable": true
            })));
        };
        let decision = args
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let target_status = match decision.as_str() {
            "approve" | "approved" => "approved",
            "reject" | "rejected" => "rejected",
            "retire" | "retired" => "retired",
            _ => {
                return Ok(ToolRawResult::Json(json!({
                    "ok": false,
                    "error": format!("无效的 decision: {decision}（仅支持 approve/reject/retire）"),
                    "recoverable": true
                })));
            }
        };
        let updated = ctx
            .db
            .set_episodic_lesson_status(id, target_status, Some(&ctx.user_id))
            .await
            .map_err(|e| ToolError::Failed(format!("更新经验状态失败: {e}")))?;
        if !updated {
            return Ok(ToolRawResult::Json(json!({
                "ok": false,
                "error": format!("未找到经验教训 #{id}。"),
                "recoverable": true
            })));
        }
        Ok(ToolRawResult::Json(json!({
            "ok": true,
            "verified": true,
            "changed": true,
            "id": id,
            "status": target_status,
            "reviewed_by": ctx.user_id,
            "summary": format!("经验教训 #{id} 已更新为 {target_status}")
        })))
    }
}
