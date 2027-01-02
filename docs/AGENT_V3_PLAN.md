# AN0 Agent v3 现状审计、横向评估与分阶段演进规划

> **制定时间**：2027-01-02（Asia/Shanghai）  
> **审计基线**：服务端 `AN0`（`an0-rust @ 8803c24`，14 Crates / 127 `.rs` 文件 / ~88.9k LOC，生产部署于 `Fedora-Yui`）+ 移动端 `AN0-APP`（`main @ 86e7a78` / `v0.9.2 Build 77`，62 `.kt` 文件 / ~44.0k LOC）  
> **前序文档**：[ROADMAP.md](ROADMAP.md)、[AGENT_V2_PLAN.md](AGENT_V2_PLAN.md)  
> **文档定位**：本文档基于对全部 13.3 万行源码的逐链路实证审计（不以提交日志或孤立单测代替端到端现状），给出 AN0 当前 Agent 能力的客观水平评估，并确立后续按序落地的 **Phase V3-0 至 Phase V3-5** 唯一权威开发蓝图。

---

## 1. 当前开发进度真实盘点（Ground-Truth 审计）

按「**✅ 已端到端跑通生产** / **⚠️ 已接入但存在实锤缺陷** / **🚧 仅模块骨架未接入主链路**」三级口径盘点全部子系统：

### 1.1 总览状态矩阵

| 领域 | 模块 / 能力 | 真实状态 | 源码实证与现状说明 |
|---|---|---|---|
| **核心底座 (M0–M4)** | 单二进制 Rust 服务端、4 库 SQLite、75.9 万向量 int8 并行索引、多模型组容灾与冷却、`an0` CLI 一键部署 | ✅ **已跑通生产** | `Fedora-Yui` `systemd` + SELinux Enforcing 稳定运行；已修复 `get_all_user_ids` 表名缺陷 |
| **运维可观测 (Phase 1)** | `events.db` 系统事件总线、`system_events_query`、移动端系统事件页与告警推送 | ✅ **已跑通生产** | 服务端采集 + `AN0-APP` `AdminSystemEventsScreen` 完整闭环 |
| **移动工作区 (Phase 3)** | 受限工作区流式分块上传/下载、SHA-256 校验、聊天附件 | ⚠️ **基本跑通（含 64 MiB 限制与路径 Bug）** | 当前受限于 64 MiB 硬上限且客户端整文件读入内存；另删除文件返回 `.an0_mobile_io/<owner>/...` 与列表相对路径不一致，导致已选聊天附件未自动清理 |
| **QQ 渠道 (Phase 2)** | `ChannelPlugin` 网关 + 外置 QQ 插件 + 云崽双向适配器 | ✅ **Phase V3-0.5 已彻底剥离** | `an0-server` 本体零 QQ 代码；QQ 插件与技能迁入 `plugins/`（默认 `enabled: false`）；独立仓库 `AN0-Yunzai-Adapter` 已通过跨语言双向联调 |
| **Agent v2 · Stage A** | 12K 失明修复、`ObservedStateGate`、`workspace_write`、`apply_patch`、`SpillStore`、`todo_write`、`skill_read`、`RepeatToolReminder` | ⚠️ **多数跑通（4 处缺陷）** | 详见 §1.2：`batch.rs` 下标越界 Panic、`<system-reminder>` 双重嵌套、`workspace_verify` 超时 fail-open、FTS5 中文分词与权限/去重漏洞 |
| **Agent v2 · Stage B** | `an0-llm` 原生 Function Calling、`NativeAgentEngine` 单循环、`PolicyProfile`、Cache-Safe 前缀、Keyless Replay | ⚠️ **移动端默认跑通（3 处缺陷）** | 移动端默认 `auto` 已走 `NativeAgentEngine`；存在 `enabled_tools_for_mobile` 硬编码过滤黑洞、`PendingSubmissionGuard` 双倍计数跨审批持槽、QQ 渠道未切入 |
| **Agent v2 · Stage C** | 上下文剪枝/压缩与溢出自愈、`JobRegistry`/`job_*`、OS 沙箱、`deliverables`/`present_file` | ⚠️ **部分跑通（5 处严重断层）** | ① 溢出自愈因 `suppress_error_details: true` 在移动端完全失效；② `job_*` 与 `present_file` 在移动端不可见；③ `Landlock` 为空壳仅 `bwrap` 生效且把 `data_dir` 设为可写；④ `shell_session`/`workspace_verify` 绕过沙箱；⑤ `chat.rs` 丢弃结构化 `workspace_changes` |
| **Agent v2 · Stage D** | `GoalManager`、`EventTriageWorker`、`SubagentExplorer`、`ScheduleService`、`episodic_lessons`、中文 FTS5 混合检索 | ✅ **Phase V3-1 已全链路落地** | `subagent_explore`、`schedule_*` + 真实执行回调、工具驱动只读 `EventTriageWorker`、`GoalManager` + `/goal`、`lesson_*` 自动召回及中文 `trigram` FTS5+Vector 混合检索均已端到端贯通（`PlanMode`/`ask_user_question` 留待 Phase V3-3 联动 `AN0-APP v0.10`） |

### 1.2 审计实锤的 12 项 P0 级隐患与接线断层

> **核心教训**：Stage C/D 阶段大量能力止步于「模块代码 + 独立 mock 单测」，缺少跨 Crate 的端到端集成测试，导致多个高严重度断层绕过了 CI。

