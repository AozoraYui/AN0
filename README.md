# AN0（Rust 独立后端 · `an0-rust` 分支）

> AN0 已完成从 TRSS-Yunzai Node.js 插件到**纯 Rust 独立后端**（14 Crate Workspace，零 Node.js / 零 Redis / 零 Python）的全量重构。
> 线上旧版云崽分支仍保留在 `main`，历史说明见 [README.legacy.md](README.legacy.md)。

## 定位

- **算力与状态中心（`an0-server`）**：单个 Rust 二进制统一承载账号与会话、身份映射、SQLite 记忆、纯 Rust 双模向量检索、模型调用与容灾、Agent 与 37 工具体系。不再依赖云崽、Node.js、Redis 或 Python 虚拟环境。
- **分布式 I/O 终端（[AN0-APP](http://192.168.2.194:3001/AozoraYui/AN0-APP)）**：Android 客户端是首要终端，通过 Mobile WebSocket v3 协议零改动直连，并已内建 WS v4 渐进增强（`TaskHub` 多终端实时任务订阅、跨设备管理员审批、输入草稿同步、受限工作区 64 MiB 分块文件 I/O）。
- **渠道插件（已内置标准网关与 QQ 双适配器）**：QQ 以即插即用插件形式接入——核心提供 `ChannelPlugin` Gateway（`0o600` Unix Socket / 回环 WS JSON-RPC 2.0），支持同进程或独立守护进程运行 `an0-plugin-napcat`（OneBot 11 正/反向 WS + 20 个 QQ 专属工具）与 `an0-plugin-qq-official`（QQ 官方 Bot WS/Webhook + OpenAPI v2），与移动端完全隔离。

## 进度

| 阶段 | 内容 | 状态 |
|---|---|---|
| **M0** | 工程骨架：配置、日志、协议类型、`an0.db` / `account.db` 双库兼容 | ✅ 已完成 |
| **M1** | LLM 网关、Mobile WS v3 服务端、独立主程序；AN0-APP 零改动直连 | ✅ 已完成并上线 |
| **M2** | 纯 Rust 向量检索（本地 ONNX / 云端 API 双模 + 内存 int8 并行加速）、联网工具、17 核心工具、Agent 引擎、定时总结 | ✅ 已完成并上线（75.9 万历史向量零重算迁移） |
| **M3** | `ChannelPlugin` 网关 + NapCat（OneBot 11 & 20 QQ 工具）+ QQ 官方 Bot 适配器 | ✅ 代码完成（生产联调见后续路线图 Phase 2） |
| **M4** | `TaskHub` 多终端协同与跨设备审批、受限工作区文件 I/O、SSE 增量流式、熔断冷却、`deploy/` 生产模板与 `an0` 快捷命令 | ✅ 已完成并上线（`systemd` 托管） |

后续演进规划（系统事件总线 `system_events`、QQ 生产联调、移动端工作区文件 I/O、受控 RSI 等）详见 [docs/ROADMAP.md](docs/ROADMAP.md)。

## 工作区结构

```
Cargo.toml                 # Cargo workspace（edition 2024，unsafe_code = forbid）
crates/
  an0-config/              # 配置模板初始化、多文档 YAML 解析与校验、热加载、原子写回
  an0-observability/       # 日志上下文、脱敏、北京时间按日轮转 + zstd 归档、tracing 桥接
  an0-protocol/            # WS v3 帧强类型定义、处理流程追踪、历史同步哈希
  an0-storage/             # an0.db / account.db、scrypt 账号体系、零 Redis 状态存储、历史媒体
  an0-llm/                 # 多模型组容灾、超时分级、SSE、图片/GIF 处理、内容安全、输出守卫
  an0-vector/              # vectors.db、SQL 权限预过滤余弦检索、双模 Embedder（本地 ONNX / 云端 API）、断点续传
  an0-net/                 # SSRF/DNS Pinning、三级 web_fetch（HTTP/CDP/Reader）、多引擎搜索、联网证据守卫、天气
  an0-tools/               # ToolRegistry + 17 个核心工具（原生 ripgrep/sysinfo/symlink 沙箱/tmux/绘图）+ 9 Skills
  an0-agent/               # Agent 状态机、5 层意图与授权门控、交互审批、自动 verify 门控、北京时区定时总结
  an0-mobile-ws/           # Mobile WS v3/v4 服务端（鉴权、限流、心跳、TaskHub 多终端协同与跨设备审批、受限工作区文件 I/O）
  an0-channel/             # ChannelPlugin SPI、UDS/WS JSON-RPC 2.0 网关、统一入站管道、畅聊、指令路由与幂等出站投递
  an0-plugin-napcat/       # OneBot 11 正/反向 WS 适配器、本地 QQ 表情解析、20 个 QQ 专属工具 + 独立守护进程二进制
  an0-plugin-qq-official/  # QQ 开放平台 OAuth2/WS/Webhook（Ed25519 验签）、msg_seq 被动计数、富媒体上传 + 独立守护进程二进制
  an0-server/              # 独立主程序（移动端 + 渠道网关 + 向量 + 定时总结）+ an0-test-fixture（AN0-APP 联调夹具）
config_template/           # 默认配置模板（首次启动自动复制到 config/，含 channels.yaml）
deploy/                    # 跨发行版安装与运维工具（bin/an0 快捷命令、install.sh、systemd/Nginx/FRP 模板、迁移 SOP）
data/qq_face_map.json      # 静态 QQ 表情映射表（零网络本地解析）
skills/                    # 9 个标准 Skill 引导文件（统一覆盖移动端与 QQ 渠道 37 个注册工具）
```

## 构建与运行

需要 Rust **1.91+**（核心依赖均已纯 Rust 或内置静态编译，仅动态链接基础 `libc` / `libm` / `libgcc_s`，适配主流 Linux 发行版）。

### 一键编译与安装（推荐，跨 Linux 发行版）

```bash
# 编译并安装 `an0` 快捷命令与 `an0-server` 至 /usr/local/bin（自动适配 systemd 与 SELinux）
sh deploy/install.sh --build --systemd

# 之后即可用简短命令管理服务端：
an0                 # 智能启动（systemd 环境拉起服务，无 systemd 时支持 -d 后台 PID 启动）
an0 stop            # 优雅停止服务（兼容 systemd 与无 systemd PID 模式）
an0 status          # 查看运行模式、目录、进程状态与 /healthz /readyz
an0 restart         # 重启服务并自动探活
an0 log -f          # 实时跟踪当日结构化日志
an0 events          # 终端速查 events.db 系统事件与未读告警
an0 doctor          # 一键环境与生产健康体检（配置、SELinux、三库、磁盘/内存、探活）
an0 plugin status napcat  # 管理独立 QQ 插件守护进程（napcat | qq-official）
an0 deploy --pull   # 拉取最新代码、重新编译安装并重启探活（失败自动回滚）
```

### 手动构建运行

```bash
cargo build --release --bin an0-server
./target/release/an0-server
```

首次启动会把 `config_template/` 复制到 `config/`。启用移动端服务需要：

1. 在 `config/models_config.yaml` 填写模型供应商与模型组；
2. 在 `config/mobile_ws.yaml` 设置 `enabled: true`（默认监听 `127.0.0.1:8700`，路径 `/ai-plugin/mobile`）；
3. 公网访问通过同机 Nginx HTTPS/WSS 反代到该端口。

服务提供 `/healthz` 与 `/readyz` 健康检查，收到 `SIGTERM` / `SIGINT` 时优雅停机。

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

默认以当前工作目录为根，可通过环境变量单独指定：

| 变量 | 默认值 |
|---|---|
| `AN0_ROOT` | 当前工作目录 |
| `AN0_CONFIG_DIR` | `$AN0_ROOT/config` |
| `AN0_CONFIG_TEMPLATE_DIR` | `$AN0_ROOT/config_template` |
| `AN0_DATA_DIR` | `$AN0_ROOT/data` |
| `AN0_LOG_DIR` | `$AN0_ROOT/logs` |
| `AN0_WORKSPACE_DIR` | `$AN0_ROOT` |
| `AN0_SKILLS_DIR` | `$AN0_ROOT/skills` |

### 从旧版迁移与生产部署

Rust 后端直接读取旧版生成的 `data/` 数据库（含旧路径自动迁移），账号密码、会话、历史记录与同步哈希保持兼容。完整 `systemd` 单元、Nginx/FRP 配置模板及灰度切换/回滚步骤见 [deploy/MIGRATION_SOP.md](deploy/MIGRATION_SOP.md)。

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

与 AN0-APP 真实联调（Kotlin 侧 `AnoSocketTest` 直接驱动 Rust 夹具）：

```bash
cargo build --bin an0-test-fixture
cd ../AN0-APP
NODE_BINARY=/path/to/AN0/target/debug/an0-test-fixture \
  ./gradlew testDebugUnitTest --tests an0.assistant.a01.data.AnoSocketTest
```

## 说明

- 本项目为 AI 辅助开发的产物，如有问题请附上日志提 issue。
- 请勿提交 `config/`、`data/`、`logs/` 下的任何文件，它们包含密钥与用户数据。
