---
name: autonomous-hub
description: 编排 AN0 自治中枢能力：只读探索子代理（subagent_explore）、宿主持久化日程调度（schedule_*）、跨重启可恢复长目标（goal_*）与审批制经验教训沉淀（lesson_*）。
triggers:
  - 子代理
  - 并行调研
  - 只读探索
  - 定时任务
  - 日程
  - 提醒我
  - 每天巡检
  - cron
  - 长期目标
  - 续跑目标
  - 恢复目标
  - /goal
  - 经验教训
  - 审批经验
  - 沉淀经验
tools:
  - subagent_explore
  - schedule_create
  - schedule_list
  - schedule_edit
  - schedule_delete
  - goal_create
  - goal_list
  - goal_resume
  - goal_cancel
  - lesson_propose
  - lesson_list
  - lesson_review
priority: 92
audience: master
---
自治中枢四大能力使用规范（仅限管理员）：

1. **只读探索子代理 (`subagent_explore`)**：
   - 当需要同时翻查多个代码目录、长日志或跨模块定位根因，且不希望大量中间检索结果撑爆主上下文时调用 `subagent_explore`。
   - 子代理运行于严格隔离的只读沙箱（`SandboxMode::ReadOnly`，最大深度 `max_depth = 1`，严禁递归与任何写操作），返回 ≤4000 字精炼结论与文件路径/行号引用。

2. **持久化日程调度 (`schedule_create` / `schedule_list` / `schedule_edit` / `schedule_delete`)**：
   - 支持六种规则：`after`（如 `30m`）、`at`（`YYYY-MM-DD HH:MM` 或 RFC3339）、`every`（≥60s）、`daily`（`HH:MM`）、`weekly`（`Mon 09:00`）、`cron`（5 字段 + 显式时区，默认 `Asia/Shanghai`）。
   - 默认 `read_only=true`，到点后由宿主 `ScheduleService` 驱动只读 `NativeAgentEngine` 执行并将结果写入管理员对话流（`source="schedule_task"`）与 `events.db`。设置 `read_only=false` 属于高风险操作，需管理员显式批准。
   - 查询现有日程及最近回执用 `schedule_list`，启停/修改用 `schedule_edit`，删除用 `schedule_delete`。

3. **跨重启可恢复长目标 (`goal_create` / `goal_list` / `goal_resume` / `goal_cancel`)**：
   - 多轮复杂任务或 `/goal <目标>` 可通过 `goal_create` 持久化到 `agent_tasks`，每轮结束自动保存检查点与 `TodoState` 清单。
   - 服务重启后未完成目标会安全置为 `paused(server_restarted)`；管理员可通过 `goal_list` 查看并用 `goal_resume`（或 `/goal resume`）恢复上下文与清单继续推进，不再需要时用 `goal_cancel` 关闭。

4. **审批制经验教训 (`lesson_propose` / `lesson_list` / `lesson_review`)**：
   - 排查完典型故障或沉淀团队规范时，先用 `lesson_propose` 提交提案（初始状态 `proposed`，未批准前不会注入上下文）。
   - 仅在管理员通过 `lesson_review(decision="approve")` 批准后，后续相关对话才会在动态 `<system-reminder>` 中自动召回 Top-3 并累加 `hit_count`；过时或错误条目应及时 `reject` 或 `retire`。
