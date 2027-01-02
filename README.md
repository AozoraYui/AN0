# AN0

> **纯 Rust 自托管个人 AI 智能体与多端协同中枢**
> 单个静态编译二进制（14 Crate Workspace，Rust Edition 2024，`unsafe_code = "forbid"`），零 Node.js / 零 Python / 零 Redis 外部运行时依赖。

## 定位与架构

- **算力与状态中心（`an0-server`）**：单二进制统一承载账号与会话、跨平台身份映射、SQLite 持久化记忆（`an0.db` / `account.db` / `vectors.db` / `events.db`）、FTS5 + 向量混合检索、多模型组容灾、Native ReAct Agent 引擎与 48 个注册工具（28 核心工具 + 20 渠道工具）。
- **原生移动端终端（[AN0-APP](https://github.com/AozoraYui/AN0-APP)）**：Android 客户端作为首要交互入口，通过 Mobile WebSocket v3/v4 协议直连，支持实时流式回复、处理流程可视化、`TaskHub` 多终端任务订阅、跨设备管理员审批、输入草稿同步、受限工作区无固定体积上限流式分块文件 I/O 与渐进式结构化交互协商。
- **即插即用渠道网关（`ChannelPlugin` Gateway）**：通过 `0o600` Unix Domain Socket / 回环 WS JSON-RPC 2.0 接入外部聊天平台，内置 `an0-plugin-napcat`（OneBot 11 正/反向 WS + 20 个 QQ 专属工具）与 `an0-plugin-qq-official`（QQ 官方 Bot WS/Webhook + OpenAPI v2），支持同进程挂载或独立守护进程运行，与移动端完全故障隔离。

## 核心能力

### 1. Native ReAct Agent 引擎与工具体系（Agent V2）
- **原生 Function Calling 与并发执行**：支持 `auto` / `native` / `legacy` 引擎模式切换；同轮只读工具并发执行（`Semaphore` 限流），写操作严格走独占屏障并按模型输出顺序回传；支持超大工具输出首尾保留 + 落盘 `SpillStore` 查阅。
- **文件编辑安全与原子性**：读后写门控 + CAS 版本校验（`ObservedStateGate`）防止覆盖外部改动；支持多文件原子补丁 `apply_patch` 与改后自动验证（`workspace_verify`）；内置 Git Worktree 隔离池（`enter_worktree` / `exit_worktree`）在不污染主工作区的前提下进行复杂改造。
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
- **混合检索记忆（`an0-storage` + `an0-vector`）**：SQLite FTS5 词法检索 + 纯 Rust 双模向量检索（本地 ONNX / 远程 Embedding API + 内存 int8 量化并行加速）RRF 融合，严格执行 SQL 层权限隔离；内置北京时间每日增量总结与月度全量检查点调度。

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
  an0-tools/               # ToolRegistry + 28 核心工具（工作区/沙箱/后台作业/MCP/Worktree/Todo/Spill）
  an0-agent/               # Native ReAct / Legacy 引擎、并发池、上下文自愈、Goal/Triage/Subagent/Schedule/PlanMode
  an0-mobile-ws/           # Mobile WS v3/v4 服务端（鉴权、限流、心跳、TaskHub、跨设备审批、工作区文件 I/O）
  an0-channel/             # ChannelPlugin SPI、UDS/WS JSON-RPC 2.0 网关、入站管道、畅聊与幂等出站投递
  an0-plugin-napcat/       # OneBot 11 正/反向 WS 适配器、本地 QQ 表情解析、20 个 QQ 专属工具 + 独立守护进程
  an0-plugin-qq-official/  # QQ 开放平台 OAuth2/WS/Webhook（Ed25519 验签）、富媒体上传 + 独立守护进程
  an0-server/              # 独立主程序 + an0-test-fixture（AN0-APP 联调夹具）
config_template/           # 默认配置模板（首次启动自动复制到 config/）
deploy/                    # 跨发行版安装与运维工具（bin/an0 快捷命令、install.sh、systemd/Nginx/FRP 模板）
data/qq_face_map.json      # 静态 QQ 表情映射表（零网络本地解析）
skills/                    # Skill 引导文件（统一覆盖移动端与渠道 48 个注册工具）
docs/                      # 架构规划、部署指南与协议文档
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

首次启动会自动将 `config_template/` 复制到 `config/`。启用移动端服务需要：

1. 在 `config/models_config.yaml` 填写模型供应商与模型组；
2. 在 `config/mobile_ws.yaml` 设置 `enabled: true`（默认监听 `127.0.0.1:8700`）；
3. 公网访问通过同机 Nginx HTTPS/WSS 反向代理至该端口。

服务内置 `/healthz` 与 `/readyz` 健康检查端点，收到 `SIGTERM` / `SIGINT` 时自动清理后台作业并优雅停机。

### 渠道插件接入（NapCat / QQ 官方 Bot）

通过 `config/channels.yaml` 配置渠道插件，支持两种形态（均与移动端故障隔离）：

- **同进程直连（极简部署）**：在 `config/channels.yaml` 的 `napcat` 或 `qq_official` 列表中将 `enabled: true` 并填入连接参数与鉴权密钥，`an0-server` 启动后自动挂载；
- **独立守护进程（生产推荐）**：启用 `config/channels.yaml` 中的 `gateway`（`0o600` Unix Domain Socket 或带 Bearer Token 的回环 WS），再单独运行插件二进制，独立重启不中断移动端任务：

```bash
cargo build --release --bins
./target/release/an0-plugin-napcat --help
./target/release/an0-plugin-qq-official --help
```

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

- [Agent V3 现状审计与分阶段演进规划（当前权威蓝图）](docs/AGENT_V3_PLAN.md)
- [Agent V2 架构设计与分阶段落地规划](docs/AGENT_V2_PLAN.md)
- [长期演进路线图](docs/ROADMAP.md)
- [移动客户端与服务端部署指南](docs/mobile-deployment.md)
- [移动客户端 WebSocket / 账户协议 v3](docs/mobile-websocket.md)
- [指令与功能说明](docs/commands.md)
- [QQ 官方 Bot 接入说明](docs/qq-official-bot.md)

## 开源协议

本项目基于 [GNU Affero General Public License v3.0 (AGPL-3.0)](LICENSE) 开源。任何基于本项目的二次开发、修改版本（包括修改后部署为网络服务的后端实例）均须遵循 AGPL-3.0 协议同步开源。

## 说明

- 本项目为 AI 辅助开发的产物，如有问题请附上日志提 Issue。
- 请勿提交 `config/`、`data/`、`logs/` 下的任何文件，它们包含密钥与用户数据。