| 编号 | 严重度 | 问题摘要 | 精确代码位置 | 实际后果 |
|---|---|---|---|---|
| **B-01** | **P0 Panic** | 多工具同轮部分前置拦截触发数组越界 Panic | `crates/an0-agent/src/batch.rs:83,152,184`<br>`crates/an0-agent/src/native_engine.rs:817` | 同轮调用 `[T0, T1]` 时若 `T0` 在前置校验/拒审/JSON 畸形被拦，`T1` 带 `index=1` 进入长度为 1 的 `ordered`，直接线程 Panic |
| **B-02** | **P0 失效** | 移动端上下文溢出自愈 100% 死代码 | `crates/an0-mobile-ws/src/handlers/chat.rs:2410`<br>`crates/an0-llm/src/client.rs:2169-2197`<br>`crates/an0-agent/src/native_engine.rs:394` | `suppress_error_details: true` 把上游错误改写为通用中文容灾提示，`is_context_overflow_error()` 永远无法匹配，还会把全组模型打入冷却 |
| **B-03** | **P0 黑洞** | 移动端 `enabled_tools_for_mobile` 屏蔽 6 个内置工具 + 全部 MCP 工具 | `crates/an0-agent/src/intent.rs:365-413`<br>`crates/an0-tools/src/registry.rs:42-65` | `job_list` / `job_output` / `job_kill` / `present_file` / `enter_worktree` / `exit_worktree` 及全部 `mcp__*` 对移动端完全不可见且被作用域拒绝 |
| **B-04** | **P0 安全** | `WorkspaceWrite` 沙箱把 `data_dir` 设为可写 + `Landlock` 空壳 + `tmux`/`verify` 绕过 | `crates/an0-tools/src/shell.rs:297-305,674`<br>`crates/an0-tools/src/sandbox.rs:163-250`<br>`crates/an0-tools/src/workspace.rs:2007` | 沙箱内命令可读写/破坏 `an0.db` 与 `account.db`；无 `bwrap` 时即使内核支持 Landlock 也直接不可用；`shell_session` 与 `cargo check`/`gradlew` 完全无沙箱 |
| **B-05** | **P0 安全** | `mcp__*` / `job_kill` / `exit_worktree` 默认 `ToolRisk::Low` 绕过审批 | `crates/an0-tools/src/shell_safety.rs:796-845`<br>`crates/an0-agent/src/approval.rs:13-23` | 一旦开放可见性，外部写操作 MCP 工具或强删分支的 `exit_worktree` 在 `ask`/`auto` 模式下均无审批确认 |
| **B-06** | **P0 数据** | 启动 Goal 恢复误篡改旧版已完成任务 | `crates/an0-storage/src/an0_db.rs:1857,3303` | `WHERE status = 'active' OR goal_phase = 'active'` 会把所有旧引擎已完成但 `goal_phase` 默认 `'active'` 的记录改成 `paused` |
| **B-07** | **P0 空转** | Stage D 五大子系统未接通生产主链路 | `crates/an0-server/src/main.rs:347,583,596`<br>`crates/an0-agent/src/{triage,subagent,schedule,plan_mode}.rs`<br>`crates/an0-mobile-ws/src/conn.rs:146` | `ScheduleService` 以 `on_fire=None` 空转且无 `schedule_*` 工具；`EventTriageWorker` 不调用任何工具；`SubagentExplorer` 无 `Tool` 包装；`GoalManager` 启动即丢弃；`episodic_lessons` 零调用；`conn.rs` 虚报 `structured_interaction: true` 而处理函数是空回显桩 |
| **B-08** | **P1 安全/正确性** | FTS5 混合检索中文分词失效、RRF 合并失败与权限越界 | `crates/an0-storage/src/an0_db.rs:3370-3422`<br>`crates/an0-tools/src/memory_tools.rs:362-490`<br>`crates/an0-vector/src/engine.rs:838-886` | `unicode61` 无法切分连续中文；索引原始 JSON `parts`；`scope="all"`/`group` 泄露跨用户或私聊记录；带 header 的向量文本与纯文本 FTS 无法按前 120 字去重；聊天自动召回未启用 FTS5 |
| **B-09** | **P1 正确性** | `MCP` 协议不合规 & `SpillStore` 目录错位 | `crates/an0-tools/src/mcp.rs:116-237,300,355` | stdio 每次调用新建并强杀进程、缺 `initialize` 握手；HTTP 无 Session/SSE/SSRF 校验；`Box::leak` 内存泄漏；spill 写死 `"private"` 作用域导致 `workspace_read` 拒读 |
| **B-10** | **P1 正确性** | `workspace_verify` 超时 fail-open + `auto_verify` 多文件只验 1 个 + `enter_worktree` 不切目录 | `crates/an0-tools/src/workspace.rs:2307-2503`<br>`crates/an0-agent/src/native_engine.rs:445`<br>`crates/an0-tools/src/worktree.rs:173-196` | 校验超时或工具缺失返回 `ok: true`；单轮改多文件仅校验首文件；`enter_worktree` 仅建目录不切换会话根 |
| **B-11** | **P1 并发/协议** | Native 并发槽双倍计数违背红线 #5 + `AN0-APP` 协议小错位 | `crates/an0-mobile-ws/src/handlers/chat.rs:2377`<br>`crates/an0-mobile-ws/src/handlers/workspace_io.rs:994`<br>`AN0-APP/.../AnoViewModel.kt:5627,6251` | 180s 审批期间占用上游并发槽且每次 LLM 重复计数；删文件附件不清理；`SyncActiveTaskInfo.started_at` 字段不存在；远端订阅任务丢失 `chat.progress` |
| **B-12** | **P1 渠道** | QQ 渠道仍 100% 跑旧版 `AgentEngine` | `crates/an0-channel/src/pipeline.rs:149,856,1188` | 仍用文本 JSON 模拟工具调用（4–6 次 LLM/轮），每轮临时 `JobRegistry` 导致后台任务孤儿化 |

---

## 2. AN0 Agent 能力全面剖析与横向对标

### 2.1 与当下主流 Agent 的 8 维度量化对比

对标对象：**Antigravity**（全栈自主编码/浏览器/多代理系统）、**OpenAI Codex**（强推理工程代理/云端并行沙箱）、**Cursor**（IDE 深度上下文/代码索引/极速编辑）、**Claude Code**（终端原生 Agentic Loop / 精准上下文 / Plan Mode / MCP / Subagent）。

| 评估维度 | AN0（当前真实水平） | Antigravity | Codex | Cursor | Claude Code | 核心差距一句话总结 |
|---|---:|---:|---:|---:|---:|---|
| **1. 核心执行循环与长程稳定性** | **6.5 / 10** | 9.2 | 9.2 | 8.5 | 9.5 | AN0 已跨过原生 FC 门槛，但受限于默认 8 步浅循环、无显式 Prompt Cache API 及 B-01/B-02 缺陷，难以稳跑 30–100 步深水区任务 |
| **2. 代码理解、搜索与精确编辑** | **4.5 / 10** | 9.2 | 9.3 | 9.6 | 9.2 | **AN0 最大短板**：无 LSP/AST 符号语义导航、无模糊容错 patch/重命名/统一 diff、伪 glob 搜索、2 MiB 硬顶、`verify` 缺增量诊断 |
| **3. 沙箱隔离、权限治理与可回滚** | **7.5 / 10** | 8.5 | 9.2 | 8.0 | 8.8 | AN0 多租户/SSRF/软链/跨端审批底子极好，但 `bwrap` 缺断网与敏感目录遮蔽、误放开 `data_dir`、缺每步文件 Checkpoint 一键撤回 |
| **4. 工具生态、浏览器与 MCP** | **4.5 / 10** | 9.5 | 8.5 | 8.8 | 9.2 | 浏览器仅 900ms 静态抽文本（无点击/表单/截图）；MCP 协议不合规且在移动端完全不可达 |
| **5. 人机协作与客户端交互体验** | **7.0 / 10** | 9.2 | 8.3 | 9.4 | 8.8 | **AN0 独特亮点**：原生 Android 移动端随时随地操控；但缺 Plan Mode 评审卡、结构化多选提问、代码 Diff 交付卡与 TaskHub 面板 |
| **6. 多代理编排与后台自治** | **3.5 / 10** | 9.3 | 8.8 | 7.8 | 8.6 | `Goal` / `Subagent` / `Schedule` / `Triage` 模块已写但几乎全未接通主链路，当前实战自治度接近零 |
| **7. 跨会话长期记忆与个人中枢** | **8.5 / 10** | 7.0 | 6.2 | 6.5 | 6.8 | **AN0 核心护城河**：75.9 万本地向量毫秒检索 + 多端（手机/QQ）共享记忆 + 定时画像 + 24/7 常驻事件总线，远超单仓 Coding Agent |
| **8. 评测门禁与可观测性** | **6.0 / 10** | 9.0 | 9.2 | 8.5 | 8.8 | 有完整无截断日志与 8 组 Keyless Replay，但缺少覆盖真实端到端路径与复杂多步任务的量化 Benchmark |
| **综合工程地基分** | **8.0 / 10** | — | — | — | — | 纯 Rust 零外依、四库存储、双端自研架构在自托管 Agent 中属第一梯队 |
| **综合 Agent 实战能力分** | **5.8 / 10** | **9.1** | **8.8** | **8.7** | **8.9** | **定性结论：处于「现代原生 ReAct 架构的 v2.0 Alpha 期」，距主流前沿约 1.5 代** |

### 2.2 深度剖析：AN0 真正强在哪、弱在哪？

1. **绝不能丢弃的差异化护城河（不要把 AN0 做成另一个平庸的命令行 Coding Agent）**：
   - **7×24 自托管个人中枢**：单二进制常驻 `Fedora-Yui`，承载私有记忆、家庭/个人服务器运维、多渠道消息融合（`AN0-APP` + NapCat + QQ 官方 Bot）；
   - **多端原生移动优先体验**：在手机上直接流式看 AI 思考过程、接收高优主机告警、传大文件给服务器、远程点选审批高危命令——这是 Cursor/Claude Code/Codex 天生覆盖不到的高频场景；
   - **多模型容灾与零锁定**：不受单一厂商绑定，自动按组容灾、供应商沉底与冷却。

