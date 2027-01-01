# AN0 后续演进规划文档（Post-Refactor Roadmap）

> **文档基线时间**：2027-01-01（Asia/Shanghai）  
> **适用范围**：独立 Rust 后端 `AN0`（分支 `an0-rust`） + 原生 Android 终端 `AN0-APP`（`main`） + 生产主机 `Fedora-Yui`  
> **前序文档**：原 Rust 重构主线计划（M0–M4）已全部完工，归档参考 `../RUST_REFACTOR_PLAN.md`。本文档承接重构完成后的下一阶段演进，按阶段逐步推进、逐项验收。

---

## 一、当前基线快照（已全部上线 / 发版）

| 模块 | 当前版本 / 提交 | 状态 | 核心能力摘要 |
|---|---|---|---|
| **AN0 Rust 后端** | `an0-rust` @ `e29209e` | ✅ 已部署生产（`systemd`） | M0–M4 + Phase 1（`events.db` 系统事件总线 + `system_events_query` + `skills/system-ops`）+ 跨发行版 `an0` 短命令与 `deploy/install.sh` 一键部署全量上线；零 Node.js / 零 Redis / 零 Python；75.9 万条历史向量零重算迁移 + 内存 int8 并行索引；供应商沉底 + 短期熔断冷却 + 中文配额 300s 冷却 + 单轮时间预算；SSE 增量流式；完整无截断日志；`an0-server.service` 开机自启 |
| **AN0-APP 移动端** | `main` @ `v0.9.1` (Build 76) | ✅ 已发布 Gitea Releases | Phase 1 系统事件页 + 高优通知 + 一键发给 AN0 诊断；Phase 3 受限工作区文件 I/O（64 MiB 分块上传下载 + SHA-256 校验 + 聊天引用附件）；用户管理多维正倒序排序 + 精简输入栏；增量流式渲染与开关；WS v4 多端任务/审批/草稿同步；全量单测与真实 Rust 后端集成测试通过 |
| **原重构搁置 Backlog** | `RUST_REFACTOR_PLAN.md §12.4` | ✅ 已全部结项 | `config_manage` 安全边界加固与 `PREFER_NON_PER_CALL_MODELS` 按量优先开关均已在 `f3591a3` 中实现并上线 |

### 生产运维红线备忘（全阶段适用）
1. **Fedora 44 SELinux (`Enforcing`)**：`systemd` 不可直接执行 `/root` 下的二进制；每次更新后端须通过 `install -m 0755 /root/AN0/target/release/an0-server /usr/local/bin/an0-server && restorecon -v /usr/local/bin/an0-server && systemctl restart an0-server` 部署。
2. **历史 ChromaDB 保留**：`/root/0120/Yunzai_bak/AN0/data/chroma_db*` 在用户明确同意前**严禁自动删除**。
3. **密钥零泄露**：严禁将 `config/`、`data/`、`logs/`、签名口令或凭据写入代码、文档、日志或提交记录。
4. **双端向后兼容**：新增 WS 帧、字段或能力均须通过 `server.hello.features` / `capabilities` 协商，不破坏旧版客户端连接。

---

## 二、总体演进路线总览

AN0 接下来的演进围绕五条主线展开：**运维自感知（Telemetry） → 多渠道收口（QQ 插件上线） → 分布式 I/O 体验补全（工作区文件与多端协同） → Agent v2 内核升代（原生 ReAct + 并发屏障 + Spill + 上下文治理） → 受控递归自演进（Bounded RSI）**。

| 阶段 | 主题 | 涉及仓库 | 优先级 | 状态 |
|---|---|---|---|---|
| **Phase 1** | 系统事件总线与运维可观测性（`system_events`） | `AN0` + `AN0-APP` | P0 | ✅ 已完成并上线 |
| **Phase 2** | QQ 渠道插件生产联调与旧版 TRSS-Yunzai 退役 | `AN0` + 服务器运维 | P1 | 🚧 工程与告警就绪（待填密钥实机联调） |
| **Phase 3** | 分布式 I/O 终端补全（手机工作区文件 I/O 与多端协同打磨） | `AN0-APP` (+ `AN0` 微调) | P1 | ✅ 已完成并发布 `v0.9.1` |
| **Phase 3.5（Agent v2）** | 服务端 Agent 内核升代（详见 [AGENT_V2_PLAN.md](AGENT_V2_PLAN.md)：Stage A–D） | `AN0` | P0（建议优先推进） | 📋 详细规划已定稿，待开工 |
| **Phase 4** | 受控 RSI L1：基于确定性事实的复盘与 Skill/SOP 自进化 | `AN0` + `AN0-APP` | P2 | ⏳ 待启动（承接 Agent v2 Stage D） |
| **Phase 5** | 受控 RSI L2：影子分支代码修复 + 自动化门禁 + PR 审阅 | `AN0` + Gitea CI/PR | P3 | ⏳ 待启动 |
| **Phase 6** | 工程卫生：一键部署脚本、协议文档同步与 GitHub 清理发布 | `AN0` + `AN0-APP` | 持续推进 | 🚧 `an0` CLI 与安装脚本已完成，其余持续推进 |

