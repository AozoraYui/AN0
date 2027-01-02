# AN0

> **纯 Rust 自托管个人 AI 智能体与多端协同中枢**
> 单个静态编译二进制（12 核心 Crate，Rust Edition 2024，`unsafe_code = "forbid"`），本体零聊天平台协议代码、零 Node.js / 零 Python / 零 Redis 外部运行时依赖。

## 定位与架构

- **算力与状态中心（`an0-server`）**：单二进制统一承载账号与会话、跨平台身份映射、SQLite 持久化记忆（`an0.db` / `account.db` / `vectors.db` / `events.db`）、中文 FTS5 + 向量 RRF 混合检索、多模型组容灾、Native ReAct Agent 引擎与 42 个内置核心工具。
- **原生移动端终端（[AN0-APP](https://github.com/AozoraYui/AN0-APP)）**：Android 客户端作为首要交互入口，通过 Mobile WebSocket v3/v4 协议直连，支持实时流式回复、处理流程可视化、`TaskHub` 多终端任务订阅、跨设备管理员审批、输入草稿同步、受限工作区无固定体积上限流式分块文件 I/O 与渐进式结构化交互协商。
- **即插即用渠道插件网关（`ChannelPlugin` Gateway）**：AN0 本体不内置任何 QQ / IM 协议栈，通过全双工 `0o600` Unix Domain Socket / 回环 WS JSON-RPC 2.0 网关动态挂载外部渠道插件、工具与 Skill：
  - **本地插件目录 `<AN0_ROOT>/plugins/`**：附带 `plugins/qq-napcat`（OneBot 11 + 20 群管/文件/查询工具）与 `plugins/qq-official`（QQ 官方 Bot WS/Webhook），默认全部 `enabled: false`，只需将对应插件 `config.yaml` 的 `enabled` 改为 `true` 即可由 `an0-server` 自动托管拉起，与移动端完全故障隔离；
  - **云崽双向适配器（[AN0-Yunzai-Adapter](https://github.com/AozoraYui/AN0-Yunzai-Adapter)）**：独立仓库的 TRSS-Yunzai / Miao-Yunzai 插件，通过同一套 WS JSON-RPC 2.0 网关实现云崽 ↔ AN0 双向消息收发与工具反调。

## 核心能力

### 1. Native ReAct Agent 引擎与工具体系
- **原生 Function Calling 与并发执行**：支持 `auto` / `native` / `legacy` 引擎模式切换；同轮只读工具并发执行（`Semaphore` 限流），写操作严格走独占屏障并按模型输出顺序回传；支持超大工具输出首尾保留 + 落盘 `SpillStore` 查阅。
- **代码智能与可回滚编辑引擎**：读后写门控 + CAS 版本校验（`ObservedStateGate`）防止覆盖外部改动；多格式事务性补丁 `apply_patch` v2 同时支持 Codex（含 `*** Move to:`）与标准 Unified Diff，内置三级容错锚定、CRLF/末尾换行保留、`dry_run` 预览与落盘失败全量自动逆序回滚；每次写入自动记录每轮检查点支持 `workspace_undo` 一键撤回并附带结构化 Unified Diff 汇总；`workspace_search` 采用标准 `globset`（支持 `**/*.rs` / `!target/**`），`workspace_read` 支持 >2 MiB 超大文件 O(1) 内存流式读取；内置按需懒启动 stdio LSP 客户端 `code_intel`（支持诊断/定义/引用/符号/悬停与空闲自动回收）；内置 Git Worktree 隔离池（`enter_worktree` / `exit_worktree`）与改后自动验证（`workspace_verify`）。
- **长程上下文与缓存友好**：冻结静态 System Prompt 前缀以最大化 Prompt Cache 命中，动态时间/环境状态走 `<system-reminder>`；支持确定性旧工具结果剪枝（`ToolResultPruner`）、原子步平衡压缩（`BalancedStepCompactor`）及上游 `context_length_exceeded` 自动自愈重试。
- **后台受管作业与 OS 级进程沙箱**：`shell_exec` 支持后台运行及前台超时自动转后台（`job_list` / `job_output` / `job_kill`），统一进程组管理无孤儿残留；Linux 上原生启用 Landlock LSM / `bwrap` Fail-Closed 进程沙箱（`read_only` / `workspace_write` / `danger_full_access`）。
- **自治中枢与外部生态**：
  - 可恢复 `Goal` 状态机（重启自动置 `paused(server_restarted)`，杜绝静默重放副作用）；
  - `EventTriageWorker` 事件驱动只读自动巡检（按 `dedup_key` 冷却）；
  - `subagent_explore` 只读子代理（独立上下文、禁止递归、父级级联取消）；
  - `ScheduleService` 通用宿主日程调度器（支持 `after` / `at` / `every` / `daily` / `weekly` / `cron` 与防重放风暴）；
  - 外部 MCP 客户端桥接（`config/mcp.yaml`，支持 `stdio` 与 `Streamable HTTP`，命名空间隔离为 `mcp__<server>__<tool>`，统一受权限、审批与 `SpillStore` 管辖）；
  - 审批制 `episodic_lessons` 经验沉淀库（仅 `approved` 条目允许召回）。

### 2. 多模型容灾与混合记忆
- **多模型组网关（`an0-llm`）**：支持 `flash` / `pro` / `ultra` 分组顺序容灾、模型/供应商分级熔断冷却、SSE 流式输出与思维链标签剥离、图片/GIF 多帧处理、内容安全审查与输出防幻觉守卫。
- **混合检索记忆（`an0-storage` + `an0-vector`）**：SQLite 中文 FTS5（`trigram` 分词 + 全文摘要/检查点覆盖）+ 纯 Rust 双模向量检索（本地 ONNX / 远程 Embedding API + 内存 int8 量化并行加速）RRF 融合，严格执行 SQL 层权限隔离；内置北京时间每日增量总结与月度全量检查点调度。

## 工作区结构

```text
Cargo.toml                 # Cargo workspace（edition 2024，unsafe_code = forbid）
crates/
  an0-config/              # 配置模板初始化、多文档 YAML 解析与校验、热加载、原子写回
  an0-observability/       # 日志上下文、密钥脱敏、北京时间按日轮转 + zstd 归档、tracing 桥接
  an0-protocol/            # WS v3/v4 帧强类型定义、处理流程追踪、历史同步哈希、结构化交互帧
  an0-storage/             # an0.db / account.db / events.db、scrypt 账号体系、FTS5、Goal/Schedule/Lessons
  an0-llm/                 # 多模型组容灾、熔断冷却、SSE、原生工具调用、图片/GIF 处理、内容安全
  an0-vector/              # vectors.db、SQL 权限预过滤余弦检索、双模 Embedder（ONNX / API）
  an0-net/                 # SSRF/DNS Pinning、三级 web_fetch（HTTP/CDP/Reader）、多引擎搜索、天气
  an0-tools/               # ToolRegistry + 核心工具（工作区/沙箱/后台作业/MCP/Worktree/日程/目标/经验/Spill）
  an0-agent/               # Native ReAct / Legacy 引擎、并发池、上下文自愈、Goal/Triage/Subagent/Schedule/PlanMode
  an0-mobile-ws/           # Mobile WS v3/v4 服务端（鉴权、限流、心跳、TaskHub、跨设备审批、工作区文件 I/O）
  an0-channel/             # 平台无关的 ChannelPlugin SPI、全双工 UDS/WS 网关、plugins/ 子进程托管器、入站管道与幂等出站投递
  an0-server/              # 纯净独立主程序（零 QQ 代码依赖）+ an0-test-fixture（AN0-APP 联调夹具）
plugins/                   # 外部渠道插件目录（默认全部 enabled: false，互不污染核心本体）
  qq-napcat/               # 可选 QQ OneBot 11 / NapCat 插件（含 20 个 QQ 工具、表情表与 4 个 QQ 专属 Skill）
  qq-official/             # 可选 QQ 官方机器人插件（OpenAPI v2 WS/Webhook Ed25519 验签与富媒体上传）
config_template/           # 默认核心配置模板（首次启动自动复制到 config/）
deploy/                    # 跨发行版安装与运维工具（bin/an0 快捷命令、install.sh、systemd/Nginx/FRP 模板）
skills/                    # 核心 Skill 引导文件（覆盖全部内置核心工具）
docs/                      # 完整部署指南、协议规范、渠道插件与指令手册
```

## 构建与运行

需要 Rust **1.91+**（核心依赖均为纯 Rust 或内置静态编译，适配主流 Linux 发行版）。

### 一键编译与安装（推荐，跨 Linux 发行版）

```bash
# 编译并安装 `an0` 快捷命令与 `an0-server` 至 /usr/local/bin（自动适配 systemd 与 SELinux）
sh deploy/install.sh --build --systemd

# 常用运维命令：
an0                       # 智能启动（systemd 托管拉起，无 systemd 支持 -d 后台 PID 启动）
an0 stop                  # 优雅停止服务（兼容 systemd 与无 systemd PID 模式）
an0 status                # 查看运行模式、进程状态与 /healthz /readyz
an0 restart               # 重启服务并自动探活
an0 log -f                # 实时跟踪当日结构化日志
an0 events                # 终端速查 events.db 系统事件与未读告警
an0 doctor                # 一键环境与生产健康体检（配置、SELinux、四库、磁盘/内存、探活）
an0 plugin status napcat  # 管理独立 QQ 插件守护进程（napcat | qq-official）
an0 deploy --pull         # 拉取最新代码、重新编译安装并重启探活（失败自动回滚）
```

### 手动构建运行

```bash
cargo build --release --bin an0-server
./target/release/an0-server
```

首次启动会自动将 `config_template/` 复制到 `config/`。公网部署与移动端对接（含 Cloudflare DNS、TLS 证书、Nginx 反向代理、FRP 穿透与 SELinux 放行）请直接参阅 **[AN0 完整部署与运维指南](docs/deployment.md)**。核心步骤概览：

1. 在 `config/models_config.yaml` 填写模型供应商与模型组（按需开启纯 Rust 本地 ONNX 或远程 API 向量记忆）；
2. 在 `config/mobile_ws.yaml` 设置 `enabled: true`（默认监听 `127.0.0.1:8700`）；
3. 配置域名、Let's Encrypt 完整证书链（`fullchain.pem`）与同机 Nginx HTTPS/WSS 反向代理。

服务内置 `/healthz` 与 `/readyz` 健康检查端点，收到 `SIGTERM` / `SIGINT` 时自动清理后台作业并优雅停机。

### 渠道插件接入（`plugins/` 与云崽双向适配）

AN0 本体不包含任何 QQ 协议代码，外部平台按需以独立插件接入（与移动端完全故障隔离）：

- **方式一：启用 `plugins/` 下的本地插件（直连 NapCat / QQ 官方 Bot）**：
  1. 编译可选插件二进制：
     ```bash
     cargo build --release -p an0-plugin-napcat -p an0-plugin-qq-official
     ```
  2. 将 `plugins/qq-napcat/config.yaml` 或 `plugins/qq-official/config.yaml` 中的 `enabled: false` 改为 `enabled: true` 并填入连接参数；
  3. 重启 `an0-server`（支持通过 `an0-server plugins` 或 `an0 plugin list` 查看已发现与已启用插件），服务端会自动启动内部网关并托管该插件子进程。
- **方式二：云崽 ↔ AN0 双向对接（独立仓库 [AN0-Yunzai-Adapter](https://github.com/AozoraYui/AN0-Yunzai-Adapter)）**：
  1. 在 `config/channels.yaml` 中将 `gateway.enabled` 设为 `true` 并配置 `auth_token`；
  2. 将 `AN0-Yunzai-Adapter` 放入云崽 `plugins/` 目录，在其配置中设置 `enabled: true` 及 AN0 网关地址与 Token，即可实现云崽与 AN0 双向消息收发与工具反调。

### 路径环境变量

默认以当前工作目录为根，可通过环境变量覆盖：

| 变量 | 默认值 |
|---|---|
| `AN0_ROOT` | 当前工作目录 |
| `AN0_CONFIG_DIR` | `$AN0_ROOT/config` |
| `AN0_CONFIG_TEMPLATE_DIR` | `$AN0_ROOT/config_template` |
| `AN0_DATA_DIR` | `$AN0_ROOT/data` |
| `AN0_LOG_DIR` | `$AN0_ROOT/logs` |
| `AN0_WORKSPACE_DIR` | `$AN0_ROOT` |
| `AN0_SKILLS_DIR` | `$AN0_ROOT/skills` |
| `AN0_PLUGINS_DIR` | `$AN0_ROOT/plugins` |

### 日志查看

```bash
an0 log -f                         # 实时跟踪当日结构化日志
an0 log --journal -f               # 实时跟踪 systemd journald 输出
an0 log --help                     # 查看全部过滤选项（透传给 an0-server log）
an0 log --source mobile_client --level warn --tail 50
an0 log --date 2027-01-01 --grep 冷却
```

## 测试

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

与 [AN0-APP](https://github.com/AozoraYui/AN0-APP) 真实联调（Kotlin 侧 `AnoSocketTest` 直接驱动 Rust 夹具）：

```bash
cargo build --bin an0-test-fixture
cd ../AN0-APP
NODE_BINARY=/path/to/AN0/target/debug/an0-test-fixture \
  ./gradlew testDebugUnitTest --tests an0.assistant.a01.data.AnoSocketTest
```

## 文档索引

- [AN0 完整部署与运维指南](docs/deployment.md)（源码编译安装、配置、Cloudflare DNS、TLS 证书、Nginx 反代、FRP 穿透与排障）
- [移动客户端 WebSocket / 账户协议（v3 / v4 渐进扩展）](docs/mobile-websocket.md)
- [外部渠道插件与 QQ / 云崽接入指南](docs/channel-plugins.md)
- [指令与运维命令手册](docs/commands.md)
- [跨渠道身份映射说明](docs/identity-roster.md)

## 开源协议

本项目基于 [GNU Affero General Public License v3.0 (AGPL-3.0)](LICENSE) 开源。任何基于本项目的二次开发、修改版本（包括修改后部署为网络服务的后端实例）均须遵循 AGPL-3.0 协议同步开源。

## 说明

- 本项目为 AI 辅助开发的产物，如有问题请附上日志提 Issue。
- 请勿提交 `config/`、`data/`、`logs/` 下的任何文件，它们包含密钥与用户数据。