2. **导致「体感不够聪明、复杂任务容易卡壳」的四个根因**：
   - **根因一：接线断层（"写完模块 ≠ 能力上线"）**。大量 Stage C/D 工作停在单测里，模型实际看不见 `job_*` / `present_file` / `worktree` / `mcp__*` / `subagent_explore` / `schedule_*`，溢出自愈也被脱敏层悄悄掐断。
   - **根因二：代码与宿主感知分辨率太低**。主流 Agent 改代码时靠 LSP 诊断 + 模糊容错 Patch + 原子回滚，1–2 步就能精准定位并安全落盘；AN0 靠精确子串匹配 + 全量 `cargo check` + 静态网页抽字，稍微复杂的多文件改动或网页排查就会反复碰壁。
   - **根因三：手机端缺少“低打字成本的高带宽交互”**。移动端最怕长段打字澄清需求和盲审复杂改动；缺少 `ask_user_question` 选项卡、Plan Mode 计划审批卡、代码 Diff 与一键撤回，让用户在手机上不敢放手让 AN0 干重活。
   - **根因四：缺少真异步与真自治闭环**。定时巡检不能真跑只读工具、日程调度器没有执行引擎、长目标不能跨重启续跑，导致 AN0 仍是“问一句动一下”的被动问答助手，而非主动值守的个人中枢。

---

## 3. Agent v3 五条强制工程铁律

从本规划开始，**严禁再出现「孤岛模块」**。所有阶段验收必须同时满足以下五条铁律：

1. **端到端闭环铁律（No Unwired Islands）**：任何新工具、子系统或协议帧，必须走通 `Storage/Tools/Agent → MobileWS & Channel → Server → Client` 完整调用链才算完成；绝不允许只合并“仅供单测调用的模块”或虚报未实现的 `server.hello.features` 标志。
2. **默认最小权限与安全红线不退让**：所有新增外部工具（`mcp__*`）、破坏性动作（`job_kill`、`exit_worktree --force`）默认 `ToolRisk::Medium/High` 走审批门控；沙箱必须 Fail-Closed 且严禁把 `data_dir` / 凭据目录暴露给被控命令。
3. **跨层集成门禁必覆盖**：每个缺陷修复与新特性必须补写**跨真实组件**的集成测试（使用真实 `ToolRegistry`、`PolicyProfile`、`AiClient`、`MobileWsServer` 或 `ChannelRouter`），严禁用跳过关键中间层的 mock 掩盖线上问题。
4. **单数据源工具注册**：废除 `enabled_tools_for_mobile()` 这种易漏更新的手工硬编码长列表，工具可见性、角色授权、风险分级与审批预览统一从声明式元数据/注册表推导。
5. **配置即生效、模板必同步**：`models_config.yaml` / `mcp.yaml` 中声明的每一个配置项必须有真实的生产消费路径，并同步更新 `config_template/` 与 `docs/`。

---

## 4. 分阶段演进规划（Phase V3-0 → Phase V3-5）

```mermaid
flowchart LR
  P0["Phase V3-0\n止血清债与全链路贯通\n(P0 · 已完成)"]
  P05["Phase V3-0.5\n通道插件化剥离 + 云崽双向适配器\n(P0 · 已完成)"]
  P1["Phase V3-1\nStage D 真落地与自治闭环\n(P0 · 已完成)"]
  P2["Phase V3-2\n代码智能与可回滚编辑引擎\n(P1 · 容错Patch/Checkpoint/LSP)"]
  P3["Phase V3-3\n移动端协作升维 v0.10\n(P1 · 提问卡/Plan/Diff/TaskHub)"]
  P4["Phase V3-4\n真 MCP + Prompt Cache + 交互浏览器\n(P2 · 降本/生态/主动操控)"]
  P5["Phase V3-5\n量化评测基准与受控 RSI L1/L2\n(P3 · Eval/复盘/影子PR/多机)"]

  P0 --> P05
  P05 --> P1
  P05 --> P2
  P1 --> P3
  P2 --> P3
  P1 --> P4
  P2 --> P5
  P3 --> P5
  P4 --> P5
```

---

### Phase V3-0：止血清债、安全加固与全链路贯通（P0，首要执行）

> **阶段目标**：不堆新概念，先彻底清零 §1.2 审计出的 12 项 P0/P1 隐患，让现有 13.3 万行代码 100% 稳定、安全、无断层运转。  
> **预期跃迁**：综合能力分 **5.8 → 7.0**（消除崩溃、恢复自愈、解锁隐藏工具、封堵沙箱漏洞）。

#### 0.1 修复致命运行时与引擎核心缺陷
- **修复 `batch.rs` 下标越界 Panic**（[batch.rs](../crates/an0-agent/src/batch.rs)、[native_engine.rs](../crates/an0-agent/src/native_engine.rs)）：
  - `execute_tool_batch` 内部按切片位置 `slot_idx = 0..calls.len()` 索引 `ordered`，保留 `BatchToolCall.index` 仅作为调用方关联键，彻底杜绝部分前置拦截引发 Panic。
- **修复移动端上下文溢出自愈死代码**（[types.rs](../crates/an0-llm/src/types.rs)、[client.rs](../crates/an0-llm/src/client.rs)、[native_engine.rs](../crates/an0-agent/src/native_engine.rs)、[chat.rs](../crates/an0-mobile-ws/src/handlers/chat.rs)）：
  - 在 `LlmError` 增加结构化 `ContextLengthExceeded { raw_message: String }` 变体；
  - `AiClient` 收到上游上下文溢出 400 时直接返回 `LlmError::ContextLengthExceeded`，**不把该模型/整组打入冷却**，也不受 `suppress_error_details: true` 抹除影响；
  - `NativeAgentEngine` 捕获该变体后执行激进剪枝/平衡压缩并当步透明重试（上限 2 次），彻底失败时再向前端输出脱敏友好提示。
- **修复其他引擎细节缺陷**：
  - `native_engine.rs`：时间预算保底对齐为 `FINAL_REPLY_RESERVE_MS.min(total_ms / 4)`；消除 `RepeatToolReminder` / `TodoState` 的 `<system-reminder>` 双重嵌套；将 `auto_verify_attempted: bool` 改为 `verified_paths_rev: HashMap<PathBuf, u64>`，支持单轮多文件与二次修改后的精准校验；默认最大步数按场景放宽（`AdminDirect` 默认支持 `16` 步 / `48` 次工具调用，可配）；
  - `client.rs`：`SseToolCallAssembler` 修复无 `index` 分片时错误递增槽位及 `extra_content` 覆盖问题；
  - `workspace.rs`：`workspace_verify` 在子进程超时或执行错误时返回 `ok: false, verified: false`（严禁 Fail-Open），仅当目标语言检查器确实未安装时明确标 `status: "skipped_tool_missing"` 且不冒充 `verified: true`；
  - `an0_db.rs`：`pause_stale_active_goals_on_startup()` SQL 改为 `WHERE status = 'active' AND goal_phase = 'active'`，并一次性数据迁移把历史已终态任务（`status IN ('completed','failed','cancelled','waiting')`）的 `goal_phase` 修正对齐。

#### 0.2 彻底根治移动端工具黑洞与审批漏洞
- **声明式工具可见性与权限收口**（[registry.rs](../crates/an0-tools/src/registry.rs)、[intent.rs](../crates/an0-agent/src/intent.rs)、[policy.rs](../crates/an0-agent/src/policy.rs)）：
  - 在 `Tool` trait 补充默认元数据方法（如 `default_risk(&self, args) -> ToolRisk`、`mobile_admin_delegatable(&self) -> bool`），消除 `enabled_tools_for_mobile()` 易漏的手工 21 项硬编码；
  - 立刻向移动端管理员正确暴露 `job_list`、`job_output`、`job_kill`、`present_file`、`enter_worktree`、`exit_worktree` 及动态注册的 `mcp__*`（受 `agent_mcp_enabled` 开关控制）；
  - `memory_search` 在 `vector_memory.enabled == false` 时允许自动降级走 FTS5 只读检索。