---

## 三、分阶段详细规划与验收标准

### Phase 1：系统事件总线与运维可观测性（`system_events`）

> **核心目标**：给 AN0 装上确定性的“系统感知神经”——让模型容灾、服务异常、账号登录与主机告警沉淀为结构化事实，既支持管理员在 App 直观查看，也让 AN0 能在对话里查证系统状态，同时成为后续 RSI 的一手 Ground Truth 数据源。

#### 1.1 事件数据模型与持久化（`an0-storage`）
- 在独立库或 `an0.db` 中新增 `system_events` 表（推荐独立 `data/database/events.db`，避免高频遥测写争抢主对话库锁）：
  - 字段：`id`、`ts_ms`、`category`（`auth` / `llm_failover` / `runtime_error` / `vector` / `scheduler` / `channel` / `security` / `system`）、`severity`（`info` / `warn` / `error` / `critical`）、`source`、`dedup_key`、`count`、`summary`、`payload_json`、`acked_at_ms`、`acked_by`。
- **降噪与防膨胀机制**：
  - 相同 `dedup_key` 在滑动窗口（如 5 分钟）内自动合并递增 `count` 并更新 `last_ts_ms`，防止上游雪崩刷爆库和通知；
  - 定期 TTL 清理（如 `info` 保留 14 天、`warn/error/critical` 保留 90 天）；
  - 写入前强制经过 `sanitize_log_text` 脱敏，杜绝密钥/Token 落库。

#### 1.2 服务端事件采集埋点（`an0-observability` / `an0-llm` / `an0-mobile-ws` / `an0-agent` / `an0-vector`）
- **账号与安全审计（`auth` / `security`）**：
  - 登录成功（记录账号、真实客户端 IP、设备/App 版本）、连续登录失败/限流触发、新账号注册、密码修改、账号角色或封禁变更、`config_manage` / 工作区越权拦截。
- **模型调度与容灾（`llm_failover`）**：
  - 供应商整组沉底与熔断进入/恢复、单模型配额耗尽（300s 冷却）、模型组全部候选失败、连续超时尖峰。
- **后台任务与子系统（`runtime_error` / `vector` / `scheduler` / `channel`）**：
  - 服务启动/优雅停机、向量库加载/回填异常、定时增量或全量总结成功/失败、渠道插件断连/重连。
- **主机资源阈值预警（`system`，低频采样）**：
  - 根分区磁盘使用率（如超过 90%）、内存/Swap 紧张时按冷却周期发出 `warn` / `critical` 事件。

#### 1.3 AI 感知接口（Pull 为主，轻量 Push 为辅）
- **Pull（核心工具）**：在 `an0-tools` 注册 `system_events_query`（管理员权限门控，只读）：
  - 支持按 `since_minutes` / `category` / `severity` / `unacked_only` / `keyword` 查询事件明细或聚合统计；
  - 配套新增 `skills/system-ops/SKILL.md`，引导 AN0 回答“刚刚哪个模型出问题了 / 最近谁登录过 / 服务器有没有报错”时优先调用确定性工具查证，严禁凭记忆猜测。
- **轻量上下文摘要注入（可配置开关，默认关闭或仅管理员 `error/critical` 未读时启用）**：
  - 避免往每轮 Prompt 塞入大量噪声；仅在存在未确认的 `error/critical` 事件时，向管理员会话注入最多 3–5 条单行摘要，提示“可用 `system_events_query` 查看详情”。
- **Push（WS 实时通道，协议增量扩展）**：
  - 新增 `server.hello.features.system_events = true`；
  - 下行帧：`system.event`（单条实时推送，仅发给管理员连接）、`admin.events.list.result`、`admin.events.ack.result`；
  - 上行帧：`admin.events.list`、`admin.events.ack`（单条/全部已读）。

#### 1.4 移动端配套（`AN0-APP`）
- 在设置页「管理」卡片新增 **「系统事件」** 入口（带未读 `warn/error/critical` 数量角标）；
- 支持按类别/级别筛选、查看结构化详情、标记已读；
- 提供 **「发给 AN0 诊断」** 快捷按钮（把该事件 ID 与摘要带入聊天输入框，触发 AN0 联动排查）；
- `critical` 级别事件支持触发独立高优先级系统通知（可在「连接与通知」开关控制）。

