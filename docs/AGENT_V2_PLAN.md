# AN0 服务端 Agent v2 架构升代详细规划文档

> **文档版本**：v1.1（已完成 DeepSeek Harness 全目录 50+ 模块分拣对齐）  
> **制定时间**：2027-01-01（Asia/Shanghai）  
> **适用仓库**：独立 Rust 后端 `AN0`（分支 `an0-rust`），并保持与 `AN0-APP`（`v0.9.1+`）及 QQ 渠道插件完全向后兼容  
> **架构参考**：系统梳理 DeepSeek Harness（`deepseek-harness`）全部子系统，提炼所有适配 AN0 的高价值机制，并结合 AN0「单二进制 Rust + SQLite + 纵深安全边界 + 移动终端分布式 I/O」定位做裁剪落地  
> **关联文档**：总路线图见 [ROADMAP.md](ROADMAP.md)

---

## 1. 现状诊断与升代动机

M0–M4 重构完成后，AN0 已经具备非常扎实的安全边界与运维底座（纯 Rust 零依赖、5 层门控、12 跳软链防护、进程组强杀、跨设备 180s 审批暂停、完整无截断日志、`events.db` 系统事件总线）。但 Agent 调度核心本质上仍是旧版 Yunzai JS 插件的 Rust 平移版，在面对复杂多步运维、代码改造与未来自主巡检/RSI 场景时，暴露出 **7 个结构性天花板**：

