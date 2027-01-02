//! Stage D.1: Recoverable Goal State Machine over `agent_tasks`.
//!
//! Provides CAS-protected lifecycle transitions (`active` | `paused` | `blocked` | `complete`),
//! round-budget enforcement, safe startup recovery (marking stale `active` goals as
//! `paused(server_restarted)` without replaying side-effectful turns), and explicit admin resume.

use std::sync::Arc;

use an0_storage::{
    AgentTaskRow, An0Db, EventCategory, EventSeverity, GoalTaskCreate, GoalTaskTransition,
    NewSystemEvent, StorageError, SystemEventBus,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalPhase {
    Active,
    Paused,
    Blocked,
    Complete,
}

impl GoalPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Blocked => "blocked",
            Self::Complete => "complete",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "paused" | "waiting" => Self::Paused,
            "blocked" | "failed" => Self::Blocked,
            "complete" | "completed" => Self::Complete,
            _ => Self::Active,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalTriggerSource {
    User,
    SystemEvent,
    Schedule,
}

impl GoalTriggerSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::SystemEvent => "system_event",
            Self::Schedule => "schedule",
        }
    }
}

#[derive(Clone)]
pub struct GoalManager {
    db: Arc<An0Db>,
    event_bus: Option<Arc<SystemEventBus>>,
}

impl GoalManager {
    pub fn new(db: Arc<An0Db>, event_bus: Option<Arc<SystemEventBus>>) -> Self {
        Self { db, event_bus }
    }