#### Phase 1 验收标准
- [x] `events.db` 独立建库、滑窗聚合、TTL 清理与脱敏单测全部通过；
- [x] 登录、模型 503/冷却、定时总结、服务启动与主机水位事件已接入埋点并在 `events.db` 落盘；
- [x] 注册只读核心工具 `system_events_query` 与 `skills/system-ops/SKILL.md`，管理员可在对话中直接查证确定性事件事实；
- [x] `AN0-APP v0.8.17` 管理员页面可实时接收 `system.event` 推送、筛选、确认已读并一键发给 AN0 诊断，普通用户调用严格被拒绝（`forbidden`）；
- [x] `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace` + `AN0-APP` 全量单测与真实 Rust 集成测试通过。

---

### Phase 2：QQ 渠道插件生产联调与旧版退役

> **核心目标**：把 M3 已完成编码的 `an0-channel`、`an0-plugin-napcat` 与 `an0-plugin-qq-official` 真正跑通到生产环境，实现与移动端完全隔离的多渠道接入，并在稳定观察后安全退役旧版 TRSS-Yunzai。

#### 2.1 推荐生产拓扑（故障隔离）
- 启用 `config/channels.yaml` 中的 `gateway`（优先使用 `0o600` Unix Domain Socket + 环境变量注入 `AN0_CHANNEL_PLUGIN_TOKEN`）；
- 以独立守护进程方式运行 `an0-plugin-napcat`（反向 WS 供 NapCat 连入）和/或 `an0-plugin-qq-official`（WS Gateway 或 Nginx 反代 Webhook）；
- 为两个插件补充标准 `deploy/systemd/` 单元模板与 SELinux 部署步骤（同样安装到 `/usr/local/bin/` 并执行 `restorecon`）。

#### 2.2 实机联调验证清单
- [ ] NapCat 反向 WS 鉴权握手、私聊/群聊 `@` 触发、畅聊模式与退避策略；
- [ ] QQ 图片/表情/引用回复收发（验证静态 `qq_face_map.json` 零网络解析）；
- [ ] 20 个 QQ 专属工具（群消息历史、群员信息、禁言/精华等管理动作）在权限门控下按预期工作；
- [ ] `user_bindings` 跨端身份打通：同一用户在 QQ 与 `AN0-APP` 共享记忆与画像且无串号风险；
- [ ] 独立重启 `an0-plugin-napcat.service` 时，移动端进行中的长任务、流式输出与 WS 连接零中断；
- [x] 接入 Phase 1 事件总线：插件接入、断连、启动失败与网关 Bearer 鉴权失败自动上报 `channel` / `security` 事件；`an0 plugin <status|start|stop|restart|enable|disable|log> <napcat|qq-official>` 与 `deploy/install.sh --systemd-plugin` 已就绪。

#### 2.3 旧版安全退役（待连续稳定运行后由用户拍板）
- [ ] 确认旧版 TRSS-Yunzai 与 Python `vector_server.py` 无残留流量后停止服务并取消开机自启；
- [ ] 旧目录 `/root/0120/Yunzai_bak` 与 `chroma_db*` 是否归档/清理，**必须由用户明确指示后执行**。

---

### Phase 3：分布式 I/O 终端体验补全（`AN0-APP` v0.9 里程碑）

> **核心目标**：兑现 AN0「算力中心化 + 多终端分布式 I/O」的完整体验——把后端 M4 已就绪但移动端尚未露出的能力接上 UI，并打磨多设备协同细节。

#### 3.1 受限工作区文件 I/O（✅ `AN0-APP v0.9.0` 已完工上线）
- **文件浏览与管理**：在 `AN0-APP` 新增「工作区文件」页面（`AdminWorkspaceScreen`，支持 `sandbox` 可上传沙箱与 `workspace` 只读项目工作区切换、子目录与上级导航、删除确认弹窗、下载并 SHA-256 校验保存到 `Downloads/AN0/`）；
- **大文件分块上传（最大 64 MiB）**：对接 `workspace.file.upload.start` / `workspace.file.upload.chunk`，支持实时进度条与取消；
- **聊天联动**：聊天输入框工具栏新增工作区文件入口（管理员可见）与已引用文件芯片，原生通过 `chat.send.workspace_files` 传递（最多 16 个文件）给后端 Agent 处理。

