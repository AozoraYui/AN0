# AN0 完整部署与运维指南

本文档面向拿到 **AN0** 源码并希望从零搭建个人自托管实例的用户，完整覆盖 **AN0 独立 Rust 服务端（`an0-server`）编译安装、核心配置与纯 Rust 向量记忆、域名与 Cloudflare DNS 配置、Let's Encrypt TLS 证书自动签发与续期、Nginx HTTPS/WSS 反向代理、FRP 内网穿透（PROXY Protocol v2 真实 IP 透传）、防火墙/SELinux 放行、全链路自检、AN0 Android 客户端首次对接与日常升级维护**。

> AN0 现已完全重构为**纯 Rust 单二进制独立后端**，**不需要** Node.js、Python、Redis、ChromaDB 或 Yunzai 即可独立运行。如需额外对接 QQ（NapCat / QQ 官方 Bot）或云崽，请参阅 [外部渠道插件与 QQ / 云崽接入指南](channel-plugins.md)；如需查阅底层 WebSocket 帧格式，请参阅 [移动客户端 WebSocket / 账户协议 v3/v4](mobile-websocket.md)。

---

## 目录

1. [整体架构与准备清单](#1-整体架构与准备清单)
2. [第一步：获取源码与编译安装 AN0 本体](#2-第一步获取源码与编译安装-an0-本体)
3. [第二步：初始化核心配置与模型 / 向量记忆](#3-第二步初始化核心配置与模型--向量记忆)
4. [第三步：域名与 Cloudflare DNS 配置](#4-第三步域名与-cloudflare-dns-配置)
5. [第四步：申请受信任的 TLS 证书与自动续期（Cloudflare DNS-01）](#5-第四步申请受信任的-tls-证书与自动续期cloudflare-dns-01)
6. [第五步：配置 Nginx 反向代理（公网直连 / FRP 穿透 / Cloudflare CDN）](#6-第五步配置-nginx-反向代理公网直连--frp-穿透--cloudflare-cdn)
7. [第六步：防火墙、云安全组与 SELinux 放行检查](#7-第六步防火墙云安全组与-selinux-放行检查)
8. [第七步：上线前全链路一键自检](#8-第七步上线前全链路一键自检)
9. [第八步：AN0 Android 客户端首次连接、管理员提权与好友邀请](#9-第八步an0-android-客户端首次连接管理员提权与好友邀请)
10. [第九步：可选接入外部渠道插件（QQ / 云崽）](#10-第九步可选接入外部渠道插件qq--云崽)
11. [第十步：日常升级维护与高频故障排查速查表](#11-第十步日常升级维护与高频故障排查速查表)

---

## 1. 整体架构与准备清单

### 三条硬性安全边界

在开始配置网络前，先明确 AN0 移动通信层的三条安全红线（也是不能直接用 `ws://公网IP:8700` 裸连的原因）：

1. **服务端仅监听回环地址**：`an0-server` 内置的 Mobile WS 服务固定绑定 `127.0.0.1`（默认 `127.0.0.1:8700`），不直接暴露到公网网卡。
2. **远程连接强制合法 `wss://`**：[AN0-APP](https://github.com/AozoraYui/AN0-APP) 仅对本机调试地址（`127.0.0.1` / `localhost` / `10.0.2.2`）允许明文 `ws://`；所有远程访问强制 `wss://`（TLS 1.2/1.3），并严格校验证书完整信任链（`fullchain.pem`）与域名（SNI），绝不绕过自签或过期证书。
3. **HTTP Upgrade 握手级鉴权**：客户端握手时必须在请求头携带 `Authorization: Bearer <43位接入凭据>`，未授权探测在进入业务层前直接返回 `401`。

### 两种推荐部署拓扑

#### 拓扑 A：公网云服务器单机部署（最简洁）

```text
AN0 Android 客户端
   │  wss://an0.example.com:8443/an0/mobile-client
   ▼
公网云服务器 Nginx（监听 0.0.0.0:8443，终结 TLS，覆盖真实客户端单 IP）
   │  http://127.0.0.1:8700/an0/mobile-client (WebSocket Upgrade)
   ▼
an0-server（仅监听 127.0.0.1:8700，trust_proxy: true）
```

> **端口避坑**：单机部署时，Nginx 对外监听的公网端口（如 `443` 或 `8443`）**不能**与 `config/mobile_ws.yaml` 中的 `port`（默认 `8700`）相同，否则会发生端口冲突。若希望公网端口就是 `8700`，把 `mobile_ws.yaml` 的内部 `port` 改为 `18700`，Nginx 监听 `8700` 反代到 `127.0.0.1:18700` 即可。

#### 拓扑 B：内网主机 / 家用服务器 + 公网 FRP 穿透（推荐自建方案）

当 AN0 跑在内网 Linux 主机 / NAS（算力与磁盘充裕，但无公网 IP 或无 80/443 端口）时，可用一台轻量公网云服务器跑 `frps` 进行 TCP 穿透：

```text
AN0 Android 客户端
   │  wss://an0.example.com:8700/an0/mobile-client（可选配直连 IP: 203.0.113.10）
   ▼
公网云服务器 frps（203.0.113.10，对外开放 TCP 8700）
   │  FRP 隧道（透传 TLS 密文流 + PROXY Protocol v2 真实客户端 IP）
   ▼
内网主机 frpc ──▶ 内网主机 Nginx（127.0.0.1:8743，解析 PROXY Protocol + 终结 TLS）
                     │  http://127.0.0.1:8700/an0/mobile-client
                     ▼
                 内网主机 an0-server（127.0.0.1:8700，trust_proxy: true）
```

> **为何在内网主机 Nginx 终结 TLS？** 证书私钥（`privkey.pem`）全程留在内网机器，无需上传中转云服务器；经过 FRP 隧道的流量本身仍是完整 TLS 密文；开启 `PROXY Protocol v2` 后，内网 `an0-server` 仍能精准拿到每台手机的真实公网 IP，限流与防爆破按人头独立隔离。

### 部署前准备清单

| 序号 | 物料 | 说明 | 是否必需 |
| --- | --- | --- | --- |
| 1 | **Linux 服务器** | 主流 64 位发行版（Fedora / RHEL / Rocky / Debian / Ubuntu / Arch / Alpine 等，x86_64 或 aarch64），建议 ≥ 2 GB 内存（启用本地 ONNX 向量索引建议 ≥ 4 GB） | 必需 |
| 2 | **Rust 工具链** | **Rust 1.91+**（`rustc` + `cargo`，通过 `rustup` 安装）及基础 C 编译工具（`gcc` / `pkg-config`） | 必需 |
| 3 | **上游 LLM API** | 至少一个 OpenAI 兼容或支持的模型供应商 `base_url` 与 `api_key` | 必需 |
| 4 | **独立域名 / 子域名** | 如 `an0.example.com`，用于签发受 Android 系统信任的 TLS 证书 | 必需 |
| 5 | **域名 DNS 平台** | 推荐 **Cloudflare**（也支持阿里云/腾讯云等通过 `acme.sh` 签发证书） | 必需 |
| 6 | **Nginx 反向代理** | 需包含 `http_ssl_module`；使用 FRP 真实 IP 或 Cloudflare 小黄云时还需 `http_realip_module`（发行版官方包均默认内置） | 必需 |
| 7 | **AN0 Android 客户端** | 从 [AN0-APP Releases](https://github.com/AozoraYui/AN0-APP/releases) 下载或自行构建正式签名 APK（包名 `an0.assistant.a01`） | 必需 |

---

## 2. 第一步：获取源码与编译安装 AN0 本体

### 2.1 安装系统基础依赖与 Rust 1.91+

- **Fedora / RHEL / Rocky / AlmaLinux**：
  ```bash
  sudo dnf install -y git curl gcc gcc-c++ make pkgconfig nginx
  ```
- **Debian / Ubuntu**：
  ```bash
  sudo apt update
  sudo apt install -y git curl build-essential pkg-config nginx
  ```
- **安装 Rust 工具链**（如尚未安装或版本低于 1.91）：
  ```bash
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  source "$HOME/.cargo/env"
  rustc --version   # 确认 >= 1.91.0
  ```

### 2.2 克隆源码

```bash
git clone https://github.com/AozoraYui/AN0.git /opt/an0
cd /opt/an0
```

> 也可放在 `/root/AN0` 或 `$HOME/AN0`，下文以 `/opt/an0` 为例，安装脚本会自动定位当前目录。

### 2.3 编译与安装

#### 方式 A：一键跨发行版安装脚本（推荐）

`deploy/install.sh` 支持所有主流 Linux 发行版，会自动编译 release 二进制、原子安装 `an0` 快捷命令与 `an0-server` 到 `/usr/local/bin`、生成并启用 `systemd` 服务单元、自动执行 SELinux `restorecon`，并安装 `zsh`/`bash` Tab 补全：

```bash
# 仅编译安装 AN0 服务端本体 + 注册 systemd 服务
sh deploy/install.sh --build --systemd

# 如计划同时使用本地 QQ 插件（NapCat / QQ 官方 Bot），加上 --bins all：
# sh deploy/install.sh --build --bins all --systemd
```

常用安装参数：
- `--root <dir>`：显式指定 AN0 运行根目录（默认当前仓库根）
- `--bin-dir <dir>`：二进制安装路径（默认 `/usr/local/bin`）
- `--user <name> --group <name>`：指定 systemd 运行用户/组（默认当前用户）
- `--bins server|all`：`server` 仅编译 `an0-server`；`all` 同时编译 `an0-plugin-napcat` 与 `an0-plugin-qq-official`
- `--restart` / `--no-restart`：升级安装后是否立即重启并探活 `/healthz`（探活失败自动回滚到上一版本二进制）

#### 方式 B：手动编译与无 systemd 运行（Docker / WSL / OpenRC / 开发调试）

```bash
cargo build --release --bin an0-server

# 直接前台启动（方便首次查看控制台输出的 43 位全局接入码）
./target/release/an0-server

# 或先安装快捷命令，再以后台 PID 模式运行（无需 systemd）：
sh deploy/install.sh
an0 start --daemon
```

### 2.4 `an0` 运维命令与目录/环境变量速查

安装完成后，可在任意目录使用 `an0` 快捷命令：

| 命令 | 说明 |
| --- | --- |
| `an0` / `an0 start` | 智能启动（systemd 托管时拉起服务；无 systemd 时加 `-d` 后台 PID 运行） |
| `an0 stop` / `an0 restart` | 优雅停止（发送 `SIGTERM` 清理后台作业与刷盘 WAL）/ 重启并探活 |
| `an0 status` | 查看根目录、二进制路径、运行模式、PID 与 `/healthz` `/readyz` |
| `an0 run` | 前台直跑调试（便于观察控制台输出与首次生成的接入码） |
| `an0 log -f` | 实时跟踪当日结构化日志（`an0 log --journal -f` 查看 journald） |
| `an0 events` | 终端速查 `events.db` 系统事件与未读告警（支持 `--unacked` / `--severity`） |
| `an0 doctor` | 一键环境与生产健康体检（配置、SELinux、四库、磁盘占用、探活） |
| `an0 plugin list` | 查看 `plugins/` 下发现的渠道插件状态 |
| `an0 deploy --pull` | 拉取最新代码、编译安装、重启并探活（失败自动回滚） |

**运行时目录布局**（默认位于 `$AN0_ROOT` 下，可通过 `AN0_ROOT`、`AN0_CONFIG_DIR`、`AN0_DATA_DIR`、`AN0_LOG_DIR`、`AN0_WORKSPACE_DIR`、`AN0_SKILLS_DIR`、`AN0_PLUGINS_DIR` 覆盖）：

```text
<AN0_ROOT>/
├── config/                        # 运行时配置文件（首次启动自动从 config_template/ 复制，勿提交 git）
├── data/
│   ├── database/an0.db            # 主记忆库（对话历史、FTS5 索引、摘要检查点、个人档案、Goal、Schedule、Lessons）
│   ├── database/vectors.db        # 纯 Rust 向量语义检索索引（SQLite 存储，支持 int8 量化加速）
│   ├── database/events.db         # 系统事件总线与告警审计库
│   ├── mobile_client_db/account.db# 移动端账号、会话、邀请码、QQ/官 Bot 身份绑定库（0700/0600 权限）
│   └── mobile_client/             # 移动端持久化原图与 AI 生成图
├── logs/                          # 北京时间按日轮转日志（自动 zstd 归档历史日志）
├── plugins/                       # 可选外部渠道插件目录（默认全部 enabled: false）
└── skills/                        # 内置 7 个核心 Skill 引导文件
```

> 生产环境建议把环境变量放在 `/etc/an0/an0.env`（参考 `deploy/systemd/an0.env.example`）并设 `chmod 600`。

---

## 3. 第二步：初始化核心配置与模型 / 向量记忆

首次运行 `an0-server` 时会自动把 `config_template/` 复制到 `config/`，也可以先手动初始化再改配置：

```bash
cd /opt/an0
mkdir -p config
for f in config_template/*; do cp -n "$f" config/; done
chmod 600 config/*.yaml
```

### 3.1 `config/ai_name.yaml`（AI 助手称呼）

```yaml
name: "诺亚"
```

### 3.2 `config/models_config.yaml`（模型供应商、分组与功能开关）

该文件采用多文档 YAML（以 `---` 分隔），核心配置分为以下几段：

1. **供应商、独立模型与三档模型组（`flash` / `pro` / `ultra`）**：
   ```yaml
   providers:
     - id: "my-provider"
       name: "主供应商"
       base_url: "https://api.example.com/v1"   # 到 /v1 为止，末尾不要带斜杠
       api_key: "sk-replace-with-your-key"

   models:
     - id: "gemini-2.5-flash"
       alias: "flash-chat"
       provider: "my-provider"
       multimodal: true
       supports_native_tools: true
     - id: "gemini-2.5-pro"
       alias: "pro-chat"
       provider: "my-provider"
       multimodal: true
       supports_native_tools: true
     - id: "gemini-2.5-flash-image"
       alias: "flash-draw"
       provider: "my-provider"
       multimodal: true

   model_groups:
     flash:
       chat_models: ["flash-chat"]
       draw_models: ["flash-draw"]
     pro:
       chat_models: ["pro-chat", "flash-chat"]  # 按顺序自动容灾
       draw_models: ["flash-draw"]
     ultra:
       chat_models: []
       draw_models: []
   ```

2. **纯 Rust 混合向量记忆（可选，强烈推荐）**：
   AN0 内置 **中文 FTS5（`trigram`）+ 向量 RRF 混合召回**，完全由 Rust 原生驱动，**无需安装 Python 或 ChromaDB**。支持两种 Embedding 模式，任选其一写入 `config/models_config.yaml` 功能开关段：

   - **模式一：本地 ONNX 推理（零外部 API 费用，数据不出本机）**
     将 `model.onnx` 与 `tokenizer.json`（如 `shibing624/text2vec-base-chinese` 导出的 ONNX 文件）放到服务器任意目录后配置：
     ```yaml
     enable_vector_memory: true
     vector_memory:
       enabled: true
       auto_context_max_chars: 6000
       embedding:
         provider: local_onnx
         batch_size: 32
         local_onnx:
           model_name: "shibing624/text2vec-base-chinese"
           model_path: "/opt/an0/models/text2vec/model.onnx"
           tokenizer_path: "/opt/an0/models/text2vec/tokenizer.json"
           pooling: "mean"
           normalize: true
           intra_threads: 4
           max_seq_len: 128
     ```
   - **模式二：远程 OpenAI 兼容 Embedding API（极省内存，开箱即用）**
     ```yaml
     enable_vector_memory: true
     vector_memory:
       enabled: true
       auto_context_max_chars: 6000
       embedding:
         provider: remote_api
         batch_size: 32
         remote_api:
           base_url: "https://api.example.com/v1"
           api_key: "sk-embedding-key"        # 留空也可读取环境变量 AN0_EMBEDDING_API_KEY
           model: "text-embedding-3-small"
           dimensions: 1536                   # 可选，不填自动探测并锁定维度
           timeout_ms: 30000
           use_proxy: false
     ```

3. **常用 Agent 与工具开关**（所有开关均与 `enable_web_search` 平级，不要缩进）：
   ```yaml
   enable_web_search: true                    # 联网搜索（默认免费多引擎，也可配 tavily/exa/searxng 等）
   enable_web_fetch: true                     # 网页抓取（管理员/主人可用）
   web_fetch_allowed_private_origins: []      # 自建 Gitea 等内网 origin 白名单，如 ["http://127.0.0.1:3001"]
   enable_shell_exec: false                   # 高危：允许管理员运行服务器 Shell 与结构化工作区工具
   enable_shell_session: false                # 高危：允许管理员操作持久 tmux 会话
   enable_content_safety: true                # 输入内容安全审核（推荐开启）
   agent_engine_mode: auto                    # auto | native | legacy
   shell_sandbox_mode: workspace_write        # Linux 下启用 Landlock / bwrap 沙箱隔离
   agent_subagent_enabled: true               # 只读探索子代理 subagent_explore
   agent_schedule_enabled: true               # 通用宿主定时日程调度器
   agent_auto_triage_enabled: false           # 是否开启 events.db 高优告警只读自动巡检
   agent_mcp_enabled: false                   # 是否加载 config/mcp.yaml 外部 MCP 服务器
   ```

   如需挂载外部 MCP 服务器，开启 `agent_mcp_enabled: true` 并新建 `config/mcp.yaml`：
   ```yaml
   servers:
     - name: "docs"
       transport: "stdio"                     # stdio | streamable_http
       command: "npx"
       args: ["-y", "@example/mcp-server"]
       read_only_tools: ["search_docs"]       # 显式标记只读工具以允许并发执行
       timeout_ms: 30000
       enabled: true
   ```

### 3.3 `config/mobile_ws.yaml`（移动端 WebSocket 服务）

编辑 `config/mobile_ws.yaml`，重点核对以下核心字段（完整字段说明见文件注释）：

```yaml
# 启用移动客户端服务
enabled: true

# 本机回环端口（固定绑定 127.0.0.1，不暴露公网）
port: 8700

# WebSocket 握手路径：
# 1. 建议自定义为非默认路径（如 /an0/mobile-client）；
# 2. 末尾不要带斜杠 /；
# 3. 必须与下文 Nginx 的 location = ... 以及手机端填写的地址完全一致！
path: /an0/mobile-client

# 注册策略：
# - 首次部署机主尚未注册首个账号时，可先设为 open；
#   注册完你的首个账号并在手机端提权为管理员后，直接在 App 内一键切为 invite_only；
# - 日常运行强烈推荐 invite_only（仅凭管理员签发的限时邀请码注册）。
registration_mode: open
registration_enabled: true

# 经同机 Nginx 反向代理（并按第 6 节正确覆盖单值 X-Forwarded-For 与 X-Forwarded-Proto: https）后设为 true！
trust_proxy: true

# 默认与允许切换的对话模型组
model_group: flash
allowed_model_groups: [flash, pro, ultra]

# 开启三态绘图（关闭绘图 / 对话绘图 / 仅绘图）与作图预设
draw_image_enabled: true

# 限流与超时（大回复/多轮 Agent 建议保持 600s 或 0 不设总超时）
max_connections: 24
max_unauthenticated_connections: 8
max_connections_per_ip: 12
max_connections_per_account: 3
auth_timeout_seconds: 180
request_timeout_seconds: 600
max_tokens: 16384

# 可选：AN0-APP 版本更新检测的公开 HTTPS Releases 地址（支持 Gitea / Forgejo / GitHub）
app_releases_url: "https://github.com/AozoraYui/AN0-APP/releases"
# 可选：同机 Nginx 反代的高速直连 Releases 地址（优先使用，失败回退 app_releases_url）
app_releases_direct_url: ""

# 可选：是否在管理员会话中注入最近 24h 未读 error/critical 系统事件极简提醒
system_events_digest_enabled: true
```

### 3.4 首次启动并保存 43 位全局服务器接入码

**首次启动建议前台跑一次**（或启动 systemd 后立即看 `journalctl`），把控制台一次性打印的 **43 位全局服务器接入码** 复制保存下来：

```bash
# 方式一：前台运行查看接入码（复制后按 Ctrl+C 退出，再用 `an0 start` 切回后台/systemd）
an0 run

# 方式二：若已通过 systemd 启动，从 journald 查看首次启动日志
an0 log --journal | grep -A 2 "服务器接入码"
```

> 数据库（`data/mobile_client_db/account.db`）仅保存接入码的 SHA-256 哈希，后续重启**不会**再次打印明文。如果遗失或泄露，在已接入的 QQ 渠道由主人发送 `#an0移动端重置接入码`（或删去旧 key 触发重建）即可在控制台生成新码。

---

## 4. 第三步：域名与 Cloudflare DNS 配置

以下假定你的主域名 `example.com` 已托管在 Cloudflare，准备将子域名 `an0.example.com` 用于 AN0 客户端访问，公网入口服务器 IP 为 `203.0.113.10`。

### 4.1 添加 DNS 记录

1. 登录 [Cloudflare Dashboard](https://dash.cloudflare.com/)，进入域名 `example.com`。
2. 左侧进入 **DNS → 记录 (Records) → 添加记录 (Add record)**：
   - **类型 (Type)**：`A`（若有公网 IPv6 可额外加一条 `AAAA`）
   - **名称 (Name)**：`an0`（完整域名 `an0.example.com`）
   - **IPv4 地址 (Content)**：`203.0.113.10`（单机部署填 AN0 服务器公网 IP；FRP 方案填**运行 `frps` 的公网云服务器 IP**）
   - **代理状态 (Proxy status)**：请务必按下方 4.2 选择！
   - **TTL**：自动 (Auto)

### 4.2 关键避坑：灰色云朵（仅 DNS） vs 橙色小黄云（已代理）

这是新部署最容易连不上的地方，请二选一严格遵守：

#### 方案一（强烈推荐）：关闭小黄云，使用「仅 DNS / DNS Only（灰色云朵）」
- **适用场景**：使用任意自定义端口（如 `8700`、`8743`、`9000`）、使用 FRP TCP 穿透、或追求最低延迟与大文件/原图无上限流式上传稳定性。
- **核心原因**：Cloudflare 免费/常规计划的橙色小黄云 **只转发固定 HTTPS 端口**（`443, 2053, 2083, 2087, 2096, 8443`）。**只要端口是 `8700` 等非列表端口且开了小黄云，客户端请求会被 Cloudflare 直接丢弃，表现为一直连接超时！**
- **配合 AN0-APP「直连 IP」效果更佳**：在手机连接页同时填写：
  - `服务器地址`：`wss://an0.example.com:8700/an0/mobile-client`
  - `直连 IP（可选）`：`203.0.113.10`
  客户端会直连 `203.0.113.10:8700` 绕过运营商 DNS 缓存/干扰，同时在 TLS 层仍发送 `SNI = an0.example.com` 并严格校验证书，速度和安全兼得。

#### 方案二（可选）：开启橙色小黄云「已代理 / Proxied」隐藏源站 IP
若确实需要借助 Cloudflare CDN 隐藏源站 IP，必须**同时满足全部 5 个条件**：
1. **端口限制**：对外端口必须为 `443`、`2053`、`2083`、`2087`、`2096` 或 `8443` 之一（**不能用 `8700`**）。
2. **SSL/TLS 模式**：在 Cloudflare **SSL/TLS → 概述** 中设为 **「完全（严格）/ Full (Strict)」**（绝不可用 Flexible）。
3. **开启 WebSockets**：在 Cloudflare **网络 (Network)** 中确认 **WebSockets** 为开启状态。
4. **客户端留空直连 IP**：不要填写源站 IP，让域名解析到 Cloudflare 边缘节点。
5. **Nginx 还原真实 IP**：配置第 6.3 节的 `real_ip_header CF-Connecting-IP;`，避免 `trust_proxy: true` 收到多级 IP 链返回 `403`。

---

## 5. 第四步：申请受信任的 TLS 证书与自动续期（Cloudflare DNS-01）

无论公网云服务器还是没有公网 80/443 端口的家用内网主机，都强烈推荐 **Certbot + Cloudflare DNS-01** 签发 Let's Encrypt 证书：全程通过 Cloudflare API 写临时 TXT 记录完成校验，**无需开放 80/443 端口**，且每 60 天自动续期。

> 以下操作在**运行 Nginx 的机器**上执行（拓扑 A 在公网服务器执行；拓扑 B 在**内网主机**执行）。

### 5.1 创建最小权限 Cloudflare API Token

> 安全建议：仅授予目标域名的 DNS 编辑权限，**不要**使用全局 Global API Key。

1. 点击 Cloudflare 右上角头像 → **我的个人资料 (My Profile)** → 左侧 **API 令牌 (API Tokens)** → **创建令牌 (Create Token)**。
2. 选择模板 **「编辑区域 DNS (Edit zone DNS)」** → **使用模板**：
   - **权限**：`区域 (Zone)` / `DNS` / `编辑 (Edit)`
   - **区域资源**：`包括 (Include)` / `特定区域 (Specific zone)` / 选择主域名 `example.com`
3. 创建并复制生成的 Token（仅展示一次）。

### 5.2 安装 Certbot 与 Cloudflare DNS 插件

- **Fedora / RHEL / Rocky / AlmaLinux**：
  ```bash
  sudo dnf install -y certbot python3-certbot-dns-cloudflare
  ```
- **Debian / Ubuntu**：
  ```bash
  sudo apt update
  sudo apt install -y certbot python3-certbot-dns-cloudflare
  ```

### 5.3 保存凭据并签发证书

```bash
sudo mkdir -p /root/.config/an0
sudo chmod 700 /root/.config/an0
sudo tee /root/.config/an0/cloudflare.ini >/dev/null <<'INI'
dns_cloudflare_api_token = 替换为你的_Cloudflare_API_Token
INI
sudo chmod 600 /root/.config/an0/cloudflare.ini

sudo certbot certonly \
  --dns-cloudflare \
  --dns-cloudflare-credentials /root/.config/an0/cloudflare.ini \
  --dns-cloudflare-propagation-seconds 60 \
  -d an0.example.com
```

成功后证书路径：
- **完整证书链（Nginx 必须用这个）**：`/etc/letsencrypt/live/an0.example.com/fullchain.pem`
- **私钥**：`/etc/letsencrypt/live/an0.example.com/privkey.pem`

> **重要提醒**：Android 系统严格校验证书中间链，Nginx 的 `ssl_certificate` **必须指向 `fullchain.pem`**。如果误指向同目录的 `cert.pem`，桌面浏览器可能会自动补全看似正常，但 Android 客户端必报 `TLS 安全连接失败`。

### 5.4 配置续期后自动重载 Nginx

```bash
sudo tee /etc/letsencrypt/renewal-hooks/deploy/an0-nginx-reload >/dev/null <<'HOOK'
#!/usr/bin/env bash
set -euo pipefail
case " ${RENEWED_DOMAINS:-} " in
    *" an0.example.com "*)
        if [[ -f /etc/nginx/conf.d/an0-mobile.conf ]]; then
            /usr/sbin/nginx -t
            systemctl reload nginx
        fi
        ;;
esac
HOOK
sudo chmod 700 /etc/letsencrypt/renewal-hooks/deploy/an0-nginx-reload

# 验证自动续期演练是否通畅
sudo certbot renew --dry-run
```

### 5.5 附：域名不在 Cloudflare 时的替代方案

- **公网云服务器且 80 端口空闲（Certbot HTTP-01）**：
  ```bash
  sudo certbot certonly --standalone -d an0.example.com
  ```
- **阿里云 DNS / 腾讯云 DNSPod 等国内 DNS 平台（`acme.sh` DNS-01）**：
  ```bash
  curl https://get.acme.sh | sh -s email=admin@example.com
  # 腾讯云 DNSPod 示例（阿里云为 Ali_Key / Ali_Secret 并用 --dns dns_ali）
  export DP_Id="你的_DNSPod_ID"
  export DP_Key="你的_DNSPod_Token"
  ~/.acme.sh/acme.sh --issue --dns dns_dp -d an0.example.com
  sudo mkdir -p /etc/nginx/ssl/an0.example.com
  ~/.acme.sh/acme.sh --install-cert -d an0.example.com \
    --key-file       /etc/nginx/ssl/an0.example.com/privkey.pem \
    --fullchain-file /etc/nginx/ssl/an0.example.com/fullchain.pem \
    --reloadcmd      "systemctl reload nginx"
  ```

---

## 6. 第五步：配置 Nginx 反向代理（公网直连 / FRP 穿透 / Cloudflare CDN）

先确认本机 Nginx 已编译必需模块（输出中应包含 `--with-http_ssl_module`；使用 FRP 真实 IP 或 Cloudflare CDN 时还需 `--with-http_realip_module`）：

```bash
nginx -V 2>&1 | tr ' ' '\n' | grep -E 'http_ssl_module|http_realip_module'
```

> 仓库已附带可直接复用的完整模板：[deploy/nginx/an0-mobile.conf.example](../deploy/nginx/an0-mobile.conf.example) 与 [deploy/frp/frpc-an0.toml.example](../deploy/frp/frpc-an0.toml.example)。

### 6.1 方案 A：公网云服务器单机直连（无 FRP）

假设 `an0-server` 监听 `127.0.0.1:8700`，Nginx 对外监听 TCP `8443`（或 `443`）。创建 `/etc/nginx/conf.d/an0-mobile.conf`：

```nginx
map $http_upgrade $an0_connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 8443 ssl;
    listen [::]:8443 ssl;
    http2 on;
    server_name an0.example.com;

    # 必须使用 fullchain.pem（含中间证书链）
    ssl_certificate     /etc/letsencrypt/live/an0.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/an0.example.com/privkey.pem;
    ssl_protocols TLSv1.2 TLSv1.3;
    ssl_session_timeout 1d;
    ssl_session_cache shared:AN0_SSL:10m;
    ssl_session_tickets off;

    # 匹配最大单帧 8 MiB + 分块上传开销
    client_max_body_size 16m;

    access_log /var/log/nginx/an0_access.log;
    error_log  /var/log/nginx/an0_error.log warn;

    # 精确匹配路径，必须与 config/mobile_ws.yaml 的 path 完全一致（末尾不带 /）
    location = /an0/mobile-client {
        proxy_pass http://127.0.0.1:8700/an0/mobile-client;
        proxy_http_version 1.1;

        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection $an0_connection_upgrade;
        # 透传握手必需的 Bearer 接入凭据
        proxy_set_header Authorization $http_authorization;

        # 关键安全项：强制覆盖为单个真实 IP！
        # 绝不能写成 $proxy_add_x_forwarded_for，否则会因多级 IP 链触发服务端 403
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto https;

        # 放宽长连接超时，关闭缓冲确保流式输出与大文件分块直传顺畅
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
        proxy_buffering off;
        proxy_request_buffering off;
    }

    # 可选：若同机自建 Gitea 存放 AN0-APP Releases，可只读反代作高速更新直连源（app_releases_direct_url）
    # location ~ ^/你的用户名/AN0-APP/(releases|attachments)/ {
    #     limit_except GET HEAD { deny all; }
    #     proxy_pass http://127.0.0.1:3001;
    #     proxy_http_version 1.1;
    #     proxy_set_header Host 127.0.0.1:3001;
    #     proxy_set_header X-Forwarded-Proto https;
    #     proxy_read_timeout 300s;
    #     proxy_buffering off;
    # }

    # 禁止公网访问 /healthz /readyz 及其他任意路径
    location / {
        return 404;
    }
}
```

检查配置并启动/重载 Nginx：

```bash
sudo nginx -t && sudo systemctl enable --now nginx && sudo systemctl reload nginx
```

此时客户端填写的服务器地址为：`wss://an0.example.com:8443/an0/mobile-client`（监听 `443` 时可省略端口号）。

### 6.2 方案 B：内网主机 + 公网 FRP 穿透（PROXY Protocol v2 真实 IP 透传）

如果使用 FRP 把内网机器穿透到公网服务器，默认纯 TCP 转发会让 Nginx 和 `an0-server` 看到的所有请求 IP 全是 `127.0.0.1`，导致所有用户挤占同一个 IP 的连接与限流配额。通过开启 **FRP `PROXY Protocol v2` + Nginx `real_ip`** 即可无损还原每台手机的真实公网 IP。

> **三处成对开启**：`frpc.toml`、`Nginx listen ... proxy_protocol`、`config/mobile_ws.yaml` 中的 `trust_proxy: true` 需同步生效。

1. **公网云服务器 `frps.toml`**：保持常规配置，并在云服务器安全组与系统防火墙放行远程映射端口（如 TCP `8700`）：
   ```toml
   bindPort = 7000
   auth.method = "token"
   auth.token = "替换为你的高强度FRP令牌"
   ```

2. **内网主机 `frpc.toml`**（要求 `frp v0.52+`，推荐 `v0.60+`）：
   ```toml
   serverAddr = "203.0.113.10"
   serverPort = 7000

   auth.method = "token"
   auth.token = "替换为你的高强度FRP令牌"

   [[proxies]]
   name = "an0-mobile-wss"
   type = "tcp"
   localIP = "127.0.0.1"
   localPort = 8743
   remotePort = 8700
   # 必须写成点分属性紧跟在 [[proxies]] 块内！切勿换行写成独立的 [transport] 节头！
   transport.proxyProtocolVersion = "v2"
   ```

3. **内网主机 Nginx `/etc/nginx/conf.d/an0-mobile.conf`**：
   仅监听回环 `127.0.0.1:8743`（不与 `an0-server` 的 `8700` 冲突），同时启用 `ssl` 与 `proxy_protocol`：
   ```nginx
   map $http_upgrade $an0_connection_upgrade {
       default upgrade;
       ''      close;
   }

   server {
       listen 127.0.0.1:8743 ssl proxy_protocol;
       http2 on;
       server_name an0.example.com;

       # 仅信任本机 frpc 传入的 PROXY Protocol v2，把 $remote_addr 还原为客户端真实公网 IP
       set_real_ip_from 127.0.0.1;
       real_ip_header proxy_protocol;

       ssl_certificate     /etc/letsencrypt/live/an0.example.com/fullchain.pem;
       ssl_certificate_key /etc/letsencrypt/live/an0.example.com/privkey.pem;
       ssl_protocols TLSv1.2 TLSv1.3;
       ssl_session_timeout 1d;
       ssl_session_cache shared:AN0_SSL:10m;
       ssl_session_tickets off;

       client_max_body_size 16m;

       access_log /var/log/nginx/an0_access.log;
       error_log  /var/log/nginx/an0_error.log warn;

       location = /an0/mobile-client {
           proxy_pass http://127.0.0.1:8700/an0/mobile-client;
           proxy_http_version 1.1;

           proxy_set_header Host $host;
           proxy_set_header Upgrade $http_upgrade;
           proxy_set_header Connection $an0_connection_upgrade;
           proxy_set_header Authorization $http_authorization;

           # 此时 $remote_addr 已是手机的真实公网 IP
           proxy_set_header X-Forwarded-For $remote_addr;
           proxy_set_header X-Forwarded-Proto https;

           proxy_read_timeout 3600s;
           proxy_send_timeout 3600s;
           proxy_buffering off;
           proxy_request_buffering off;
       }

       location / {
           return 404;
       }
   }
   ```

4. **校验并重载 Nginx 与 `frpc`**：
   ```bash
   sudo nginx -t && sudo systemctl enable --now nginx && sudo systemctl reload nginx
   frpc verify -c /path/to/frpc.toml
   sudo systemctl restart frpc
   ```

此时客户端填写：
- **服务器地址**：`wss://an0.example.com:8700/an0/mobile-client`
- **直连 IP（可选）**：`203.0.113.10`（公网 `frps` 服务器 IP）

### 6.3 方案 C：开启 Cloudflare 小黄云（CDN 代理）时的真实 IP 收敛

若按第 4.2 节「方案二」开启了 Cloudflare 橙色小黄云，在 6.1 的 `server { ... }` 块中加入以下回源网段信任配置（最新列表以 Cloudflare 官方 `ips-v4` / `ips-v6` 为准），将 `$remote_addr` 还原为单个真实用户 IP：

```nginx
    # Cloudflare IPv4 回源网段
    set_real_ip_from 173.245.48.0/20;
    set_real_ip_from 103.21.244.0/22;
    set_real_ip_from 103.22.200.0/22;
    set_real_ip_from 103.31.4.0/22;
    set_real_ip_from 141.101.64.0/18;
    set_real_ip_from 108.162.192.0/18;
    set_real_ip_from 190.93.240.0/20;
    set_real_ip_from 188.114.96.0/20;
    set_real_ip_from 197.234.240.0/22;
    set_real_ip_from 198.41.128.0/17;
    set_real_ip_from 162.158.0.0/15;
    set_real_ip_from 104.16.0.0/13;
    set_real_ip_from 104.24.0.0/14;
    set_real_ip_from 172.64.0.0/13;
    set_real_ip_from 131.0.72.0/22;
    # Cloudflare IPv6 回源网段
    set_real_ip_from 2400:cb00::/32;
    set_real_ip_from 2606:4700::/32;
    set_real_ip_from 2803:f800::/32;
    set_real_ip_from 2405:b500::/32;
    set_real_ip_from 2405:8100::/32;
    set_real_ip_from 2a06:98c0::/29;
    set_real_ip_from 2c0f:f248::/32;

    real_ip_header CF-Connecting-IP;
```

---

## 7. 第六步：防火墙、云安全组与 SELinux 放行检查

1. **云厂商安全组与系统防火墙**（在公网入口服务器放行对外端口，如 `8700` 或 `8443`）：
   ```bash
   # Fedora / RHEL (firewalld)
   sudo firewall-cmd --permanent --add-port=8700/tcp && sudo firewall-cmd --reload

   # Debian / Ubuntu (ufw)
   sudo ufw allow 8700/tcp
   ```
   同时务必在阿里云 / 腾讯云 / AWS / 华为云控制台的**安全组入方向规则**放行该 TCP 端口。

2. **Fedora / RHEL / CentOS 的 SELinux 网络连接策略（高频 502 元凶）**：
   SELinux 处于 `Enforcing` 模式时默认禁止 Nginx 连接本机 `8700` 等非标准端口，会导致 `502 Bad Gateway` 且 Nginx 错误日志出现 `(13: Permission denied) while connecting to upstream`。执行以下命令永久放行：
   ```bash
   sudo setsebool -P httpd_can_network_connect 1
   ```

---

## 8. 第七步：上线前全链路一键自检

### 8.1 服务端本机体检

```bash
an0 status
an0 doctor
curl -fsS http://127.0.0.1:8700/healthz
curl -fsS http://127.0.0.1:8700/readyz
```

确认 `an0 doctor` 核心项全绿、`/healthz` 与 `/readyz` 返回正常。

### 8.2 公网全链路 WebSocket 握手探针

在任意电脑终端执行这条**不带接入码**的探测命令，一次性校验 **DNS/直连 IP → 防火墙 → FRP → TLS 证书链 → Nginx 路径转发 → `trust_proxy` 真实 IP 校验**：

```bash
curl -i --resolve an0.example.com:8700:203.0.113.10 \
  https://an0.example.com:8700/an0/mobile-client \
  -H "Connection: Upgrade" \
  -H "Upgrade: websocket" \
  -H "Sec-WebSocket-Version: 13" \
  -H "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ=="
```

**预期成功响应（全链路 100% 正常）**：

```http
HTTP/1.1 401 Unauthorized
Server: nginx/...
Cache-Control: no-store
WWW-Authenticate: Bearer realm="AN0 Mobile"
X-AN0-Reject-Reason: server_access_denied
```

看到 `AN0 Mobile` 返回的 `401` 和 `X-AN0-Reject-Reason: server_access_denied`，即证明 TLS 证书、路径匹配、Upgrade 头与 `trust_proxy` 真实 IP 全部通过（返回 `401` 仅因探针未带 Bearer 接入码）。

再实时看一眼日志，确认记录到的是你的**真实公网 IP**（而非 `127.0.0.1`）：

```bash
an0 log --tail 10
tail -n 5 /var/log/nginx/an0_access.log
```

---

## 9. 第八步：AN0 Android 客户端首次连接、管理员提权与好友邀请

### 9.1 首次连接与注册首个账号

1. 在手机安装并打开 **AN0** 客户端（[AN0-APP](https://github.com/AozoraYui/AN0-APP)）。
2. 在连接页填写：
   - **服务器地址**：`wss://an0.example.com:8700/an0/mobile-client`（必须包含完整路径）
   - **直连 IP（可选）**：`203.0.113.10`（灰色云朵模式推荐填写；小黄云模式留空）
   - **服务器接入码**：粘贴第 3.4 步控制台输出的 **43 位全局服务器接入码**
3. 点击 **「连接服务器」**，切至注册页填写用户名（3–32 位字母/数字/`._-`）与密码（10–128 位）完成注册并登录。

### 9.2 将自己的账号提权为移动端管理员

移动端管理员身份必须经由「客户端发起 + 服务器物理控制台一次性授权码确认」双因子授权：

1. 登录进入 App → **设置 → 关于 AN0**，**连续点击版本号 16 次**唤出隐藏的 **「管理员授权」** 入口。
2. 点击 **「申请管理员身份」**，查看服务器控制台（或执行 `an0 log --journal -n 20`）获取 5 分钟有效的一次性授权码。
3. 在手机提交该授权码，服务端自动将账号 UUID 原子写入 `config/mobile_ws.yaml` 的 `admin_account_ids`。
4. 成为管理员后，建议立即在 App **「设置 → 管理 → 邀请码管理」** 将注册策略从 `开放注册 (open)` 切换为 **`仅邀请码 (invite_only)`**（实时持久化写回 `config/mobile_ws.yaml`，无需重启服务端）。

### 9.3 邀请好友（无需泄露全局接入码）

1. 管理员在 App **「设置 → 管理 → 邀请码管理」** 选择生效窗口期（1 分钟–7 天自定义）与可用次数，生成后点击 **「复制完整邀请信息」** 发给好友。
2. 好友复制整段信息后打开 AN0，点击 **「从剪贴板获取」** 一键自动填入服务器地址、直连 IP、临时接入码与邀请码。
3. 好友完成注册（或已有账号免邀请码直接登录换机）后，服务端会自动为其签发个人专属接入凭据 `client_access_code` 静默替换本地临时码，全程不暴露主接入码。

### 9.4 绑定 QQ 共享记忆（如同时接入了 QQ 渠道）

- **方式一（新好友最省心）**：签发邀请码时填写对方 QQ 号，注册瞬间自动绑定。
- **方式二（已注册账号推荐）**：在 App「设置 → 记忆与数据 → QQ 记忆与本地缓存」生成短验证指令 `#an0绑定 <用户名> <验证码>`，用本人普通 QQ 发送给机器人即可实时完成双向绑定。
- **方式三（管理员代管 / 官 Bot 场景）**：管理员在 App「设置 → 管理 → 用户管理」直接为目标账号绑定、更换或解绑 QQ 号（或通过主人私聊发送 `#an0移动端绑定码 <QQ号>` 获取控制台一次性码）。

---

## 10. 第九步：可选接入外部渠道插件（QQ / 云崽）

AN0 本体不含任何聊天平台协议代码，如需让 QQ 协议端、QQ 官方机器人或既有云崽 Bot 与 AN0 互通记忆和 Agent 能力，只需按需启用对应插件（与移动端完全故障隔离）：

1. **直连 NapCat（OneBot 11）**：
   编译 `cargo build --release -p an0-plugin-napcat`，将 `plugins/qq-napcat/config.template.yaml` 复制为 `plugins/qq-napcat/config.yaml`，把 `enabled: false` 改为 `enabled: true` 并填入连接信息后重启 `an0-server`（由服务端自动托管拉起）。
2. **直连 QQ 官方机器人（OpenAPI v2）**：
   编译 `cargo build --release -p an0-plugin-qq-official`，将 `plugins/qq-official/config.template.yaml` 复制为 `plugins/qq-official/config.yaml`，把 `enabled: false` 改为 `enabled: true` 并填入 AppID / Secret 后重启 `an0-server`。
3. **云崽 ↔ AN0 双向对接（[AN0-Yunzai-Adapter](https://github.com/AozoraYui/AN0-Yunzai-Adapter)）**：
   在 `config/channels.yaml` 中将 `gateway.enabled` 设为 `true` 并配置 `auth_token`，将独立仓库 `AN0-Yunzai-Adapter` 安装到云崽 `plugins/` 目录并启用即可。

完整配置、安全边界与指令说明详见 **[外部渠道插件与 QQ / 云崽接入指南](channel-plugins.md)**。

---

## 11. 第十步：日常升级维护与高频故障排查速查表

### 11.1 日常升级与备份

```bash
# 一键拉取最新代码、编译安装、重启并自动探活（探活失败自动回滚旧二进制）
an0 deploy --pull

# 若启用了本地 QQ 插件，连同插件二进制一起更新：
an0 deploy --pull --all

# 查看未读系统告警与运行体检
an0 events --unacked
an0 doctor

# 定期冷备份四库与配置（建议先 an0 stop 确保 SQLite WAL 落盘）
TS=$(date +%Y%m%d-%H%M%S)
mkdir -p "/opt/an0/backups/$TS"
cp -a /opt/an0/config /opt/an0/data/database /opt/an0/data/mobile_client_db "/opt/an0/backups/$TS/"
```

### 11.2 高频故障排查速查表

| 现象 / 客户端提示 | HTTP 状态码 / 错误码 | 根因 | 解决方法 |
| --- | --- | --- | --- |
| 一直转圈后提示 **「连接失败」** | 无 HTTP 响应（TCP 超时/拒绝） | 1. Cloudflare 开了橙色小黄云但端口用了 `8700` 等非标准端口；<br>2. 云服务器安全组或防火墙未放行端口；<br>3. `frpc` / Nginx 未运行；<br>4. 运营商 DNS 未刷新。 | 1. 非 `443/8443` 端口务必将 Cloudflare 设为**灰色云朵（仅 DNS）**；<br>2. 检查安全组、`firewalld`/`ufw`、`systemctl status nginx frpc`；<br>3. 客户端选填「直连 IP」。 |
| **「TLS 安全连接失败」** | `SSLHandshakeException` | 1. Nginx `ssl_certificate` 误配成 `cert.pem` 缺少中间链；<br>2. 使用自签或已过期证书；<br>3. `frpc` 与 Nginx 的 `proxy_protocol` 没有成对开启。 | 1. 确保 `ssl_certificate` 指向 **`fullchain.pem`** 并重载 Nginx；<br>2. 检查 `frpc.toml` 的 `transport.proxyProtocolVersion = "v2"` 与 Nginx `listen ... proxy_protocol` 成对匹配。 |
| **「服务器证书与地址中的域名不匹配」** | `SSLPeerUnverifiedException` | 在 `wss://` 地址中直接写了公网 IP，或域名不在证书 SAN 列表中。 | `服务器地址` 必须填域名（如 `wss://an0.example.com:8700/an0/mobile-client`），把 IP 填在下方「直连 IP」。 |
| **HTTP 502 Bad Gateway** | `502` | 1. `an0-server` 未启动或 `mobile_ws.yaml` 中 `enabled: false`；<br>2. `proxy_pass` 端口与 `mobile_ws.yaml` 不一致；<br>3. Fedora/RHEL SELinux 阻止 Nginx 连本机端口；<br>4. Nginx 开启了 `proxy_protocol` 但 `frpc` 未开启（日志见 `broken header while reading PROXY protocol`）。 | 1. 运行 `an0 status` 与 `an0 doctor`；<br>2. 执行 `sudo setsebool -P httpd_can_network_connect 1`；<br>3. 查看 `/var/log/nginx/an0_error.log`。 |
| **「服务器拒绝了连接」** | `403`（`invalid_endpoint` / `invalid_proxy`） | 1. 客户端 URL 路径、Nginx `location`、`mobile_ws.yaml` 的 `path` 三处不一致（例如末尾多了 `/`）；<br>2. 开启了 `trust_proxy: true`，但 Nginx 漏配 `X-Forwarded-Proto https` 或误用 `$proxy_add_x_forwarded_for` 传入多 IP 链。 | 1. 核对三处路径完全一致且末尾无 `/`；<br>2. 确保 Nginx 固定写 `proxy_set_header X-Forwarded-For $remote_addr;` 与 `proxy_set_header X-Forwarded-Proto https;`。 |
| **「服务器接入码无效」** | `401`（`server_access_denied`） | 1. 接入码填错，或临时接入码已过期/用完/被撤销；<br>2. 服务端处于 `closed` 模式；<br>3. 执行过 `#an0移动端重置接入码` 使旧码失效。 | 1. 重新核对 43 位主接入码，或由管理员重签限时邀请码；<br>2. 使用新码重新连接。 |
| **「操作太频繁」或「服务器繁忙」** | `429` / `503` | 经过 FRP 或反向代理未透传真实客户端 IP，导致所有人共用 `127.0.0.1` 挤占限额。 | 按第 6.2 节开启 FRP `PROXY Protocol v2` + Nginx `real_ip` + `trust_proxy: true`。 |
| 深度推理、绘图或长任务约 60 秒后断连 | WebSocket 异常关闭 | Nginx 未覆盖默认的 `proxy_read_timeout 60s`。 | 在 Nginx `location` 中显式配置 `proxy_read_timeout 3600s; proxy_send_timeout 3600s;` 并重载。 |