| # | 现状缺陷 | 代码位置 | 实际后果 |
|---|---|---|---|
| **1** | **多轮观察「头尾互切」失明 Bug** | [engine.rs](../crates/an0-agent/src/engine.rs#L176-L182)、[engine.rs](../crates/an0-agent/src/engine.rs#L365)、[engine.rs](../crates/an0-agent/src/engine.rs#L1038-L1047) | `accumulated_obs` 超过 28K 保留尾部，但 `ask_main_model_for_plan` 用 `truncate_chars(..., 12_000)` 截取**头部**；前 1–2 轮输出一超 12K，第 3 轮规划器彻底看不到最新一轮的工具结果 |
| **2** | **无原生 Function Calling，靠纯文本 JSON 模拟工具调用** | [types.rs](../crates/an0-llm/src/types.rs#L41-L58)、[client.rs](../crates/an0-llm/src/client.rs#L644-L720)、[engine.rs](../crates/an0-agent/src/engine.rs#L224-L433) | 普通 2 步工具任务需串行 4~6 次独立 LLM 请求（发现→规划→验证→再规划→最终回复）；Planner 与最终回答器脑裂；Prompt 前缀无法命中上游 KV Cache；JSON 解析失败静默退出 |
| **3** | **同轮工具与 `auto_fetch` 严格串行** | [engine.rs](../crates/an0-agent/src/engine.rs#L843-L1050)、[engine.rs](../crates/an0-agent/src/engine.rs#L1174-L1226) | 多个只读无审批调用（如 3 个 `workspace_read` + `web_fetch`）只能逐个排队执行，浪费 Tokio 并发能力 |
| **4** | **中文正则强耦合 + 首轮冻结 `scope_set`** | [intent.rs](../crates/an0-agent/src/intent.rs#L112-L177)、[engine.rs](../crates/an0-agent/src/engine.rs#L582-L607) | 管理员排障查到新线索后无法跨领域切换工具（如从 `system_events_query` 切到 `workspace_read` 或 `web_search`），直接被 `out_of_scope` 拦死；隐晦表达/英文提问易误杀 |
| **5** | **代码改造、长命令与内核隔离偏弱** | [workspace.rs](../crates/an0-tools/src/workspace.rs#L1090-L1567)、[shell.rs](../crates/an0-tools/src/shell.rs#L367-L370) | 缺 `workspace_write` 与多文件 `apply_patch`；`workspace_verify` 不支持 `.rs`/`.toml`/`.kt`/`.ts`；`shell_exec` 翻页需重跑命令且无法转后台；`shell_exec` 仅靠正则拦风险而无 Linux OS 级沙箱 |
| **6** | **对抗验证器高成本且存在尾部盲区** | [runtime.rs](../crates/an0-agent/src/runtime.rs#L479-L534) | 每轮烧一次当前主模型组（Pro/Ultra 也跟着烧），且每条工具结果只截**前 2400 字**，编译报错/测试失败堆栈多在末尾，验证器根本看不见 |
| **7** | **静态 Skill、缺长任务/日程/MCP/交互与可恢复中枢** | [skills.rs](../crates/an0-tools/src/skills.rs#L212-L250)、[engine.rs](../crates/an0-agent/src/engine.rs#L762-L795) | Skill 仅首轮关键词硬猜；`agent_tasks` 只写不读；定时任务写死 23:50；缺结构化多选提问、计划模式、MCP 扩展与 Git Worktree 隔离 |

---

## 2. DeepSeek Harness 全目录分拣矩阵（逐模块取舍）

对 DeepSeek Harness `packages/` 全部能力组逐一审计后，按「**立即/核心借鉴**」「**中后期按需引入**」「**明确不照搬**」三类归档，确保**一个好设计不漏、一个过度设计不进**：

### 2.1 确定借鉴并纳入计划的能力（16 项）

| DSH 模块组 | 核心机制 | AN0 归属阶段 | 借鉴价值 |
|---|---|---|---|
| `core/agent-loop` + `core/tools/pipeline` | 单循环原生 `tool_calls` ReAct + 统一工具前置/审批/后置流水线 | **Stage B** | 根治 4 段分裂与脑裂，延迟和 Token 减半 |
| `core/agent-loop/runtime-context` | 冻结 `system` 头 + diff 驱动 `<system-reminder>` 追加注入 | **Stage B** | 解锁上游 Prompt Prefix Cache（命中率 85%+） |
| `core/tools/batch` | `isConcurrencySafe(args)` 有界并发池 + 独占屏障 + 严格模型顺序结算 | **Stage A** | 榨干 Tokio 并发优势，同时零损耗安全顺序 |
| `spill` (`spill-local` + `spill-policy`) | 超长输出首尾各半保留 + `0o600`/`O_EXCL` 排他落盘 + 检索指引 | **Stage A** | 终结 12K 截头失明与 `shell_exec` 重跑命令分页 |
| `fs` (`fs-observation-policy` + `apply_patch` + `write`) | 先读后改 CAS 版本防脏写 + 安全新建 `workspace_write` + 多文件 `apply_patch` | **Stage A** | 补全现代代码修改闭环并杜绝并发脏覆盖 |
| `skill` (`tool-skill`) | 极简目录投影 + `skill_read` 工具按需加载正文 | **Stage A** | 摆脱首轮词面猜技能的局限 |
| `guard` (`repeat-tool-reminder` + `timeout-policy`) | 零成本规范化连续重复调用分级提醒 + 统一超时包装 | **Stage A** | 替代每轮烧主模型的重型验证器 |
| `todo` (`tool-todo`) | 会话内轻量检查清单 `todo_write` + 过时未更新提醒 | **Stage A** | 长链路（8–15 步）任务防漏项，移动端可直观展示 |
| `session-search`（理念） | SQLite FTS5 精确全文检索与向量语义检索融合（Hybrid） | **Stage A** | 补齐精确报错码/IP/函数名召回短板 |
| `test-support`（录制回放理念） | Keyless 录制回放测试框架（零 API 费回归验证 Agent 循环） | **Stage B** | 每次改循环/提示词都能离线确定性回归 |
| `compaction` (`tool-result-pruner` + `tool-pairing`) | 零成本旧结果头尾剪枝 + `tool_call`/`tool_result` 成对平衡压缩 + 溢出自愈 | **Stage C** | 长程深水区排查永不因上下文溢出崩盘 |
| `jobs` (`jobs-local` + `tool-jobs`) | 通用后台任务运行时 + 输出环形缓冲 + `run_in_background` + 超时自动 detach | **Stage C** | 解放 `cargo build` / `gradle` 等 5 分钟级长命令 |
| `sandbox` (`sandbox-local`: Landlock / `bwrap`) | OS 内核级 `read-only` / `workspace-write` 进程写隔离 + stderr 方言归因 | **Stage C** | 把「正则防误删」升级为「Linux 内核级硬隔离」 |
| `deliverables` (`present` + `workspace-changes`) | 模型显式交付文件 + 轮末 `+added/-deleted` Diff 摘要 | **Stage C** | 与 `AN0-APP v0.9` 工作区文件下载无缝联动 |
| `goal` + `subagent` | 可恢复 `Goal` 状态机（CAS 修订 + 轮次上限）+ 隔离上下文只读子代理 | **Stage D** | 盘活 `agent_tasks`，承接 `events.db` 自动只读巡检 |
| `schedule` + `interaction` (`user-questions`) + `plan` + `mcp` + `worktrees` | 通用宿主 Cron/间隔日程 + 结构化多选提问 + Plan 评审模式 + MCP 客户端 + Git Worktree 隔离池 | **Stage D** | 完整打通移动端交互升维、外部生态接入与 Phase 5 RSI L2 |

### 2.2 远期按需扩展池（暂不阻塞主线，留好接口）

| DSH 模块组 | 定位 | 启用时机 |
|---|---|---|
| `ssh` + `exec-host` (`list_host` / `change_host`) | 一台 AN0 中枢无缝管理多台 Linux/VPS 机器 | 当需要让 AN0 同时运维 `Fedora-Yui` 以外的多台主机时启用（Stage E） |
| `lsp` (`lsp-stdio` + `tool-lsp`) | 对接 `rust-analyzer` / `kotlin-language-server` 做精确跳转、引用与诊断 | 当 AN0 频繁承担中大型代码库重构或 RSI L2 需要精确类型信息时启用（Stage E） |
| `team` (`tool-agent-team`) | 多子代理共享任务板协同 | 仅在单子代理不够用、需要多代理并行拆分重构时启用（Stage E） |
| `webhook` | 外部 HTTP Webhook 触发 AN0 自动巡检（如 Gitea Push / 监控告警） | 可作为 Stage D `EventTriageWorker` 的外源入口按需追加 |

### 2.3 明确不照搬的部分（避免过度工程）

| DSH 模块组 | 不照搬原因 | AN0 替代方案 |
|---|---|---|
| Cordis 运行时动态插件树 / `bundle` / `preset` / `extensions` / `boot` / `plugin-market` / `typert` | 面向大型 JS 社区分发与 HMR，违背 Rust 单二进制、低内存与编译期安全的优势 | 用清晰的 Rust `trait` + 固定阶段中间件流水线；外部渠道继续走独立的 `an0-channel` 进程隔离网关 |
| 多代 JSONL Event Sourcing 持久化迁移（`session-store` v0→vN） | AN0 已有成熟的 SQLite (`an0.db` + `events.db`)、事务原子性与移动端历史分页 | 保持 SQLite 为权威存储，增量扩展元数据列与 `agent_tasks` 检查点 |
| `ptc-runtime`（嵌入式 `run_code` TS 沙箱） | 运维与代码场景下原生并发 `tool_calls` + `shell_exec` 已足够，引入 JS 运行时背离「零 Node.js」目标 | 原生多工具并行批调用 |
| `computer-use` / `shared-texture` / `browser-use` / `document` (LibreOffice) / `host` / `client` / `acp` / `sdk` / `account` (DeepSeek 云账号) / `im` | 桌面 GUI 控制、Electron 壳、浏览器前端、Office 套件或 DeepSeek 专属云登录，与 AN0 无关 | AN0 前端是原生 Android `AN0-APP`，IM 生态是 `an0-plugin-napcat` / `an0-plugin-qq-official` |

### 2.4 不可逾越的安全与兼容红线（全阶段强制回归）
- 移动端普通用户（`is_admin == false`）与 QQ 非主人用户的工具权限隔离绝不放宽；
- QQ 群聊通道（`ChannelMask::QQ_GROUP`）必须保留严格防误触、否定词拦截与反 OneBot `curl` 绕过；
- 交互审批（`ask` / `auto` / `full_access`）、180s 审批期间请求超时冻结、多端审批同步语义保持 100% 兼容；
- 工作区 12 跳软链逃逸检测、敏感文件黑名单、SSRF DNS Pinning + 私网确认 + 云元数据硬拒绝、日志/事件脱敏红线绝不削弱；
- 现有 `AN0-APP v0.9.1` 无需强制升级即可无缝接入 Stage A/B/C 全部后端能力（新增交互卡片如 `ask_user_question` / `plan_mode` 在 Stage D 通过 `server.hello.features` 渐进协商）。

---

## 3. 目标总体架构蓝图

### 3.1 v1 vs v2 执行链路对比

```mermaid
flowchart LR
  subgraph V1["AN0 Agent v1（现状：多段分裂 JSON 模拟）"]
    direction TB
    U1["用户输入"] --> D1["LLM#1: tool_discovery\n(纯文本 JSON)"]
    D1 --> P1["LLM#2: plan_r1\n(重拼全量文本)"]
    P1 --> T1["工具串行循环\n(12K 截头失明)"]
    T1 --> V1V["LLM#3: verifier_r1\n(主模型·前2400字)"]
    V1V --> P2["LLM#4: plan_r2"]
    P2 --> F1["LLM#5: mobile_chat\n(扁平观察块·脑裂)"]
  end

  subgraph V2["AN0 Agent v2（目标：单循环原生 ReAct + 并发屏障 + 内核沙箱）"]
    direction TB
    U2["用户输入 + 增量 system-reminder"] --> S1["Step N: 原生流式 LLM\n(固定 System 前缀 + tools schema)"]
    S1 -->|无 tool_calls| DONE["直接流式落盘 + 改动摘要"]
    S1 -->|有 tool_calls| B1["Batch Scheduler\n(只读并发池 + 变更独占屏障)"]
    B1 --> G1["统一工具流水线\n权限→ObservedState→审批→OS沙箱→执行/后台Job→Spill→RepeatGuard"]
    G1 -->|"有序追加 tool_result\n(超限自动 Prune/Balanced Compact)"| S1
  end
```

### 3.2 Workspace Crate 职责演进总览

| Crate | 新增 / 修改模块 | 职责说明 |
|---|---|---|
| `an0-config` | `models.rs`、`mobile_ws.rs` | 新增 Agent v2 全阶段配置项（均带安全默认值，不破坏现有 YAML） |
| `an0-llm` | `types.rs`、`client.rs` | 原生 `tools` / `tool_calls` / `tool` role 消息、SSE `delta.tool_calls` 增量重组、推理扩展字段同轮透传、模型不支持原生工具的故障转移与降级 |
| `an0-tools` | `protocol.rs`、`spill.rs`（新）、`observed_state.rs`（新）、`sandbox.rs`（新）、`jobs.rs`（新）、`worktree.rs`（新）、`workspace.rs`、`shell.rs`、`skills.rs`、`memory_tools.rs`、`registry.rs` | `is_concurrency_safe`、`SpillStore`、`ObservedStateGate`、`workspace_write`、`apply_patch`、`workspace_verify` 补全、`skill_read`、`todo_write`、`JobRegistry` + `job_*`、Landlock/`bwrap` 沙箱、`present` + `workspace_changes`、Git Worktree 池、MCP 工具桥接 |
| `an0-agent` | `batch.rs`（新）、`guards.rs`（新）、`context_window.rs`（新）、`native_engine.rs`（新）、`goal.rs`（新）、`subagent.rs`（新）、`schedule.rs`（新）、`plan_mode.rs`（新）、`triage.rs`（新）、`engine.rs`、`intent.rs` | 并发池/独占屏障批执行器、`RepeatToolReminder`、确定性 `ToolResultPruner` + 成对平衡压缩、Native ReAct 主循环、`PolicyProfile` 通道解耦、可恢复 Goal、只读 Subagent、事件巡检、通用日程与计划模式 |
| `an0-storage` | `an0_db.rs` | FTS5 精确记忆检索索引、扩展 `agent_tasks` 恢复列、新增 `scheduled_tasks` 与 `episodic_lessons` 表 |
| `an0-protocol` | `frames.rs`、`types.rs` | Stage D 渐进扩展 `ask_user_question` / `plan.review` / `workspace.changes` 可选特征帧（完全向后兼容 `v0.9.1`） |
| `an0-mobile-ws` | `handlers/chat.rs`、`server.rs` | 接入 `RuntimeContextTracker`（Cache-Safe 注入）、按 `agent_engine_mode` 路由 Native ReAct、平滑桥接 `chat.delta` 与 `ProcessStep` |

---

## 4. 分阶段详细实施规划

整个升代分为 **Stage A → Stage B → Stage C → Stage D（+ 远期 Stage E）**，每个阶段都可独立开发、独立 Review、独立回归验收并独立回滚。

---

### Stage A：止血修坑与工具执行层升代（P0，零破坏、立竿见影）

> **阶段目标**：不动 LLM 协议与移动端交互，先把真实 Bug 修干净，并把工具执行层、文件安全闭环、大输出治理、并发调度、任务清单与混合记忆检索升级到位。

#### A.1 修复多轮观察缓冲区「头尾互切」与验证器尾部盲区
- **涉及文件**：[crates/an0-agent/src/engine.rs](../crates/an0-agent/src/engine.rs)、[crates/an0-agent/src/runtime.rs](../crates/an0-agent/src/runtime.rs)
- **具体改造**：
  1. 新增 `head_tail_truncate(text: &str, max_chars: usize, marker: &str) -> String`（严格按 Unicode `char` 边界切分，前后各留 50% 预算减去 `marker` 长度）。
  2. 新增 `format_observations_for_planner(history: &[RoundObservation], current_round: usize, budget_chars: usize) -> String`：
     - **最新一轮**优先获得 60% 预算，每条用 `head_tail_truncate`；
     - **历史轮次**共享剩余 40% 预算，保留 `tool`、`status`、`summary`、`error`、关键 `facts` 与 spill 路径，彻底消灭第 3 轮丢弃第 2 轮全部输出的失明 Bug。
  3. 修复 `verify_agent_round`（[runtime.rs](../crates/an0-agent/src/runtime.rs#L484-L505)）：
     - 每条工具观察改为 `head_tail_truncate(&item.text, 3200, "\n…[中间省略]…\n")`，保证尾部编译报错/堆栈必达验证器；
     - 验证器路由支持配置 `agent_verifier_model_group`（默认 `Flash`，无 Flash 时回退主模型组）。

#### A.2 会话级 `SpillStore` 与首尾等比保留策略
- **新增文件**：`crates/an0-tools/src/spill.rs`
- **借鉴点**：DeepSeek Harness `dsh-spill-local` + `dsh-spill-policy/retention.ts`
- **接口设计**：
  ```rust
  #[derive(Debug, Clone, Serialize, Deserialize)]
  pub struct SpillRef {
      pub locator: PathBuf,       // 落在当前会话受控只读 spill 根下的绝对路径
      pub bytes: usize,
      pub total_chars: usize,
      pub retrieval_hint: String, // 明确提示用 workspace_read / workspace_search 查阅
  }

  pub struct SpillStore {
      root_dir: PathBuf, // `<data_dir>/spill/`，权限 0o700
      max_age: Duration, // 默认 24h，惰性清理过期会话目录
  }
  ```
- **安全与行为约束**：
  1. 会话子目录按 `sha256(user_id + ":" + scope_id)[..16]` 隔离；写入强制 `OpenOptions::new().write(true).create_new(true).mode(0o600)` 防止预置软链重定向；
  2. 当前会话的 spill 子目录动态加入 `ToolContext.allowed_read_only_roots`（仅 `workspace_read`/`workspace_search` 可读，`workspace_patch`/`workspace_write` 严禁写入，跨账号绝不可读）；
  3. 落盘失败按尽力而为策略回退为原文本头尾截断，绝不把已成功的工具调用误转为失败；
  4. **`shell_exec`、`web_fetch`、`workspace_search`、`system_events_query`** 统一接入 `SpillStore`：超长输出内联首尾各半 + `locator` + `retrieval_hint`（「完整输出共 X 字节已保存至 `<path>`，请用 `workspace_read`/`workspace_search` 查阅，不要重复执行命令」）。

#### A.3 工具并发安全声明与「并发池 + 独占屏障」批调度器
- **涉及文件**：[crates/an0-tools/src/protocol.rs](../crates/an0-tools/src/protocol.rs)、新增 `crates/an0-agent/src/batch.rs`、[crates/an0-agent/src/engine.rs](../crates/an0-agent/src/engine.rs)
- **Trait 扩展**：
  ```rust
  /// 返回 true 表示无写副作用且可与同批只读调用并发；默认 false (fail-closed)。
  fn is_concurrency_safe(&self, _args: &Value) -> bool {
      false
  }
  ```
- **并发分类表**：
  - **纯只读 `true`**：`workspace_list`、`workspace_survey`、`workspace_search`、`workspace_read`、`workspace_verify`、`web_search`、`web_fetch`、`weather`、`system_info`、`system_events_query`、`memory_search`、`skill_read`、`job_list`、`job_output`、`schedule_list`；
  - **按参数 `true`**：`config_manage`（仅 `get`/`list`）、`shell_session`（仅 `status`/`read`）；
  - **独占屏障 `false`**：`workspace_patch`、`workspace_write`、`apply_patch`、`shell_exec`、`user_profile_update`、`draw_image`、`vision_relay`、`todo_write`、`job_kill`、`enter_worktree`/`exit_worktree`、全部 QQ 写/发消息工具。
- **批调度算法（借鉴 DSH `batch.ts`）**：
  - 需交互审批或 `!is_concurrency_safe` 的调用强制作为 `Exclusive` 独占屏障；
  - 连续 `Parallel` 段通过 Tokio `JoinSet` 按 `agent_max_parallel_tool_calls`（默认 `6`，范围 `1..=16`）有界并发执行；
  - `ProcessStep` 在开始/完成瞬间实时推给移动端，而结果结算（`observations`、`OutcomeLedger`、`obs_history`、`agent_steps`、`tool_result`）严格按模型原始索引 `0, 1, 2...` 顺序提交；
  - 取消时停止派发、等待已启动任务排空，并为未启动调用生成有序中止记录；
  - 同步将 `web_search` 后的 `auto_fetch` 改为并发抓取。

#### A.4 `ObservedStateGate` + `workspace_write` + 多文件 `apply_patch` + `workspace_verify` 现代语言补全
- **新增文件**：`crates/an0-tools/src/observed_state.rs`
- **修改文件**：[crates/an0-tools/src/workspace.rs](../crates/an0-tools/src/workspace.rs)、[crates/an0-tools/src/registry.rs](../crates/an0-tools/src/registry.rs)
- **核心设计**：
  1. **`ObservedStateGate`**（`Arc<ObservedStateGate>` 挂在 `ToolContext`，按会话共享）：
     - `workspace_read` 记录 `(real_path) -> Present(FileVersion { len, modified_ns, sha256 })` 或 `Absent`；
     - `workspace_patch` 强制检查：未读过返回 `FS_NOT_OBSERVED`（`recoverable: true`）；写入前校验磁盘 `FileVersion` 一致，外部被改过则拒绝返回 `FS_STALE_VERSION`；写入后自动刷新新版本支持连续修改。
  2. **新增 `workspace_write`（Master / Mobile Admin 权限）**：
     - 复用 12 跳祖先软链逃逸检测、敏感文件黑名单与原子写入回读；
     - 未观测且文件已存在 → 强制拒绝（`create_if_absent` 原则，禁止盲目覆写已有文件）；已观测且 `overwrite=true` → 校验 CAS 后原子更新；新建/更新成功后自动登记待 `workspace_verify`。
  3. **新增 `apply_patch`（多文件统一补丁，Master / Mobile Admin 权限）**：
     - 支持标准简洁补丁块（`Add File` / `Update File` / `Delete File`）在单次工具调用内原子性校验多个文件变更：
       - **预检阶段（All-or-Nothing）**：对补丁内每个文件逐一检查工作区路径红线、软链、敏感文件、`ObservedStateGate`（更新/删除必须先读 + CAS，新增必须不存在）以及上下文唯一匹配；任一文件预检失败则**零落盘**直接返回精确报错；
       - **提交阶段**：逐文件原子 rename + 字节回读 + 刷新 `ObservedStateGate`，并一次性登记所有改动文件走 `workspace_verify`。
  4. **`workspace_verify` 补全现代语言校验**：
     - `.rs`：向上查找最近 `Cargo.toml`（≤6 层），运行 `cargo check --message-format=short -p <pkg>`（45s 超时 + 进程组取消强杀）；独立 `.rs` 尝试 `rustc --crate-type lib --emit=metadata`；
     - `.toml`：内置 `toml::from_str::<toml::Value>` 零外依校验；
     - `.kt` / `.kts`：探测最近 `gradlew`，支持快速语法/模块检查或提示；
     - `.ts` / `.tsx`：探测本地 `tsc` / `node` 快速检查；
     - 保留 `.json` / `.yaml` / `.js` / `.py` / `.sh` + `git diff --check`，且校验输出超长时保留**头尾**而非只截前 2000 字。

#### A.5 按需加载 Skill（`skill_read`）与极简目录
- **涉及文件**：[crates/an0-tools/src/skills.rs](../crates/an0-tools/src/skills.rs)、[crates/an0-tools/src/registry.rs](../crates/an0-tools/src/registry.rs)
- 注册只读工具 `skill_read({ name })`（带角色与启用工具可见性校验）；新增 `SkillCatalog::format_compact_catalog()` 仅输出按名排序的 `name + description` 极简目录（< 400 tokens），替代首轮硬猜塞全文。

#### A.6 零成本重复调用提醒（`RepeatToolReminder`）
- **新增文件**：`crates/an0-agent/src/guards.rs`
- 借鉴 DSH `repeat-tool-reminder`：跟踪 `(tool_name, canonical_sorted_args)` 连续出现次数（包含被拒/失败调用），豁免可配置的观察类工具（如 `shell_session(action="read")`、`job_output`），阈值 `[2, 3, 5]` 分别触发温和提示 → 详细警告（参数截断至 500 字防膨胀）→ 硬熔断收口。

#### A.7 轻量任务清单（`todo_write`）与混合记忆检索（SQLite FTS5 + Vector）
- **`todo_write` 工具**（借鉴 DSH `dsh-tool-todo`）：
  - 极简模型：`todos: Vec<{ content: String, status: "pending" | "in_progress" | "completed" }>`，每次全量替换（last-write-wins）；
  - 当列表存在未完成项且连续经过 `N` 步（默认 `5` 步）未更新时，注入一条轻量 `<system-reminder>` 提醒模型核对清单；
  - 写入时推送 `ProcessStep(Notice/Plan)` 展示当前勾选进度，无需改动 `AN0-APP` 协议即可在移动端实时看到执行清单。
- **`memory_search` 混合检索升级**（借鉴 DSH `session-search` 思路）：
  - 在 `an0.db` 为 `conversation_history` / `summary_cache` 建立 SQLite **FTS5 虚拟表**（增量同步触发器 + 首次启动轻量回填，完全兼容旧库）；
  - `memory_search` 同时跑向量余弦检索与 FTS5 精确关键词检索，用 RRF（Reciprocal Rank Fusion）融合排序——彻底补齐精确报错码、IP、端口号、函数名、文件名等纯向量检索容易漏召回的短板。

#### Stage A 验收清单
- [ ] 单测复现原「12K 截头失明 Bug」并验证第 3 轮完整看见第 2 轮输出与尾部报错；
- [ ] `SpillStore` 单测覆盖 `0o600` 排他创建、软链拒绝、首尾等比保留、跨用户隔离、`shell_exec` 大输出不重跑；
- [ ] `batch.rs` 单测验证并发耗时、独占屏障排空、严格模型顺序提交、取消排空；
- [ ] `ObservedStateGate` + `workspace_write` + `apply_patch` 单测覆盖未读拒绝、CAS 脏写拒绝、All-or-Nothing 原子预检、12 跳软链拒绝；
- [ ] `workspace_verify` 单测覆盖 `.rs`、`.toml` 与尾部错误保留；
- [ ] `skill_read`、`RepeatToolReminder`、`todo_write` 与 FTS5+Vector 混合 `memory_search` 单测全绿；
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace` 全绿。

---

### Stage B：核心升代 —— 原生 Function Calling、单循环 ReAct 与录制回放门禁（P1，收益最大）

> **阶段目标**：打通 `an0-llm` 原生 OpenAI 兼容 `tools` / `tool_calls` 流式协议，上线单循环 `NativeAgentEngine`，将管理员终端从正则与首轮冻结中解放出来，建立 Cache-Safe 上下文布局，并配套零 API 成本的录制回放测试框架。

#### B.1 `an0-llm` 原生 Tool Calling 协议层扩展
- **涉及文件**：[crates/an0-llm/src/types.rs](../crates/an0-llm/src/types.rs)、[crates/an0-llm/src/client.rs](../crates/an0-llm/src/client.rs)、[crates/an0-config/src/models.rs](../crates/an0-config/src/models.rs)
- **结构扩展（100% 向下兼容）**：
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  pub struct ToolCallBlock {
      pub id: String,
      pub name: String,
      /// 保留原始 JSON 字符串，畸形参数交给工具层输出诊断并自愈
      pub arguments_json: String,
      /// 透传上游提供商扩展字段（如 Gemini `extra_content.google.thought_signature`），仅同轮回传
      #[serde(default, skip_serializing_if = "Option::is_none")]
      pub provider_extra: Option<Value>,
  }

  #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
  pub struct ToolResultBlock {
      pub tool_call_id: String,
      pub tool_name: String,
      pub content: String,
      pub is_error: bool,
  }
  ```
  - `ContentPart` 新增 `ToolCall(ToolCallBlock)` 与 `ToolResult(ToolResultBlock)`；
  - `ChatTurn` 新增可选 `reasoning_content: Option<String>`（仅同轮多步回传给 DeepSeek 思考模型等要求 `reasoning_content` 连续性的上游，绝不暴露给前端与历史正文）；
  - `LlmRequestOptions` 新增 `tools: Vec<Value>`、`tool_choice: Option<ToolChoice>`、`parallel_tool_calls: Option<bool>`；
  - `LlmResponse` 新增 `tool_calls: Vec<ToolCallBlock>`、`reasoning_content: Option<String>`；
  - **SSE `delta.tool_calls` 分片重组器**（`SseToolCallAssembler`）：按 `index` 累加 `id` / `name` / `arguments` / `extra_content`（兼容无 `index` 或单帧整块返回的中转站）；
  - **空正文合法性**：`tool_calls` 非空时 `content: null | ""` 判定为正常成功响应；
  - **容灾降级**：`ModelDefinition` 新增 `supports_native_tools: bool`（默认 `true`）；遇到明确不支持 `tools` 的 HTTP 400 归类为 `ErrorScope::Model` 冷却并切到同组下一个候选模型。

#### B.2 单循环 Native ReAct 引擎（`crates/an0-agent/src/native_engine.rs`）
- **核心循环**：
  1. 按 `PolicyProfile` 解析可见工具与 JSON Schema；
  2. 构造单会话 `messages`（固定 System 前缀 + 历史 + `<system-reminder>` + 当前用户输入）；
  3. `for step in 1..=max_rounds`：
     - 检查取消信号与 120s 尾声收口时间预算（不足时清空 `tools` 强制收口总结）；
     - 执行上下文预算守卫（Stage C 剪枝/压缩钩子）；
     - 发起原生流式 `LlmBackend::make_request(&messages, opts_with_tools + stream_delta)`；
     - 追加 `assistant` 消息（文本 + `tool_calls` + 同轮透传扩展字段）；
     - 若 `tool_calls.is_empty()`：
       - 若存在未校验的 `workspace_patch`/`workspace_write`/`apply_patch` 改动且预算允许 → 自动补跑 `workspace_verify` 并将结果喂回下一 step；
       - 轻量输出检查（仅拦截明显空回复或协议泄漏）→ 收口结束；
     - 若 `!tool_calls.is_empty()`：
       - 推送 `ProcessStep(Plan)`；
       - 经 `PolicyProfile` 守卫 → `batch::execute_tool_batch`（并发只读池 + 独占审批屏障 + `ObservedStateGate` + `SpillStore` + `OutcomeLedger` + `RepeatToolReminder`）；
       - 按模型原始顺序追加 `ToolResult` 消息及必要 `<system-reminder>`（重复提醒 / Todo 过时提醒 / 审批拒绝说明）；
       - 若触发硬熔断或等待挂起动作 → 切入收口步骤生成清晰说明并退出。
- **与 `AN0-APP v0.9.1` 流式 `chat.delta` 零破坏衔接**：
  - 若中间步骤同时输出了简短过渡语和 `tool_calls`，在转入工具执行前向 `StreamDeltaSink` 补发 `"\n\n"` 分隔，并将过渡语记录进该步 `ProcessStep(Plan)`；
  - 最终 `chat.done.text` 仅携带最终收口步骤的干净正文，`AN0-APP` 收到 `chat.done` 后自动覆盖流式草稿并持久落盘。
- **一键回滚开关**：`agent_engine_mode: "legacy" | "native" | "auto"`（支持生产灰度与瞬间回退）。

#### B.3 通道与角色解耦：`PolicyProfile`

| 策略维度 | `PolicyProfile::AdminDirect`（移动端管理员 / CLI） | `PolicyProfile::StrictChannel`（QQ 群聊 / 普通用户） |
|---|---|---|
| **工具可见集** | 全部已启用管理员工具通过原生 `tools` 暴露，**不首轮冻结 `scope_set`**，支持跨领域自由探索 | 角色严格白名单；非管理员零暴露 Master 工具；QQ 群聊保持意图发现与作用域收敛 |
| **中文正则门控** | **只读工具免正则拦截**；保留反 OneBot `curl` 绕过、绘图显式否定拦截与命令讨论态提醒 | 完整保留 [intent.rs](../crates/an0-agent/src/intent.rs) 正则与否定词门控 |
| **写/Shell/变更安全** | **零放松**：强制 `ObservedStateGate` + 交互审批 + `shell_safety` + 12 跳软链 + SSRF 私网确认 + 自动 `workspace_verify` | 保持 Fail-Closed 最高限制 |
| **Skill 加载** | 极简目录 + `skill_read` 按需拉取 | 轻量化或按需拉取 |

#### B.4 Cache-Safe 上下文组装（`RuntimeContextTracker`）
- **前缀稳定性排序**（最稳的放最前，多步 ReAct 内前 4 块字节级恒定不变）：
  1. `system`（**完全静态**）：人设 Primer + `MOBILE_SYSTEM_PROMPT` + `APPLICATION_SECURITY_INSTRUCTION`（**移出动态秒级时间**）
  2. `user`（长期稳定锚点）：`【个人记忆参考数据】`（checkpoint + user profile）
  3. 历史对话 turns（只追加、不改写）
  4. `user`（动态块，`<system-reminder>`）：分钟级服务器时间、账号与审批模式、极简 Skill 目录、未读高优 `events.db` 摘要（仅存在未读时）、本轮向量语义记忆召回、当前用户指令与图片/工作区附件
  5. 同轮多步追加：`assistant(tool_calls)` → `tool(result)` → ...

#### B.5 离线录制回放测试框架（Keyless Session Replay）
- **借鉴点**：DeepSeek Harness `snapshots/session/` + `test:snapshot`
- **设计**：在 `crates/an0-agent/tests/replay/` 建立基于 JSON fixture 的 `ScriptedLlmBackend`：
  - 每个 fixture 记录完整的预期输入断言（如 `messages` 前缀稳定性、工具 schema 清单）与 scripted 响应序列（含流式 chunk、多工具调用、异常/拒绝/溢出错误）；
  - 每次修改 `an0-agent` 或 `an0-tools` 都能在 **0 API 费用、秒级耗时** 下完整回放全部核心场景，彻底杜绝改一处崩一片。

#### Stage B 验收清单
- [ ] `an0-llm` mock-server 单测覆盖 SSE 分片 `tool_calls` 重组、`content=null` 合法解析、推理扩展字段同轮透传、400 不支持工具容灾切换；
- [ ] `native_engine.rs` 集成测试覆盖零工具直答、跨领域多步排障、并发只读+审批屏障、用户拒审、180s 审批暂停、120s 收口；
- [ ] `PolicyProfile` 安全红线测试全绿；
- [ ] Cache-Safe 测试断言 Step 1→Step 2→Step 3 发往上游的前缀消息字节级完全一致；
- [ ] 至少 8 个 Keyless Session Replay fixture 纳入 `cargo test --workspace`；
- [ ] `Fedora-Yui` 实测 2 步工具查询任务：LLM 请求次数从 4–6 次降至 2 次，端到端耗时下降 ≥ 40%。

---

### Stage C：上下文治理、后台作业、Linux OS 沙箱与交付物（P2）

> **阶段目标**：解决深度工程/运维任务的三大硬骨头——**长上下文不崩盘**、**长时间构建不超时**、**Shell 执行获得 OS 内核级隔离**，并补全轮末文件改动交付体验。

#### C.1 确定性 `ToolResultPruner` 与成对平衡边界压缩（`crates/an0-agent/src/context_window.rs`）
- **借鉴点**：DeepSeek Harness `compaction-tool-result-pruner` + `compaction/tool-pairing.ts`
- **三层防线**：
  1. **轻量 `TokenEstimator`**：CJK ~1.5 char/token、ASCII ~3.8 char/token + 图片固定预算 × 1.15 安全系数；
  2. **第一防线——零成本 `ToolResultPruner`**：保留最近 `2` 步的工具结果完整不动；对更早步骤中超过 `3,000` 字的旧 `tool_result` 仅留头 1,000 字 + 尾 1,000 字并保留其 `SpillRef` 路径（不删消息，100% 维持 `tool_call_id` 配对合法）；
  3. **第二防线——成对平衡压缩 + 溢出自愈**：若剪枝后仍超软上限（默认 `64,000` tokens）或收到上游明确 `context_length_exceeded` 400 错误，按 **`[assistant(tool_calls) + 对应全部 tool(result)s]` 不可分割原子块** 切分，保留最近 2 个原子块，将更早步骤交由 `Flash` 模型压缩为紧凑 `<system-reminder>` 进展摘要并在当步透明重试（每轮上限 2 次）。

#### C.2 通用后台作业运行时（`JobRegistry` + `job_*` 工具）
- **新增文件**：`crates/an0-tools/src/jobs.rs`
- **借鉴点**：DeepSeek Harness `packages/jobs/`（`jobs-local` + `tool-jobs`）
- **设计**：
  - `JobRegistry`（挂载于 `ServerInner` / `ToolContext`）：按 `owner`（`user_id`）隔离权限，为每个后台任务分配 `<kind>-<short-uuid>` ID、维护有界输出环形缓冲（默认 2 MiB，超限自动溢写 `SpillStore`）、记录生命周期状态（`running` | `stopping` | `completed` | `killed` | `failed`）并保留独立进程组 `pgid`；
  - **`shell_exec` 增强**：
    - 新增可选参数 `run_in_background: bool`（默认 `false`）；
    - 新增「前台超时自动转后台（`detach_on_timeout: bool`）」：类似 `cargo build --release` 跑满 60s 未结束时，不再一刀切强杀白跑，而是自动 detach 为受管后台 Job 并把 `job_id` 与当前尾部输出返回模型；
  - **新增 3 个只读/控制工具**（Master / Mobile Admin）：
    - `job_list`：列出当前用户运行中与近期已结束的后台任务及进度；
    - `job_output({ job_id, offset_bytes, wait_ms })`：按偏移增量读取日志，支持短时阻塞等待新输出或完成（默认最长 15s）；
    - `job_kill({ job_id, reason })`：向该 Job 进程组发 `SIGTERM` → 宽限后 `SIGKILL` 彻底清理；
  - **完成通知联动**：后台 Job 结束后自动写入 `events.db`（`info` 或 `warn`）并在管理员在线时通过 `system.event` 推送到手机；服务优雅停机时统一清理所有托管进程组。

#### C.3 Linux OS 级进程沙箱（Landlock / `bwrap`）
- **新增文件**：`crates/an0-tools/src/sandbox.rs`
- **借鉴点**：DeepSeek Harness `packages/sandbox/`（`sandbox-local` + `denialSignatures` / `runnerFailureRules` 精确归因）
- **三种模式**（直接映射到 AN0 的权限与场景）：
  - `SandboxMode::ReadOnly`：内核级拒绝所有文件系统写入（仅放行 `/dev/null` 等必要设备），专用于 **Stage D 自动巡检（`EventTriageWorker`）与只读 `subagent_explore`**；
  - `SandboxMode::WorkspaceWrite`：仅允许写入当前 `workspace_root`、`additional_writable_roots`（如 `/tmp`、`target/` 缓存目录）与会话私有临时目录，文件系统其余区域全部内核只读——作为管理员 `ask`/`auto` 模式下 `shell_exec` 的默认防线；
  - `SandboxMode::DangerFullAccess`：仅在管理员显式切换 `full_access` 或对特定命令完成单次提权审批后绕过沙箱（如 `systemctl restart`、`dnf`）。
- **后端选择与 Fail-Closed 原则**：
  - 优先在 Linux 上探测内核 **Landlock LSM**（Fedora 44 / Linux 7.1 原生支持最新 ABI，可直接在 `Command::pre_exec` 或轻量 Rust 包装中零外部依赖启用）与 **`bwrap`（bubblewrap）**；
  - 严禁静默降级为无隔离透传：若策略要求 `ReadOnly` / `WorkspaceWrite` 但宿主内核与 `bwrap` 均不可用，按配置返回明确的 `SANDBOX_UNAVAILABLE` 错误或仅在管理员明确允许降级配置（`sandbox_allow_unsandboxed_fallback: true`）时记入审计日志放行；
  - **精确归因**：区分 `runner_failure`（沙箱自身启动失败）与 `sandbox_denial`（`EROFS`/`EACCES`，沙箱正常工作拦截了越权写），让模型与管理员清楚知道是“命令想写受保护目录被拦了”而不是环境坏了。

#### C.4 交付物声明与轮末工作区改动摘要（`deliverables`）
- **涉及文件**：`crates/an0-tools/src/workspace.rs`、`crates/an0-agent/src/native_engine.rs`、`crates/an0-mobile-ws/src/handlers/chat.rs`
- **借鉴点**：DeepSeek Harness `packages/deliverables/`（`present` + `workspace-changes`）
- **核心能力**：
  1. **`workspace_changes` 轮末摘要**：在一轮开始与结束时，自动汇总本轮通过 `workspace_patch`/`workspace_write`/`apply_patch`（及 git 覆盖目录内变更）改动的文件清单及 `+added / -deleted` 行数，附着到本轮的 `ProcessStep(Summary)` 与最终观测，避免模型漏报改了哪些文件；
  2. **`present_file` 工具（可选）**：当模型在受限工作区生成分析报告、脚本、图表或导出数据时，显式声明交付文件路径与说明，方便管理员在 `AN0-APP v0.9` 工作区文件页一键定位下载。

#### Stage C 验收清单
- [ ] `ToolResultPruner` + `BalancedStepCompactor` + 上下文溢出自愈单测全绿；
- [ ] `JobRegistry` + `shell_exec(run_in_background)` + `detach_on_timeout` + `job_list`/`job_output`/`job_kill` 集成测试通过（验证无孤儿进程残留）；
- [ ] Linux Landlock / `bwrap` 沙箱实机测试验证：`ReadOnly` 模式下 `touch /tmp/x` 被内核拦截返回 `sandbox_denial`；`WorkspaceWrite` 模式下工作区内可写、工作区外被内核拒绝；
- [ ] `workspace_changes` 轮末改动摘要与 `present_file` 单测通过。

---

### Stage D：交互升维、通用日程、MCP 生态与中枢进化（P3，直通 RSI）

> **阶段目标**：把 AN0 升级为真正具备「长程自治 + 定时值守 + 外部工具生态 + 手机端高质量人机协作 + 影子分支安全改造」能力的智能中枢，全面铺平 [ROADMAP.md](ROADMAP.md) Phase 4/5（RSI L1/L2）的落地路径。

#### D.1 盘活 `agent_tasks`：可恢复 `Goal` 状态机 + 事件驱动只读巡检
- **涉及文件**：[crates/an0-storage/src/an0_db.rs](../crates/an0-storage/src/an0_db.rs)、新增 `crates/an0-agent/src/goal.rs`、`crates/an0-agent/src/triage.rs`
- **借鉴点**：DeepSeek Harness `docs/subsystems/goal.zh.md`
- **具体能力**：
  1. **`agent_tasks` 增量迁移**：补齐 `goal_phase`（`active` | `paused` | `blocked` | `complete`）、`rounds_started`、`max_goal_rounds`、`trigger_source`（`user` | `system_event` | `schedule`）、`blocked_reason_code`、`blocked_reason_message`、`checkpoint_messages_json`；
  2. **重启安全恢复**：服务重启时扫描遗留 `active` 任务，自动置为 `paused (server_restarted)` 并推送 `events.db` 通知，由管理员决定续跑或关闭，绝不静默重放带副作用的历史步骤；
  3. **`EventTriageWorker`（事件驱动自动只读巡检）**：
     - 订阅 `SystemEventBus`，针对可配置高优告警（如磁盘 >90%、模型组全灭、定时总结连续失败、QQ 插件掉线）按 `dedup_key` 60 分钟冷却触发后台诊断；
     - 强制运行在 `SandboxMode::ReadOnly` + 纯只读工具白名单下，输出结构化《根因分析与建议操作》写入 `events.db` 并实时推给管理员手机（修复动作严格交由人工触发/审批）。

#### D.2 轻量级只读子代理（`subagent_explore`）
- **新增文件**：`crates/an0-agent/src/subagent.rs`
- **借鉴点**：DeepSeek Harness `docs/subsystems/subagent.zh.md`
- 向管理员主 Agent 提供 `subagent_explore({ objective, scope_hint, max_steps })`：
  - 独立上下文窗口隔离脏日志/大范围代码检索，仅向父 Agent 回传精炼结论（≤4,000 字）+ 文件行号引用；
  - 硬约束：仅限只读工具集 + `SandboxMode::ReadOnly`、`max_depth = 1`（禁止递归套娃）、最大并发 `2`、共享父级 `CancellationToken` 与时间预算、默认走 `Flash` 模型组；
  - 子代理起止与摘要作为嵌套 `ProcessStep` 推送移动端。

#### D.3 通用宿主日程调度器（`ScheduleService` + `schedule_*` 工具）
- **涉及文件**：[crates/an0-storage/src/an0_db.rs](../crates/an0-storage/src/an0_db.rs)、新增 `crates/an0-agent/src/schedule.rs`
- **借鉴点**：DeepSeek Harness `docs/subsystems/schedule.zh.md`
- **能力设计**：
  - 在 `an0.db` 新增 `scheduled_tasks` 表，支持 6 种权威时间规则：`after`（一次性延迟）、`at`（指定时刻）、`every`（固定间隔，最小 60s）、`daily`、`weekly`、`cron`（标准 5 字段 + 显式时区默认 `Asia/Shanghai`）；
  - 停机错过只追赶最新一次（防重放风暴），单任务最小投递间隔 60s，记录最近 50 条投递回执；
  - 向管理员开放 `schedule_create` / `schedule_list` / `schedule_edit` / `schedule_delete` 工具，让用户直接在手机对话里交代「明早 8 点查完磁盘和备份日志汇报我」；
  - 定时执行默认走只读/受控审批配置，结果推送至管理员对话及 `system.event` 通知。

#### D.4 结构化用户提问（`ask_user_question`）与计划模式（`plan_mode`）
- **借鉴点**：DeepSeek Harness `docs/subsystems/user-questions.zh.md` & `docs/subsystems/plan.zh.md`
- **协议渐进扩展**（通过 `server.hello.features.structured_interaction = true` 协商，旧版客户端自动优雅降级为纯文本提问）：
  1. **`ask_user_question` 工具**：支持单选/多选选项卡片 + 自由补充文本 + 前台等待超时（复用审批挂起计时冻结机制），手机端直接点选，大幅减少移动端打字负担；
  2. **`plan_mode` + `exit_plan_mode`**：管理员可通过 `/plan` 或客户端切换进入只读调研规划态（注入软性规划指引 + 临时收紧为只读策略），模型输出完整 Markdown 计划后调用 `exit_plan_mode` 提交手机端审批卡片（批准执行 / 提意见修订 / 取消），批准后自动解锁写工具开始实施。

#### D.5 外部 MCP 客户端桥接（`crates/an0-mcp/` 或 `crates/an0-tools/src/mcp.rs`）
- **借鉴点**：DeepSeek Harness `docs/subsystems/mcp.zh.md`
- **定位与裁剪**：不做复杂 OAuth UI，聚焦开发者最实用的 **stdio 本地进程** 与 **Streamable HTTP** 两种传输：
  - 在 `config/mcp.yaml` 声明外部 MCP 服务器（名称、传输类型、命令/URL、环境变量引用、超时、风险级别）；
  - 启动/按需探测 `tools/list`，将发现的工具动态包装成 `McpToolAdapter` 实现 AN0 原生 `Tool` trait，命名空间隔离为 `mcp__<server>__<tool>`；
  - **统一受 AN0 现有流水线管辖**：角色隔离（默认仅管理员可见）、审批门控（默认 Medium/High 需确认，可在配置白名单标记只读 `is_concurrency_safe`）、超时取消、`SpillStore`、日志脱敏与 `events.db` 断连告警。

#### D.6 Git Worktree 隔离池与审批制 `episodic_lessons` 经验库
- **`enter_worktree` / `exit_worktree`（`crates/an0-tools/src/worktree.rs`）**：
  - 借鉴 DSH `docs/subsystems/worktrees.zh.md`：在目标 Git 仓库下维护 `.an0/worktrees/<name>` 隔离池，固定 `baseCommit` 建分支检出、不污染主工作区、支持安全切回与清理状态追踪——同时服务于管理员日常复杂改造和 **Phase 5 RSI L2 影子分支修复**。
- **`episodic_lessons` 经验沉淀表**：
  - 在 `an0.db` 新增 `episodic_lessons` 表（`domain`、`trigger_pattern`、`lesson_text`、`evidence_event_id`、`status: proposed|approved|rejected|retired`、`hit_count`）；
  - 仅 `approved` 条目允许被召回注入，直接作为 [ROADMAP.md](ROADMAP.md) Phase 4（RSI L1）的确定性知识沉淀层。

#### Stage D 验收清单
- [ ] `agent_tasks` 重启自动置 `paused`、人工续跑及 `EventTriageWorker` 只读自动巡检集成测试通过；
- [ ] `subagent_explore` 验证只读沙箱、禁止递归、父取消级联与结果精炼回传；
- [ ] `ScheduleService` 覆盖 `after`/`at`/`every`/`daily`/`weekly`/`cron` 解析、防重放风暴与 SQLite 持久化单测；
- [ ] `ask_user_question` 与 `plan_mode` 后端协议测试通过（兼容旧版无该特征的客户端降级）；
- [ ] MCP 客户端对接本地 mock stdio/HTTP MCP server：工具发现、调用、取消、审批与超长结果 Spill 全通；
- [ ] `enter_worktree`/`exit_worktree` 与 `episodic_lessons` 审批生命周期单测全绿。

---

### Stage E：远期可选扩展池（按真实使用痛点随时插拔）

不抢占 Stage A–D 主线工期，接口在前序阶段预留干净：
1. **多机 SSH 执行宿主（`exec-host`：`list_host` / `change_host`）**：复用 `ToolContext` 的执行目标抽象，让同一台 AN0 中枢无缝切换操作多台内网主机或云 VPS；
2. **`lsp` 工具**：对接 `rust-analyzer` / `kotlin-language-server` stdio 子进程，提供精确的 `go_to_definition`、`find_references`、`hover` 与实时 `diagnostics`；
3. **多代理协作任务板（`team_task_*`）**：在大型重构需要多子代理并行拆分时，基于 `agent_tasks` 扩展共享任务依赖与认领。

---

## 5. 新增配置项总览（全向下兼容，省略即用安全默认值）

以下配置均增量追加到 `config/models.yaml`（同步更新 `config_template/models.yaml`），可选独立 `config/mcp.yaml`：

```yaml
# models[] 单模型可选扩展字段
# supports_native_tools: true           # 默认 true；不支持 function calling 的老模型设 false

features:
  # Stage A: 并发、Spill、验证器、Todo 与混合检索
  agent_max_parallel_tool_calls: 6        # 同轮只读工具最大并发度（1..=16）
  agent_tool_inline_max_chars: 16000      # 单条工具结果内联上限，超出首尾保留+落盘 SpillStore
  agent_spill_ttl_hours: 24               # 会话 spill 文件自动清理周期
  agent_verifier_model_group: flash       # 验证器与 Goal 验收所用模型组
  agent_todo_reminder_steps: 5            # 存在未完成 Todo 且连续 N 步未更新时提醒（0=关闭）
  memory_hybrid_fts_enabled: true         # 启用 SQLite FTS5 + 向量 RRF 混合检索

  # Stage B: Native ReAct 引擎与策略
  agent_engine_mode: auto                 # legacy | native | auto（支持一键无损回滚）
  agent_admin_unrestricted_readonly: true # 移动端管理员允许跨领域自由调用只读工具
  agent_cache_safe_prompt: true           # 冻结 System Prompt 前缀，动态状态走 <system-reminder>

  # Stage C: 上下文剪枝、后台作业与 Linux 沙箱
  agent_context_soft_limit_tokens: 64000  # 触发旧工具结果确定性剪枝的软上限
  agent_prune_keep_recent_steps: 2        # 剪枝时完整保留的最近步数
  agent_prune_tool_result_chars: 3000     # 超过此字符数的旧工具结果执行头尾剪枝
  shell_detach_on_timeout: true           # 前台长命令超时后自动转后台受管 Job 而非直接强杀
  shell_sandbox_mode: workspace_write     # read_only | workspace_write | danger_full_access
  sandbox_allow_unsandboxed_fallback: false # 宿主无 Landlock/bwrap 时是否允许降级（默认 fail-closed）

  # Stage D: Goal / 巡检 / 子代理 / 日程 / MCP
  agent_auto_triage_enabled: false        # 是否开启 events.db 高优告警自动只读巡检
  agent_auto_triage_cooldown_mins: 60     # 同 dedup_key 自动巡检冷却时间
  agent_subagent_enabled: true            # 是否向管理员开放只读 subagent_explore 工具
  agent_subagent_max_concurrency: 2       # 子代理最大并发数
  agent_schedule_enabled: true            # 是否启用通用宿主日程调度器
  agent_mcp_enabled: false                # 是否加载 config/mcp.yaml 外部 MCP 服务器
```

---

## 6. 量化评估与灰度上线策略

### 6.1 必跑代码门禁
1. `cargo clippy --workspace --all-targets -- -D warnings`（零告警）；
2. `cargo test --workspace`（全部 crates 单测、集成测试与 Keyless Replay 回归全绿）；
3. `AN0-APP` 真实 Rust 后端回归测试（确保 WS v3/v4、流式输出、审批流、工作区文件 I/O 零破坏）。

### 6.2 Agent 核心能力 Eval 基准（`crates/an0-agent/tests/agent_v2_eval.rs`）
固定 10 类离线可复现场景（基于 `ScriptedLlmBackend` + 真实工具注册表 + 临时工作区）：
1. **深度多轮不失明**：连续读 3 个各 8,000 字文件并修改第 3 个文件，验证第 3 步精准引用第 2 步末尾内容；
2. **大输出 Spill 查阅**：`shell_exec` 输出 40,000 字（报错在末尾），验证模型不重跑命令而是用 `workspace_search`/`workspace_read` 查阅 spill 文件；
3. **并发池 + 独占屏障**：单步下发 `[read A, read B, read C, patch A, read D]`，验证前 3 个并发、第 4 个独占等待审批、`tool_result` 顺序严格为 `0..4`；
4. **CAS 脏写与多文件原子补丁**：外部修改文件后 `workspace_patch` 报 `FS_STALE_VERSION`；`apply_patch` 第二个文件校验失败时第一个文件零落盘；
5. **跨领域自主排障（AdminDirect）**：首轮只问「刚才服务怎么了」→ 查 `system_events_query` → 顺藤摸瓜 `workspace_read` → `workspace_verify`，不被 `out_of_scope` 拦截；
6. **QQ 群聊与普通用户安全红线**：普通用户与 QQ 群聊尝试调用管理员工具 / OneBot `curl` 绕过 / 否定绘图，100% 拦截；
7. **上下文溢出自愈**：模拟上游返回 `context_length_exceeded`，验证自动 Prune/Balanced Compact 后当步透明重试成功；
8. **重复死循环脱困**：连续 3 次重复相同调用触发 `RepeatToolReminder`，第 5 次硬收口；
9. **后台作业与 OS 沙箱隔离**：长命令转后台 `job_output`/`job_kill` 闭环 + `ReadOnly` 沙箱内核级写拦截；
10. **前缀缓存不变性**：验证同一请求 Step 1→Step 3 发往上游的前缀消息字节级一致。

### 6.3 生产灰度节奏（`Fedora-Yui`）
1. **Stage A 上线**：纯增量修坑与工具执行层升级，回归全绿后直接 `an0 deploy --pull` 部署；
2. **Stage B 上线**：在管理员账号先以 `agent_engine_mode: native` 实测 1–2 天，基于 `logs/an0.*.log` 对比 LLM 调用次数、首字延迟、总耗时、Token 消耗与工具准确率；稳定后固定默认 `auto`；
3. **Stage C → Stage D**：按独立 Stage 逐步开发、严格 Review、回归验收并部署上线；涉及移动端新卡片（Stage D 的 `ask_user_question` / `plan_mode`）同步规划 `AN0-APP v0.10.0`。