#### 3.2 流式输出与交互细节打磨（✅ 已完成）
- 在流式渲染头部增加平滑脉冲状态指示与 `ProcessTraceBlock` 过渡衔接；
- 补齐 `AnoSocketTest` 对 `workspace.file.*` 分块上传、分块下载 SHA-256 校验、目录列表、删除及 `chat.send.workspace_files` 的完整协议单测。

#### 3.3 多终端协同实机联调
- [ ] 两台客户端同时登录同一账号：验证一端发起长任务、另一端实时观看进度与流式结果；
- [ ] 验证一端发起需审批工具调用、另一端弹窗批准/拒绝后状态实时同步且无重复执行；
- [ ] 验证输入草稿跨端同步与防回声覆盖逻辑在高频输入和清屏场景下稳定可靠。

---

### Phase 3.5（Agent v2）：服务端 Agent 内核升代

> **独立详规文档**：[docs/AGENT_V2_PLAN.md](AGENT_V2_PLAN.md)（参考 DeepSeek Harness 核心机制并按 AN0 Rust 单二进制架构裁剪）

核心分 4 个独立可灰度验收的 Stage（另留远期扩展池 Stage E）推进，作为进入 Phase 4/5 RSI 之前的引擎升代基座：
- **Stage A（P0 止血与工具执行层升代）**：修复多轮观察 12K 头尾互切失明 Bug、`SpillStore` 首尾保留落盘、`is_concurrency_safe` 并发池+独占屏障批调度、`ObservedStateGate`（先读后改 + CAS）+ `workspace_write` + 多文件 `apply_patch` + `workspace_verify` 补全 `.rs`/`.toml`/`.kt`、按需 `skill_read`、零成本 `RepeatToolReminder`、`todo_write` 任务清单与 SQLite FTS5+向量混合检索；
- **Stage B（P1 原生 ReAct 换代）**：`an0-llm` 原生 `tools`/`tool_calls` 与 SSE 流式分片重组、`NativeAgentEngine` 单循环 ReAct、`PolicyProfile` 解耦管理员只读探索与 QQ 群聊严格防误触、`RuntimeContextTracker` 稳定 System 前缀解锁 KV Cache、Keyless 录制回放测试框架（支持 `agent_engine_mode` 一键回滚）；
- **Stage C（P2 上下文治理、后台作业与 OS 沙箱）**：零成本 `ToolResultPruner` + 成对平衡压缩与溢出自愈、通用后台作业运行时（`JobRegistry` + `run_in_background` + 超时自动 detach + `job_*`）、Linux Landlock/`bwrap` 内核级进程沙箱、轮末 `workspace_changes` Diff 摘要与 `present_file` 交付物；
- **Stage D（P3 交互升维、通用日程、MCP 与中枢进化）**：盘活 `agent_tasks` 做可恢复 `Goal` 状态机、`events.db` 自动只读巡检、只读隔离 `subagent_explore`、通用宿主 Cron/间隔日程（`ScheduleService`）、结构化多选提问 `ask_user_question` 与 `plan_mode` 审批、外部 MCP 客户端桥接（stdio + Streamable HTTP）、Git Worktree 隔离池与审批制 `episodic_lessons` 沉淀表；
- **Stage E（远期可选扩展池）**：多机 SSH 执行宿主（`exec-host`）、`lsp` 工具（`rust-analyzer`）、多代理协作任务板（`team_task_*`）。

---

### Phase 4：受控 RSI（L1）—— 经验复盘与 Skill / SOP 自进化

> **核心目标**：迈出递归自我改进的第一步，但**严格限定在知识与策略层（Skill、Prompt 补充、诊断 SOP、工具使用规范）**，绝不直接触碰线上编译态代码，做到“高收益、零炸服、全可审计”。

#### 4.1 确定性评测信号采集（Ground Truth）
拒绝让模型“自己给自己打分”，所有改进线索均源自确定性运行记录：
- 工具执行统计：高频报错的工具名、参数校验失败率、Agent 触发停滞检测（3 轮停滞）或 120s 预算强收口的会话；
- 模型调度统计：来自 Phase 1 `events.db` 的各模型/供应商成功率、平均首字延迟（TTFT）、冷却频率；
- 用户隐式/显式反馈：取消任务（`chat.cancel`）、连续追问纠正、管理员手动标记某次回复“值得复盘”。

#### 4.2 定期复盘与提案队列（`data/rsi_proposals/`）
- 在 `an0-agent::scheduler` 新增周度（或管理员手动触发）`rsi_reflection` 任务；
- 读取过去 N 天的汇总指标与脱敏异常样本，输出两类产物：
  1. **《系统运行与工具健康复盘》**（可推送到管理员事件或专属复盘会话）；
  2. **结构化改进提案（Proposal JSON + Unified Diff）**：仅允许提议修改 `skills/*.md`、诊断检查清单或推荐配置参数（如超时/重试建议），**永不直接覆写生效文件**。