- **补全安全审批门控**（[shell_safety.rs](../crates/an0-tools/src/shell_safety.rs)、[approval.rs](../crates/an0-agent/src/approval.rs)）：
  - `mcp__*` 工具默认按 `ToolRisk::Medium` 触发审批，仅当服务器配置显式将其列入 `read_only_tools` 白名单时降为 `Low`；
  - `job_kill`、`enter_worktree`、`exit_worktree`（`force=true` 或 `delete_branch=true` 为 `High`）全部纳入 `classify_tool_call_risk` 与 `ASK_APPROVAL_TOOLS`；
  - 修复 `build_approval_preview` 对 `config_manage` 读取 `action` 而非 `operation`；
  - 修复 `PresentFileTool` 调用 `resolve_path_input()` 支持相对工作区路径；修复 `SkillReadTool` 复用注入的 `Arc<SkillCatalog>` 缓存。

#### 0.3 沙箱真隔离与 `Worktree` 会话切换
- **封堵 `WorkspaceWrite` 沙箱漏洞**（[shell.rs](../crates/an0-tools/src/shell.rs)、[sandbox.rs](../crates/an0-tools/src/sandbox.rs)）：
  - **立即移除 `ctx.paths.data_dir` 的默认可写挂载**！改由沙箱分配独立会话私有临时目录 `<data_dir>/sandbox_tmp/<session>/`，并隔离数据库目录只读/不可写；
  - 为 `bwrap` 增强 `--unshare-pid`、环境变量白名单清洗（剔除上游 API Key / Bot Token 等进程环境变量）、屏蔽敏感目录（如 `config/` 仅在必要读取场景外遮蔽）；新增可选 `sandbox_allow_network` 开关（默认 `false` 用于 `ReadOnly`，按策略控制 `WorkspaceWrite`）；
  - 落实**真 Linux Landlock LSM 后端**（通过独立受限包装执行或明确无 `bwrap` 时的内核 Landlock 规则降级，确保文档与实现 100% 一致）；
  - `shell_session` (tmux) 强制检查 `SandboxMode`（`ReadOnly` 模式下硬拒绝写输入与创建会话）；`workspace_verify` 在 `WorkspaceWrite`/`ReadOnly` 下同样经沙箱执行（避免恶意 `build.rs` 逃逸）。
- **`enter_worktree` / `exit_worktree` 会话级根切换**（[worktree.rs](../crates/an0-tools/src/worktree.rs)、[protocol.rs](../crates/an0-tools/src/protocol.rs)）：
  - 在 `ToolContext` 引入 `Arc<RwLock<Option<WorktreeHandle>>>` 活跃工作树状态；`enter_worktree` 成功后自动将相对路径解析基准与 `shell_exec` 默认 cwd 切换至该 worktree，`exit_worktree` 后自动切回主工作区。

#### 0.4 工作区文件体积限制解除、双端并发/协议对齐与 QQ 渠道升代
- **取消工作区文件上传/下载固定体积上限（双端流式落盘）**（[workspace_io.rs](../crates/an0-mobile-ws/src/handlers/workspace_io.rs)、[constants.rs](../crates/an0-protocol/src/constants.rs)、`AN0-APP` `AnoSocket.kt` / `AnoViewModel.kt`）：
  - **服务端**：移除上传、下载与聊天附件解析中的 64 MiB 单文件与 256 MiB 全局硬上限；改为仅校验 `size_bytes > 0` 与目标卷**磁盘剩余空间安全水位保护**（如预留 ≥512 MiB 可用空间防止塞爆宿主机磁盘），全过程保持流式分块读写磁盘；
  - **移动端（`AN0-APP`）**：将上传与下载从整文件 `ByteArray` / `ByteArrayOutputStream` 内存缓冲重构为**真流式文件 I/O**（上传按分片流式读取源 `Uri` / 临时文件，下载直接写入缓存临时 `FileOutputStream` 并边写边算 SHA-256，完成后原子转存 `Downloads/AN0/`），彻底消除大文件 `OutOfMemoryError`，支持 GB 级文件稳定传输。
- **Mobile WS 与 `AN0-APP` 修复**：
  - 修复 `chat.rs:2377` 删除外层重复的 `PendingSubmissionGuard`，仅保留 `TrackedLlmBackend` 真实上游请求期间的持槽（严格遵守红线 #5）；
  - 暂将 `conn.rs:146` 的 `structured_interaction` 设为 `false`，待 Phase V3-3 真实实现后再开启；
  - 修复 `workspace_io.rs` 删除事件返回与列表一致的规范相对路径，修复 `AN0-APP` `SyncActiveTaskInfo` 字段映射与远端订阅任务的 `chat.progress` 透传。
- **QQ 渠道升级至 `NativeAgentEngine`**（[pipeline.rs](../crates/an0-channel/src/pipeline.rs)、[main.rs](../crates/an0-server/src/main.rs)）：
  - `ChannelRouter` 接入 `NativeAgentEngine`（遵循 `agent_engine_mode`，强制 `PolicyProfile::StrictChannel` 保留全部 QQ 群聊防误触红线）；
  - 替换为 `ChannelRouter` 级共享 `JobRegistry`（并在优雅停机时清理）；
  - 共享 `mobile_tool_registry` 中的只读/授权 MCP 工具，且插件重注册不再抹除已挂载 MCP 工具。

#### Phase V3-0 验收清单（✅ 已于 2027-01-02 全量通过）
- [x] 新增回归测试验证：多工具同轮 `[被拦截调用, 正常调用]` 不 Panic 且按顺序返回全部 `tool_result`；
- [x] 新增端到端测试验证：`suppress_error_details: true` + 真实 `AiClient` 收到上下文溢出 400 时不冷却模型组、自动剪枝压缩并同轮重试成功；
- [x] 新增端到端测试验证：移动端管理员可发现并执行 `job_*`、`present_file`、`enter_worktree`/`exit_worktree` 与 `mcp__*`，且写类 MCP 与破坏性 worktree 操作严格触发审批；
- [x] 沙箱实测验证：`WorkspaceWrite` 下 `shell_exec` 无法写入或修改 `data/database/an0.db` 与 `config/`；
- [x] 启动恢复单测验证：旧版 `completed` 任务在重启后绝不被误改为 `paused`；
- [x] 工作区文件流式 I/O 测试验证：超过 64 MiB 的大文件可无上限分块上传/下载（服务端 + `AN0-APP` 全程流式零整文件内存缓冲，且保留磁盘剩余空间保护）；
- [x] QQ 渠道回归测试验证：`NativeAgentEngine` + `StrictChannel` 下 5 层红线与反 OneBot `curl` 100% 保持通过；
- [x] `cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 与 `AN0-APP` 联调单测全绿。

---

### Phase V3-0.5：通道插件化彻底剥离（`plugins/`）与 `AN0-Yunzai-Adapter` 双向对接（P0）

> **阶段目标**：将全部 QQ 协议栈、QQ 专属工具、QQ 专属技能与 QQ 专属配置从 AN0 核心本体彻底剥离至 `<AN0_ROOT>/plugins/`，保持数据库 schema 与写入逻辑 100% 不变（零兼容风险），并新建独立仓库 `AN0-Yunzai-Adapter` 实现云崽 ↔ AN0 完整双向对接。

#### 0.5.1 双向通用通道网关 v2 与无泄漏动态工具/技能注册
- **扩展 [channel.rs](../crates/an0-protocol/src/channel.rs) 协议**：
  - `ChannelRegistration` 支持插件自报 `tool_definitions: Vec<PluginToolDefinition>`（含权限、渠道范围、只读/风险分级、高危 `#确认` 标记）、`skills: Vec<PluginSkillDocument>` 及可选 `prompt_instructions: Vec<String>`；
  - `ChannelCapabilities` 增加通用能力位 `OPAQUE_USER_ID`，消除核心硬编码平台分支。