    /// Create a new recoverable goal task with CAS version 1.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_goal(
        &self,
        task_id: &str,
        user_id: &str,
        group_id: Option<&str>,
        objective: &str,
        risk_level: &str,
        max_goal_rounds: i64,
        trigger: GoalTriggerSource,
    ) -> Result<AgentTaskRow, StorageError> {
        self.db
            .create_goal_task(GoalTaskCreate {
                task_id,
                user_id,
                group_id,
                objective,
                risk_level,
                max_goal_rounds: max_goal_rounds.clamp(1, 50),
                trigger_source: trigger.as_str(),
                plan_json: None,
                scene_id: None,
            })
            .await?;
        self.db
            .get_agent_task(task_id)
            .await?
            .ok_or_else(|| StorageError::OptimisticLockConflict {
                task_id: task_id.to_string(),
            })
    }

    /// Advance a goal by one round with CAS version verification.
    /// Automatically transitions to `blocked(max_rounds_exceeded)` if `rounds_started >= max_goal_rounds`.
    pub async fn begin_next_round(
        &self,
        task: &AgentTaskRow,
        checkpoint_messages_json: Option<&str>,
    ) -> Result<AgentTaskRow, StorageError> {
        let next_round = task.rounds_started + 1;
        if next_round > task.max_goal_rounds {
            self.db
                .transition_goal_task_cas(GoalTaskTransition {
                    task_id: &task.task_id,
                    expected_version: task.version,
                    goal_phase: GoalPhase::Blocked.as_str(),
                    rounds_started: task.rounds_started,
                    summary: task.summary.as_deref(),
                    last_observation: task.last_observation.as_deref(),
                    blocked_reason_code: Some("max_rounds_exceeded"),
                    blocked_reason_message: Some("达到 Goal 最大轮次上限，已安全中止"),
                    checkpoint_messages_json,
                    plan_json: None,
                })
                .await?;
        } else {
            self.db
                .transition_goal_task_cas(GoalTaskTransition {
                    task_id: &task.task_id,
                    expected_version: task.version,
                    goal_phase: GoalPhase::Active.as_str(),
                    rounds_started: next_round,
                    summary: task.summary.as_deref(),
                    last_observation: task.last_observation.as_deref(),
                    blocked_reason_code: None,
                    blocked_reason_message: None,
                    checkpoint_messages_json,
                    plan_json: None,
                })
                .await?;
        }
        self.db
            .get_agent_task(&task.task_id)
            .await?
            .ok_or_else(|| StorageError::OptimisticLockConflict {
                task_id: task.task_id.clone(),
            })
    }

    /// Mark a goal as paused (recoverable) with an explicit reason code & checkpoint.
    pub async fn pause_goal(
        &self,
        task: &AgentTaskRow,
        reason_code: &str,
        reason_message: &str,
        checkpoint_messages_json: Option<&str>,
    ) -> Result<AgentTaskRow, StorageError> {
        self.pause_goal_with_snapshot(
            task,
            reason_code,
            reason_message,
            task.summary.as_deref(),
            task.last_observation.as_deref(),
            checkpoint_messages_json,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn pause_goal_with_snapshot(
        &self,
        task: &AgentTaskRow,
        reason_code: &str,
        reason_message: &str,
        summary: Option<&str>,
        last_observation: Option<&str>,
        checkpoint_messages_json: Option<&str>,
        plan_json: Option<&str>,
    ) -> Result<AgentTaskRow, StorageError> {
        self.db
            .transition_goal_task_cas(GoalTaskTransition {
                task_id: &task.task_id,
                expected_version: task.version,
                goal_phase: GoalPhase::Paused.as_str(),
                rounds_started: task.rounds_started,
                summary,
                last_observation,
                blocked_reason_code: Some(reason_code),
                blocked_reason_message: Some(reason_message),
                checkpoint_messages_json,
                plan_json,
            })
            .await?;
        self.db
            .get_agent_task(&task.task_id)
            .await?
            .ok_or_else(|| StorageError::OptimisticLockConflict {
                task_id: task.task_id.clone(),
            })
    }

    pub async fn get_goal(&self, task_id: &str) -> Result<Option<AgentTaskRow>, StorageError> {
        self.db.get_agent_task(task_id).await
    }

    pub async fn list_goals(
        &self,
        user_id: Option<&str>,
        phase_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentTaskRow>, StorageError> {
        self.db.list_goal_tasks(user_id, phase_filter, limit).await
    }

    pub async fn cancel_goal(
        &self,
        task_id: &str,
        reason_message: &str,
    ) -> Result<AgentTaskRow, StorageError> {
        let task = self
            .db
            .get_agent_task(task_id)
            .await?
            .ok_or_else(|| StorageError::OptimisticLockConflict {
                task_id: task_id.to_string(),
            })?;
        self.db
            .transition_goal_task_cas(GoalTaskTransition {
                task_id: &task.task_id,
                expected_version: task.version,
                goal_phase: GoalPhase::Blocked.as_str(),
                rounds_started: task.rounds_started,
                summary: task.summary.as_deref(),
                last_observation: task.last_observation.as_deref(),
                blocked_reason_code: Some("cancelled_by_admin"),
                blocked_reason_message: Some(reason_message),
                checkpoint_messages_json: None,
                plan_json: None,
            })
            .await?;
        self.db
            .get_agent_task(task_id)
            .await?
            .ok_or_else(|| StorageError::OptimisticLockConflict {
                task_id: task_id.to_string(),
            })
    }

    /// Persist a round's checkpoint messages and optional TodoState JSON while keeping phase `active`.
    pub async fn save_round_checkpoint(
        &self,
        task: &AgentTaskRow,
        summary: Option<&str>,
        last_observation: Option<&str>,
        checkpoint_messages_json: Option<&str>,
        plan_json: Option<&str>,
    ) -> Result<AgentTaskRow, StorageError> {
        self.db
            .transition_goal_task_cas(GoalTaskTransition {
                task_id: &task.task_id,
                expected_version: task.version,
                goal_phase: task.goal_phase.as_str(),
                rounds_started: task.rounds_started,
                summary,
                last_observation,
                blocked_reason_code: task.blocked_reason_code.as_deref(),
                blocked_reason_message: task.blocked_reason_message.as_deref(),
                checkpoint_messages_json,
                plan_json,
            })
            .await?;
        self.db
            .get_agent_task(&task.task_id)
            .await?
            .ok_or_else(|| StorageError::OptimisticLockConflict {
                task_id: task.task_id.clone(),
            })
    }

    /// Explicitly resume a paused goal (e.g. after server restart) via CAS.
    pub async fn resume_goal(&self, task_id: &str) -> Result<AgentTaskRow, StorageError> {
        let task = self
            .db
            .get_agent_task(task_id)
            .await?
            .ok_or_else(|| StorageError::OptimisticLockConflict {
                task_id: task_id.to_string(),
            })?;
        if GoalPhase::parse(&task.goal_phase) != GoalPhase::Paused {
            return Err(StorageError::OptimisticLockConflict {
                task_id: task_id.to_string(),
            });
        }
        self.db
            .transition_goal_task_cas(GoalTaskTransition {
                task_id: &task.task_id,
                expected_version: task.version,
                goal_phase: GoalPhase::Active.as_str(),
                rounds_started: task.rounds_started,
                summary: task.summary.as_deref(),
                last_observation: task.last_observation.as_deref(),
                blocked_reason_code: None,
                blocked_reason_message: None,
                checkpoint_messages_json: None,
                plan_json: None,
            })
            .await?;
        self.db
            .get_agent_task(task_id)
            .await?
            .ok_or_else(|| StorageError::OptimisticLockConflict {
                task_id: task_id.to_string(),
            })
    }

    /// Mark a goal as complete (terminal) with CAS verification.
    pub async fn complete_goal(
        &self,
        task: &AgentTaskRow,
        summary: &str,
        last_observation: Option<&str>,
    ) -> Result<AgentTaskRow, StorageError> {
        self.complete_goal_with_snapshot(task, summary, last_observation, None, None)
            .await
    }

    pub async fn complete_goal_with_snapshot(
        &self,
        task: &AgentTaskRow,
        summary: &str,
        last_observation: Option<&str>,
        checkpoint_messages_json: Option<&str>,
        plan_json: Option<&str>,
    ) -> Result<AgentTaskRow, StorageError> {
        self.db
            .transition_goal_task_cas(GoalTaskTransition {
                task_id: &task.task_id,
                expected_version: task.version,
                goal_phase: GoalPhase::Complete.as_str(),
                rounds_started: task.rounds_started,
                summary: Some(summary),
                last_observation,
                blocked_reason_code: None,
                blocked_reason_message: None,
                checkpoint_messages_json,
                plan_json,
            })
            .await?;
        self.db
            .get_agent_task(&task.task_id)
            .await?
            .ok_or_else(|| StorageError::OptimisticLockConflict {
                task_id: task.task_id.clone(),
            })
    }

    /// Startup recovery: transitions all stale `active` goals to `paused(server_restarted)`
    /// and emits a notification into `events.db` for admin awareness.
    pub async fn recover_on_startup(&self) -> Result<Vec<AgentTaskRow>, StorageError> {
        let paused = self.db.pause_stale_active_goals_on_startup().await?;
        if !paused.is_empty()
            && let Some(ref bus) = self.event_bus
        {
            let ids: Vec<&str> = paused.iter().map(|r| r.task_id.as_str()).collect();
            let _ = bus.emit(
                NewSystemEvent::new(
                    EventCategory::System,
                    EventSeverity::Warn,
                    "goal-recovery",
                    format!(
                        "服务重启检测到 {} 个未完成 Goal 任务，已安全置为 paused(server_restarted)，等待管理员确认续跑或关闭",
                        paused.len()
                    ),
                )
                .with_dedup_key("goal:startup_paused")
                .with_payload(json!({ "task_ids": ids })),
            );
        }
        Ok(paused)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn startup_recovery_pauses_active_goals_and_cas_resume_works() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(An0Db::open(dir.path().join("an0.db")).unwrap());
        let bus = SystemEventBus::open_in_memory().unwrap();
        let mgr = GoalManager::new(Arc::clone(&db), Some(Arc::clone(&bus)));

        let g = mgr
            .start_goal(
                "goal-1",
                "admin-1",
                None,
                "巡检磁盘并整理日志",
                "low",
                2,
                GoalTriggerSource::User,
            )
            .await
            .unwrap();
        assert_eq!(g.goal_phase, "active");
        assert_eq!(g.version, 1);

        let g = mgr
            .begin_next_round(&g, Some(r#"[{"role":"user","text":"step1"}]"#))
            .await
            .unwrap();
        assert_eq!(g.rounds_started, 1);
        assert_eq!(g.version, 2);

        // Simulate server restart
        let recovered = mgr.recover_on_startup().await.unwrap();
        assert_eq!(recovered.len(), 1);
        let reloaded = db.get_agent_task("goal-1").await.unwrap().unwrap();
        assert_eq!(reloaded.goal_phase, "paused");
        assert_eq!(
            reloaded.blocked_reason_code.as_deref(),
            Some("server_restarted")
        );

        // Stale CAS version must fail
        let stale_err = mgr.complete_goal(&g, "stale", None).await;
        assert!(matches!(
            stale_err,
            Err(StorageError::OptimisticLockConflict { .. })
        ));

        // Explicit admin resume succeeds
        let resumed = mgr.resume_goal("goal-1").await.unwrap();
        assert_eq!(resumed.goal_phase, "active");
        assert_eq!(resumed.blocked_reason_code, None);

        // Round 2 succeeds, round 3 hits max_goal_rounds=2 -> blocked
        let r2 = mgr.begin_next_round(&resumed, None).await.unwrap();
        assert_eq!(r2.rounds_started, 2);
        assert_eq!(r2.goal_phase, "active");

        let r3 = mgr.begin_next_round(&r2, None).await.unwrap();
        assert_eq!(r3.goal_phase, "blocked");
        assert_eq!(
            r3.blocked_reason_code.as_deref(),
            Some("max_rounds_exceeded")
        );
    }
}