#### 4.3 人类审批与一键回滚
- 管理员通过对话工具或 `AN0-APP` 管理页查看提案 diff、触发动机与关联证据；
- 批准后自动备份旧版本到 `data/rsi_history/` 并热加载生效；
- 若后续同类指标未改善或反而恶化，支持一键回滚并把该提案记入“失败经验黑名单”，防止重复提出同样无效的修改。

---

### Phase 5：受控 RSI（L2）—— 影子分支代码自演进与门禁自动化

> **核心目标**：在 Phase 1（事实底座）与 Phase 4（复盘闭环）稳定运行后，探索让 AN0 对真实代码缺陷提出补丁，但通过**影子分支 + 自动化门禁 + 人类合入**把风险彻底锁死在沙箱内。

#### 5.1 严格安全边界（不可逾越红线）
- **禁止触碰的受保护路径**（默认只读，必须人类手改）：`crates/an0-tools/src/shell_safety.rs`、`crates/an0-tools/src/file_access.rs`、`crates/an0-storage/src/crypto.rs`、`crates/an0-mobile-ws/src/handlers/auth.rs`、鉴权与权限门控核心文件；
- **禁止直接修改生产目录与重启服务**：所有代码尝试只能在独立 `git worktree` / 影子分支（`rsi/<date>-<slug>`）中进行；
- **必须先有复现测试**：每个代码修复提案必须附带能复现原问题的单测或回归用例。

#### 5.2 自动化门禁流水线（Eval Gate）
只有同时通过以下全部检查，提案才允许进入管理员审阅队列：
1. `cargo clippy --workspace --all-targets -- -D warnings`（零告警）；
2. `cargo test --workspace`（全量通过，含新增回归单测）；
3. 历史核心回归矩阵（原 39 组 Eval 对应的关键红线）；
4. Diff 规模与受保护文件校验（自动拦截越权改动）。

#### 5.3 PR 交付与人工部署
- 通过门禁后，自动推送 `rsi/*` 分支并在自建 Gitea 创建 Draft PR（附事件证据、根因分析、测试输出摘要），同时发一条 `info` 系统事件通知管理员；
- 合入主开发分支、编译发布与上线重启仍由管理员人工拍板或触发标准部署脚本。

---

### Phase 6（持续穿插）：工程卫生、跨发行版部署与文档同步

不单独占大周期，穿插在各阶段收尾时顺手补齐：
- [x] **跨发行版快捷命令与一键安装脚本**：纯 POSIX `deploy/bin/an0`（`start [-d]` / `stop` / `restart` / `status` / `run` / `enable|disable` / `log -f` / `events` / `doctor` / `version` / `plugin` / `deploy` / `completion <zsh|bash>`，全面兼容 systemd 与无 systemd PID 后台模式）与 `deploy/install.sh`（自动探测工作目录、systemd/SELinux 自适应、自动安装补全、支持 `--systemd-plugin`、重启探活失败自动回滚）；
- [ ] **跨发行版静态分发包（按需）**：补充 `x86_64-unknown-linux-musl` 静态编译目标及极简 `Dockerfile`，支持“编译一次、跨任意 Linux（含老 glibc / Alpine）直接运行”；
- [ ] **协议文档对齐**：更新 `docs/mobile-websocket.md`（补全 `chat.send.stream`、`chat.delta`、`cooldown_remaining_secs`、`system.event` 等增量协议说明）；
- [ ] **公开仓库同步策略**：按需将清洗确认后的 `an0-rust` 与 `AN0-APP` 同步至 GitHub 远端（同步前执行敏感信息与历史大文件审计）。

---

## 四、单阶段标准协作节奏

以后每个 Phase 均按以下闭环执行，避免范围蔓延与回归：

1. **阶段对齐**：开工前确认本 Phase 范围、边界及需要拍板的配置项；
2. **增量编码与单测**：先补类型/协议与存储层，再接业务逻辑与前端 UI，同步写单测；
3. **严格 Review**：对照本规划文档逐条核验功能点、权限边界、错误恢复与向后兼容性；
4. **全量门禁验证**：
   - 后端：`cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace`；
   - 客户端：`NODE_BINARY=<an0-test-fixture> ./gradlew testDebugUnitTest assembleRelease` + 正式签名与校验；
5. **灰度上线与文档勾选**：部署/发版验证通过后，回写本文档对应勾选框并记录实际变更。