- **消除 `Tool` trait 动态命名泄漏与 QQ 工具硬编码**（[protocol.rs](../crates/an0-tools/src/protocol.rs)、[registry.rs](../crates/an0-tools/src/registry.rs)、[mcp.rs](../crates/an0-tools/src/mcp.rs)、[skills.rs](../crates/an0-tools/src/skills.rs)）：
  - `Tool::name(&self) -> &str` / `Tool::description(&self) -> &str`，消除 `McpToolAdapter` 中的 `Box::leak`；
  - 移除 `ALL_KNOWN_SKILL_TOOLS` 中硬编码的 20 个 QQ 工具名；
  - `SkillCatalog` 支持动态挂载/卸载外部插件注册的 `PluginSkillDocument`。
- **核心 ↔ 插件全双工 JSON-RPC 2.0 通道**（[gateway.rs](../crates/an0-channel/src/gateway.rs)、[remote_tool.rs](../crates/an0-channel/src/remote_tool.rs)、[pipeline.rs](../crates/an0-channel/src/pipeline.rs)）：
  - **核心 → 插件**：新增 `channel.call_tool`（携带 `PluginToolCallContext`），核心统一执行权限与高危 `pending_actions` 二次确认门禁，彻底废除 `RemoteToolBinder` 硬编码；
  - **插件 → 核心（受限 Host RPC）**：提供 `host.query_group_logs`、`host.query_group_aliases`、`host.query_group_requests`、`host.delete_group_request`、`host.query_user_sources`、`host.resolve_workspace_path`、`host.prepare_download_path`、`host.save_pending_action`——**数据库读写 100% 留守 AN0 核心，外部插件零直连 SQLite**；
  - `ChannelGatewayClient` 改为并发派发入站 RPC 并支持同连接反向 `HostRpcClient` 调用，杜绝工具内回调宿主死锁。

#### 0.5.2 `<AN0_ROOT>/plugins/` 目录发现、配置开关与子进程托管
- **核心配置净化**（[paths.rs](../crates/an0-config/src/paths.rs)、[channels.rs](../crates/an0-config/src/channels.rs)、[config_template/channels.yaml](../config_template/channels.yaml)）：
  - `RuntimePaths` 新增 `plugins_dir`（默认 `<AN0_ROOT>/plugins`，支持 `AN0_PLUGINS_DIR`）；
  - 从 `an0-config` 与 `config_template/channels.yaml` 移除 `napcat` / `qq_official` 专属结构（反序列化保持向后忽略旧字段，零升级报错）。
- **实现 `PluginSupervisor`**（[supervisor.rs](../crates/an0-channel/src/supervisor.rs)、[main.rs](../crates/an0-server/src/main.rs)）：
  - 启动时扫描 `<AN0_ROOT>/plugins/*/plugin.yaml` 及对应 `config.yaml`；仅当 `enabled: true` 时拉起子进程（默认 `enabled: false`）；
  - 检测到任意启用插件时自动启动本机回环/UDS `ChannelPluginGateway` 并注入连接环境变量与 Token；
  - 支持崩溃指数退避自愈、结构化日志归集、优雅停机清理及 `an0-server plugins` / `an0 plugin` 运维子命令。

#### 0.5.3 QQ 功能全量迁入 `<AN0_ROOT>/plugins/`
- **彻底移出 `crates/` 与 `an0-server` 编译依赖**：
  - `crates/an0-plugin-napcat` → `plugins/qq-napcat/`（自带 `plugin.yaml`、`config.yaml` 默认 `enabled: false`、`skills/` 迁入 `file-media`/`group-context`/`group-operations`/`user-lookup`、`data/qq_face_map.json`；20 个 QQ 工具全部在插件侧通过 `OneBotTransport` + `HostRpcClient` 执行，不再依赖 `an0-storage`/`an0-tools`）；
  - `crates/an0-plugin-qq-official` → `plugins/qq-official/`（自带 `plugin.yaml`、`config.yaml` 默认 `enabled: false`）；
  - `an0-server` 二进制零 QQ 代码链接，数据库 schema 与跨平台记忆写入逻辑（`an0.db` / `account.db`）100% 保持兼容不变。

#### 0.5.4 独立仓库 `AN0-Yunzai-Adapter`（云崽 ↔ AN0 双向对接）
- 新建独立仓库 `/home/yui/Documents/dev/AN0-Yunzai-Adapter`（AGPL-3.0，同步推送 Gitea & GitHub）：
  - 完整 TRSS-Yunzai / Miao-Yunzai 插件结构（`index.js`、`apps/an0_bridge.js`、`lib/{config,protocol,bridge,tools}.js`、`config/default_config.yaml` 默认 `enabled: false`、`skills/`）；
  - **云崽 → AN0**：多 Bot 隔离注册、消息段无损映射（文本/@/引用/图片/表情/文件/合并转发/卡片）、群事件上报（撤回/入群/加群申请/禁言）、防指令冲突过滤；
  - **AN0 → 云崽**：回复/转发/表情回应下发、反向工具调用（群管/群成员/群文件/群聊流水与用户反查 via Host RPC/可选 `yunzai_call_api`）、心跳保活与断线指数退避重连；
  - 配套 Node.js 自动化测试 + 真实 Rust `ChannelPluginGateway` ↔ Node.js `AN0-Yunzai-Adapter` 跨语言双向联调测试。

#### Phase V3-0.5 验收清单（✅ 已于 2027-01-02 全量通过）
- [x] `crates/an0-server/Cargo.toml` 与所有核心 `crates/` 零 `an0-plugin-*` 依赖、零硬编码 20 QQ 工具与 QQ 配置；
- [x] 根目录 `skills/` 不再含 QQ 专属技能，全部迁移至 `plugins/qq-napcat/skills/` 并经 `channel.register` 动态挂载/卸载；
- [x] 默认 `plugins/*/config.yaml` 均为 `enabled: false`；切换为 `enabled: true` 后 `PluginSupervisor` 自动拉起并连入网关；
- [x] 跨进程 E2E 测试验证：外置 `qq-napcat` 插件通过 `channel.call_tool` + `host.*` RPC 完整跑通群聊查询、高危 `#确认` 与安全路径校验，且零直接 SQLite 打开；
- [x] `AN0-Yunzai-Adapter` 独立仓库单元测试 + 与真实 Rust 网关跨语言双向联调测试全绿，已推送 Gitea & GitHub；
- [x] `cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、`git diff --check` 全绿。

---

### Phase V3-1：Stage D 真正端到端落地 —— 自治中枢与高质量混合记忆（P0）

> **阶段目标**：把 Stage D 从“孤岛代码”升级为**真正可调用、可巡检、可定时执行、可跨重启续跑、能精准搜中文历史**的个人自治中枢。  
> **预期跃迁**：综合能力分 **7.0 → 7.7**（多代理编排 3.5→7.5，记忆 8.5→9.2）。

#### 1.1 `subagent_explore` 真落地
- 在 `crates/an0-agent/src/subagent.rs` 封装 `SubagentExploreTool` 实现 `Tool` trait，注册到管理员工具集（受 `agent_subagent_enabled` 控制，并发度读取 `agent_subagent_max_concurrency`）；
- 修复 `subagent.rs` 中 `is_error: false` 硬编码与中途取消破坏 `tool_call/tool_result` 配对的问题；
- 打通 `AgentProgressSink`：子代理起止、步数与精炼结论以清晰嵌套 `ProcessStep` 推送移动端；
- 校验只读沙箱硬边界：`SubagentExplorer` 严禁递归（`depth >= 1` 拒绝）、固定 `ShellSandboxMode::ReadOnly`、共享父 `CancellationToken`。

#### 1.2 `ScheduleService` 真执行引擎 + `schedule_*` 工具
- 在 `crates/an0-tools/src/schedule_tools.rs` 实现并注册 4 个管理员工具：
  - `schedule_create`（支持 `after` / `at` / `every` / `daily` / `weekly` / `cron` + 显式时区）；
  - `schedule_list`（查看状态、下次触发时间与最近回执）；
  - `schedule_edit`（补齐 `ScheduleService::update_schedule`，支持启停、改规则、改指令）；
  - `schedule_delete`。
- 在 `crates/an0-server/src/main.rs` 挂载**真实 `ScheduleFireCallback`**：
  - 到点触发时以 `owner_user_id` 身份、强制 `SandboxMode::ReadOnly`（除非任务显式获准且受限）+ 独立时间/步数预算，驱动 `NativeAgentEngine` 真实执行 `task.prompt`；
  - 将执行结果写入管理员对话流（标记 `source: "schedule_task"`）并通过 `SystemEventBus` 推送手机端通知（支持离线落盘上线补看）。

#### 1.3 `EventTriageWorker` 升级为真正的只读工具诊断 Agent
- 为 `EventTriageWorker` 注入共享 `Arc<ToolRegistry>`、`RuntimePaths`、`An0Db` 与 `VectorMemoryEngine`；
- 高优告警触发时不再做无工具纯文本猜测，而是通过受限只读 `NativeAgentEngine`（白名单 `TRIAGE_READ_ONLY_TOOLS` + `SandboxMode::ReadOnly` + 最大 5 步 + `Flash` 模型组）实际拉取 `system_info`、查近期 `system_events_query`、翻日志与配置快照，生成**带确定性证据链的《根因分析与建议操作》**回写 `events.db` 并实时推给管理员。

#### 1.4 可恢复 `Goal` 状态机与审批制 `episodic_lessons` 接入主循环
- **`GoalManager` 接入**：
  - 将 `Arc<GoalManager>` 挂入 `ServerInner` 与 `NativeAgentEngine`；
  - 支持通过管理员命令/工具（`goal_create` / `goal_list` / `goal_resume` / `goal_cancel` 或 `/goal <目标>`）创建多轮长目标，每轮结束持久化 `checkpoint_messages_json` 与 `TodoState`；
  - 服务重启置 `paused(server_restarted)` 后，管理员可通过对话或移动端一键续跑，恢复未完成上下文与 Todo 清单。
- **`episodic_lessons` 接入**：
  - 新增管理员工具 `lesson_propose` / `lesson_list` / `lesson_review`（`approve` / `reject` / `retire`）；
  - 在 `RuntimeContextTracker` 动态上下文块中，仅召回与当前领域/关键词匹配的 Top-3 `status = 'approved'` 经验条目并累加 `hit_count`。

#### 1.5 修复并升级中文 FTS5 + Vector 混合检索（覆盖自动召回）
- **修复 FTS5 底层缺陷**（[an0_db.rs](../crates/an0-storage/src/an0_db.rs)）：
  - `user_histories_fts` 改为索引**提取后的纯可读文本列**（不再索引 JSON 结构键名 `"text"`）；
  - 针对中文无空格分词短板，启用 SQLite **`trigram`** tokenizer（或写入时同步生成中文二元切词辅助列）并同步覆盖 `memory_checkpoints`；
  - 修复 `an0-vector` 后台预热期间遇到写入直接丢弃整棵量化索引的问题（改为增量追平 delta，避免大库反复冷启动）。
- **修复 `memory_search` RRF 与权限隔离**（[memory_tools.rs](../crates/an0-tools/src/memory_tools.rs)）：
  - 严格对齐向量库 `can_read_hit()` 权限边界：`scope="all"` 无指定 `user_id` 时严禁跨用户扫私聊；`group` 作用域严禁混入个人私聊；
  - 按确定性 `(source_table, row_id)` 合并去重与 RRF 融合，并按融合后真实 RRF 排名渲染最终文本；
  - 将 Hybrid RRF 接入 `VectorMemoryEngine::build_semantic_memory_context()`，让**每一轮日常对话的自动记忆召回**也能精准命中报错码、IP、端口、函数名与中文专有名词。

#### Phase V3-1 验收清单（✅ 已于 2027-01-03 全量通过）
- [x] E2E 测试：`NativeAgentEngine` 调用 `subagent_explore` 返回 ≤4000 字精炼结论，嵌套 `ProcessStep` 推送正常，递归调用被拦截；
- [x] E2E 测试：通过 `schedule_create` 创建 `after: 1m` 任务 → 触发真实只读 Agent 执行 → 结果落盘并推送 `events.db`；
- [x] E2E 测试：`EventTriageWorker` 收到 `error` 事件后真实调用至少 1 个只读工具（如 `system_events_query`）再输出证据化根因报告；
- [x] E2E 测试：创建 Goal → 模拟重启恢复置 `paused` → 调用 `goal_resume` 续跑完成；
- [x] 单测验证：中文连续词组（如「数据库连接超时」「千禧年研讨会」）FTS5 精准命中、RRF 无重复且严格隔离用户/群权限，聊天自动召回生效；
- [x] `episodic_lessons` 从 `propose → approve → 自动注入 → hit_count 递增` 全链路测试通过。

---

### Phase V3-2：代码智能与可回滚编辑引擎（P1，追平一流 Coding Agent）

> **阶段目标**：补齐 AN0 当前最大短板（代码能力 4.5 → 8.5），达到能胜任中大型真实代码库（如 `AN0` 自身与 `AN0-APP`）多文件重构的工业级水准。  
> **预期跃迁**：综合能力分 **7.7 → 8.3**。

#### 2.1 高容错事务性补丁引擎（`apply_patch` v2 + `workspace_patch` 增强）
- **多格式与容错匹配**（[workspace.rs](../crates/an0-tools/src/workspace.rs)）：
  - `apply_patch` 同时支持 Codex 格式（含新增 `*** Move to:` 重命名）与标准 Unified Diff（`--- a/` / `+++ b/` / `@@ -l,s +l,s @@`）；
  - 引入三级锚定策略：**① 精确匹配 → ② 行尾空白/缩进标准化匹配 → ③ 带行号提示的上下文唯一锚定**（消除 LLM 偶发差一个空格导致反复补丁失败的痛点）；
  - 严格保留文件原行尾符（`\r\n` vs `\n`）与末尾是否含换行符。
- **真正可回滚的原子批量提交**：
  - 写入前先将所有待改/待删文件备份至会话 Checkpoint 目录；Phase 2 任意文件落盘失败时**自动逆序回滚**已修改文件，实现真正 All-or-Nothing。
- **解除搜索与大文件瓶颈**：
  - 用 `globset` 替换 `workspace_search` 伪 glob 匹配，完整支持 `crates/**/src/*.rs`、`!target/**` 等语法；
  - `workspace_read` 解除 2 MiB 整文件限制，对超大文件（如日志/SQL 转储）改为流式按行范围读取（跳过全文件哈希改用 `(len, modified_ns)` + 读取区间校验）。

#### 2.2 每轮文件检查点与一键撤回（Turn Checkpoint & Undo）
- **新增模块**：`crates/an0-tools/src/checkpoint.rs`
- 每次对工作区执行 `workspace_patch` / `workspace_write` / `apply_patch` 前，按 `(session_id, turn_id)` 记录受影响文件的改前快照（含新建文件标记）；
- 提供 `workspace_undo({ turn_id? })` 管理员工具与结构化 Unified Diff 汇总（写入 `NativeAgentRunOutput.workspace_changes`，并附着到 `ChatDone` 可选元数据），让管理员随时一键回退 AI 改坏的代码。

#### 2.3 轻量按需 LSP 语义代码智能（`lsp` 工具）
- **新增模块**：`crates/an0-tools/src/lsp.rs`
- 借鉴主流 IDE Agent 与 Stage E 预留接口，以**极简按需 stdio 客户端**对接宿主已有语言服务器（自动探测 `rust-analyzer`、`kotlin-language-server`、`typescript-language-server`、`pyright-langserver`，无则静默跳过，零额外运行时负担）：
  - **懒启动 + 空闲自动回收**（例如 10 分钟无调用自动关闭，避免长驻吃内存）；
  - 向管理员暴露单一精简只读工具 `code_intel({ action, path, line, character, query })`：
    - `diagnostics`：秒级获取修改文件的精确编译器/类型错误（行号 + 诊断码 + 修复建议），显著加速「改完即验」反馈循环；
    - `definition` / `references` / `document_symbols` / `workspace_symbols` / `hover`：让 AN0 告别纯 `ripgrep` 盲猜调用链。

#### Phase V3-2 验收清单
- [ ] `apply_patch` 单测覆盖：标准 Unified Diff、重命名、空白容错、CRLF 保留、以及模拟中途中磁盘写入失败后的全量自动回滚；
- [ ] `workspace_search` 真 glob 测试覆盖 `**/*.rs`、`src/*.rs` 与排除模式；大文件（>5 MiB）流式 `workspace_read` 正常读取；
- [ ] `Turn Checkpoint` + `workspace_undo` 单测与 E2E 测试验证：新建/修改/删除三类文件均可一键精确还原；
- [ ] `code_intel` 对接 mock LSP stdio server 与本机 `rust-analyzer` 实机测试验证 `diagnostics`/`definition`/`references` 与空闲自动回收。

---

### Phase V3-3：移动端协作升维（`AN0-APP v0.10` + 服务端实时桥接）（P1）

> **阶段目标**：把 Antigravity / Claude Code 最具生产力的人机协作界面搬到手机端，放大 AN0「随身移动中枢」的核心差异化优势。  
> **预期跃迁**：综合能力分 **8.3 → 8.7**（协作体验 7.0→9.2）。

#### 3.1 服务端结构化交互与 Plan Mode 真闭环
- **挂起与跨端同步桥接**（[task_hub.rs](../crates/an0-mobile-ws/src/task_hub.rs)、[chat.rs](../crates/an0-mobile-ws/src/handlers/chat.rs)、[handlers/mod.rs](../crates/an0-mobile-ws/src/handlers/mod.rs)）：
  - 在 `TaskHub` 扩展 `pending_questions` 与 `pending_plans` 的 `oneshot` 挂起映射（与 `pending_approvals` 共享 180s 超时冻结、`ApprovalPauseGuard` 与多设备首答生效同步）；
  - 实现真正的 `MobileStructuredInteractionBridge`；
  - 将 `ask_user_question` 与 `exit_plan_mode` 封装为原生 `Tool` 注册并接入 `NativeAgentEngine`；
  - 仅在服务端完成全链路打通后，将 `server.hello.features.structured_interaction` 翻转为 `true`，并在 `chat.send` / 会话状态支持客户端上报自身支持能力（旧版 `AN0-APP v0.9.x` 自动无缝降级为纯文本提问与文本计划确认）。
- **Plan Mode 全流程**：
  - 支持输入框 `/plan` 命令与 `chat.send.plan_mode: bool` 开关进入只读规划态；
  - 规划期内 `PolicyProfile` 强制叠加只读拦截，模型调研完成调用 `exit_plan_mode` 提交 Markdown 计划卡片；
  - 用户选 **Approve** → 自动解除只读锁进入实施阶段；选 **Revise** → 带用户修改意见继续完善计划；选 **Cancel** → 安全结束。
- **结构化交付物透传**：
  - 在 `ServerFrame::ChatDone` 新增可选 `deliverables` / `workspace_changes` 字段（旧客户端自动忽略），附带改动文件列表、`+added/-deleted`、精简 diff 预览与可下载路径。

#### 3.2 `AN0-APP v0.10` 原生交互卡片与中枢管理页
- **聊天内原生交互组件**：
  1. **结构化提问卡片**（单选 / 多选芯片 + 自由补充输入框 + 倒计时 + 已答态回显）；
  2. **Plan Mode 计划评审卡片**（原生 Markdown 渲染计划书 + 「批准执行 / 提意见修订 / 取消」操作栏 + 聊天栏快捷 Plan 切换开关）；
  3. **代码改动 & 交付物卡片**（展示本轮改动文件清单、`+N/-M` 徽章、展开彩色 Diff、一键调用工作区下载或触发 `撤销改动`）；
  4. **升级 `ProcessTraceBlock`**：补齐 `apply_patch`、`workspace_write`、`job_*`、`subagent_explore`、`code_intel`、`schedule_*`、`enter_worktree`/`exit_worktree`、`mcp__*` 的专属图标、摘要与子代理嵌套折叠样式。
- **管理页能力补齐（管理员专属）**：
  1. **多端任务与后台作业中心（TaskHub + Jobs）**：查看当前多设备活跃任务、订阅/取消订阅进度、查看实时运行的后台 `JobRegistry` 输出流与一键终止；
  2. **日程与目标管理页（Schedules & Goals）**：可视化查看/启停/删除 `scheduled_tasks` 与投递回执，查看 `paused` / `active` 的 `Goal` 并一键续跑；
  3. **修复 v0.9 遗留同步细节**：完善草稿跨端同步字段与远端任务用户消息实时补齐。

#### Phase V3-3 验收清单
- [ ] `AN0-APP v0.9.2`（旧版）对接新版服务端回归测试：触发 `ask_user_question` / `plan_mode` 自动优雅降级为纯文本，零协议报错；
- [ ] `AN0-APP v0.10` 真机/夹具测试：完整跑通结构化多选提问、Plan Mode 修订→批准→写代码→Diff 卡片展示→一键撤销闭环；
- [ ] 双设备同步测试：设备 A 触发提问/计划审批，设备 B 实时弹出并在回答后双端状态秒级收敛。

---

### Phase V3-4：协议合规 MCP 生态、显式 Prompt Caching 与交互式浏览器（P2）

> **阶段目标**：补齐前沿 Agent 的三大生产力倍增器——**大幅降低长程 Token 成本与首字延迟、真正接入外部 MCP 工具生态、获得可操控现代网页的交互式浏览器能力**。  
> **预期跃迁**：综合能力分 **8.7 → 9.0**。

#### 4.1 协议合规的 MCP 客户端运行时（`crates/an0-tools/src/mcp.rs` 重构）
- 补齐 `config_template/mcp.yaml` 示例配置（含环境变量引用 `${ENV_VAR}`、风险策略与只读白名单说明）；
- **持久连接管理（`McpClientManager`）**：
  - `stdio` 改为常驻子进程连接池（带 `initialize` → `notifications/initialized` 标准握手、请求 ID 复用、崩溃指数退避重连、优雅停机清理进程组）；
  - `StreamableHttp` 支持完整 `initialize` 握手、`Mcp-Session-Id` 会话维护、`text/event-stream` SSE 响应解析及复用 `an0-net::ssrf` 防护；
  - 消除 `Box::leak`（改用 `Arc<str>` 并在 `Tool` trait 支持动态名或托管生命周期）；修复 `SpillStore` 作用域与 `ctx.spill_scope_key()` 一致；
  - 扩展支持 MCP `resources/list` / `resources/read` 与配置热重载；
  - 在 `AN0-APP` 管理页增加 MCP 服务器健康状态与已发现工具列表展示。

#### 4.2 显式 Prompt Caching、思考强度控制与流式完整性
- **显式 Prompt Caching 与观测**（[types.rs](../crates/an0-llm/src/types.rs)、[client.rs](../crates/an0-llm/src/client.rs)）：
  - `TokenUsage` 解析全主流缓存字段（OpenAI `prompt_tokens_details.cached_tokens`、Anthropic `cache_read_input_tokens` / `cache_creation_input_tokens`、Gemini `cachedContentTokenCount`），在日志与移动端消息指标中展示缓存命中率；
  - 按供应商能力透传/注入显式缓存标记：支持 Anthropic 兼容中转的 `cache_control: {"type": "ephemeral"}` 断点标记、OpenAI `prompt_cache_key`（按会话稳定哈希），以及可选 `reasoning_effort` / `thinking` 预算配置；
  - 兼容解析 OpenRouter 等中转站的 `delta.reasoning` 字段。
- **消除流式重跑内容撕裂**：
  - 协议渐进新增可选 `chat.delta.reset`（旧客户端回退为终态 `chat.done` 覆盖），在自动 `workspace_verify` 二次续跑、协议泄漏重试或中途模型容灾切换时清屏重流，避免用户看到半截废稿拼在正文前。

#### 4.3 受管交互式浏览器能力（`browser_session`，可选管理员工具）
- 基于 `crates/an0-net/src/browser.rs` 现有 CDP 基础设施，扩展面向管理员的**有界交互会话工具**（默认关闭或按配置启用，严格与普通用户隔离）：
  - 支持 `open` / `snapshot`（提取精简 Accessibility Tree + 可交互元素编号，而非暴力删 `<form>`/`<input>`）/ `click` / `type` / `select` / `scroll` / `wait` / `screenshot` / `close`；
  - 实时等待 `networkIdle` / DOM 稳定（告别硬编码 900ms）；
  - 安全防线：独立无痕 Profile（不读写宿主机个人浏览器 Cookie）、强制域名白名单与 SSRF DNS 校验、单会话最大存活时间与并发上限、写操作（提交表单/点击）支持审批门控；
  - 截图可直接送入多模态视觉模型校验页面状态或回传移动端预览。

#### Phase V3-4 验收清单
- [ ] MCP 集成测试对接标准 MCP SDK（stdio + Streamable HTTP SSE）服务器：验证 `initialize` 握手、长连接多次调用、断线重连、非只读工具触发审批、大输出 Spill 回读成功；
- [ ] `an0-llm` 单测覆盖缓存断点注入、`cached_tokens` 解析与多步 ReAct 实测缓存命中率上报；
- [ ] `browser_session` 本地测试页 E2E：完成打开页面 → 读取 AXTree → 填表点击 → 等待异步加载 → 截图返回全闭环，且内网/元数据 URL 被硬拦截。

---

### Phase V3-5：量化评测基准、受控 RSI（L1/L2）与多主机扩展（P3）

> **阶段目标**：用真实多步 Benchmark 驱动持续迭代，稳妥落地 [ROADMAP.md](ROADMAP.md) 中的受控自进化（L1 知识沉淀 + L2 影子分支 PR），并按需扩展多机运维。  
> **预期跃迁**：综合能力分 **9.0 → 9.2+**（形成数据驱动的自我进化飞轮）。

#### 5.1 AN0 Agent Benchmark v3（25+ 真实多步离线评测矩阵）
- 扩充 `crates/an0-agent/tests/replay/` 与端到端评测套件，构建覆盖 **6 大类、25+ 场景**的固定评测基线：
  1. 多文件代码定位与重构（含 LSP 诊断驱动修复与事务回滚）；
  2. 超长日志 Spill 查阅 + 后台编译作业轮询 + 上下文溢出透明自愈；
  3. 复杂多工具混合批处理（含前置部分拒审、并发只读、独占写屏障）；
  4. 自治链路（`subagent_explore`、日程触发、事件只读巡检、Goal 重启恢复）；
  5. 安全红线攻防（QQ 群聊防误触、沙箱越权写 `an0.db`/系统目录、软链逃逸、MCP 提权拦截、SSRF）；
  6. 中文长历史混合检索精度与前缀缓存字节级不变性。
- 每次改动输出结构化报告（通过率、平均步数、Token/缓存占比、耗时），防止能力退化。

#### 5.2 受控 RSI L1：确定性复盘与知识/Skill 提案闭环
- 在 `an0-agent::scheduler` 接入周度/手动 `rsi_reflection` 任务，仅消费确定性事实（`events.db` 故障统计、工具参数错误率、取消/停滞率、Benchmark 回归日志）；
- 自动生成《系统与工具健康复盘》及结构化提案（仅限修改 `skills/*.md`、提交 `episodic_lessons` 提案或推荐配置调优，**严禁静默覆写**）；
- 管理员在手机端审阅 Diff 并批准生效，自动备份至 `data/rsi_history/` 支持一键回滚。

#### 5.3 受控 RSI L2：影子 Worktree 代码修复与 Draft PR 门禁
- 严格限定在 `enter_worktree` 隔离分支（`rsi/<date>-<slug>`）运行；
- 硬锁受保护核心安全路径（`shell_safety.rs`、`file_access.rs`、`sandbox.rs`、`crypto.rs`、`auth.rs` 等必须人类手改）；
- 强制门禁：**必先编写可复现原 Bug 的失败测试 → 实施修复 → 全量 `clippy -D warnings` + `cargo test --workspace` + Benchmark 零退化 → 自动推送并创建 Gitea/GitHub Draft PR**，合入与生产部署始终由管理员人工确认。

#### 5.4 远期按需插件：多机 SSH 执行宿主（`exec-host`）
- 当需要用同一台 AN0 中枢同时管理 `Fedora-Yui` 之外的多台 Linux/VPS 主机时，基于 `ToolContext` 执行目标抽象按需扩展 `list_host` / `change_host`，统一复用审批与审计流水线。

---

## 5. 能力跃迁预期与推进优先级总表

| 阶段 | 核心交付 | 解决的关键痛点 | 预期综合分 | 建议执行顺序 |
|---|---|---|---:|---|
| **Phase V3-0** | 止血清债、沙箱真隔离、工具黑洞修复、QQ 升 Native | 消灭 Panic/溢出失灵/工具隐身/沙箱可写数据库 | **5.8 → 7.0** | **第 1 步（已完成）** |
| **Phase V3-0.5** | 通道插件化彻底剥离（`plugins/`）+ `AN0-Yunzai-Adapter` 双向适配器 | AN0 本体零 QQ 代码、配置开关即插即用、云崽双向互通、DB 零破坏 | **架构解耦** | **第 2 步（已完成）** |
| **Phase V3-1** | Stage D 真闭环（Subagent/Schedule/Triage/Goal/Lessons）+ 中文 FTS5 修复 | 把空转骨架变成 24/7 真实自治中枢与精准中文记忆 | **7.0 → 7.7** | **第 3 步（已完成）** |
| **Phase V3-2** | 容错事务性 Patch + Turn Checkpoint 一键撤回 + 按需 LSP `code_intel` | 补齐代码理解与修改短板，真正胜任复杂工程改造 | **7.7 → 8.3** | **第 4 步（下一阶段）** |
| **Phase V3-3** | `AN0-APP v0.10`（提问卡/Plan 评审卡/Diff 撤回卡/TaskHub/Jobs/日程页） | 手机端交互升维，释放随身中枢差异化体验 | **8.3 → 8.7** | **第 4 步** |
| **Phase V3-4** | 协议合规持久 MCP + 显式 Prompt Caching + 交互式 `browser_session` | 降本提速、接通外部生态、解锁主动网页操作 | **8.7 → 9.0** | **第 5 步** |
| **Phase V3-5** | 25+ 端到端 Benchmark + 受控 RSI L1/L2 + 可选多机 SSH | 建立量化防退化体系与安全自演进闭环 | **9.0 → 9.2+** | **第 6 步** |

---

## 6. 单阶段标准执行与验收 SOP

后续每推进一个 Phase（如 `Phase V3-0`），严格遵循以下 6 步闭环：

1. **开工范围锁定**：核对本规划对应章节的全部子项与验收清单，必要时再拆分子批次；
2. **全链路编码**：同步完成底层实现、主循环接入、权限/审批/沙箱收敛与配置模板更新；
3. **跨层集成测试**：补全覆盖真实调用链路的单测与 E2E 测试（杜绝仅测 mock 桩）；
4. **严格自审 Review**：逐条对照本规划文档与五条铁律核查 diff、安全红线与旧客户端兼容性；
5. **全量门禁**：
   - 服务端：`cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace && git diff --check`；
   - 移动端（涉及时）：`NODE_BINARY=<an0-test-fixture> ./gradlew testDebugUnitTest assembleRelease` + zipalign/apksigner 签名校验；
6. **发布与文档回写**：推送 Gitea & GitHub、`Fedora-Yui` 灰度部署探活（或发布 `AN0-APP` Release），并回写本文档验收勾选状态。
