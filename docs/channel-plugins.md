# 外部渠道插件与 QQ / 云崽接入指南

AN0 服务端本体（`an0-server`）**完全剥离了聊天平台协议代码**，默认只服务于移动端（[AN0-APP](https://github.com/AozoraYui/AN0-APP)）。如需接入 QQ 协议端（OneBot 11 / NapCat）、QQ 官方机器人（OpenAPI v2）或既有 TRSS-Yunzai / Miao-Yunzai 实例，AN0 提供了统一、故障隔离的 **渠道插件网关（`ChannelPlugin` Gateway）**。

> 所有外部渠道均默认关闭（`enabled: false`）。即使某个外部渠道插件崩溃或断网，也**完全不会影响** `an0-server` 本体与移动端的正常运行。

---

## 1. 网关架构与 `config/channels.yaml`

AN0 通过全双工 **JSON-RPC 2.0 网关**（支持本机回环 WebSocket 与 Linux `0o600` Unix Domain Socket）对接外部插件：

- 外部插件向 AN0 上报消息/群事件（`channel.event`），并注册自己提供的平台工具与 Skill；
- AN0 统一处理权限、身份映射、记忆读写、Agent 推理与安全审核后，再反调插件执行发消息（`channel.send_message`）、合并转发（`channel.send_forward`）或平台工具（`channel.call_tool`）。

核心配置位于 `config/channels.yaml`（由 `config_template/channels.yaml` 复制生成）：

```yaml
gateway:
  enabled: false                     # 若仅使用 plugins/ 下的本地插件且设为 true，会自动按需启动网关；
                                     # 若使用独立外部适配器（如 AN0-Yunzai-Adapter），必须设为 true
  ws_bind: "127.0.0.1:8702"          # 仅监听回环地址，绝不直接暴露公网
  ws_path: "/an0/channel-plugin"
  unix_socket: ""                    # 可选 UDS 路径（如 /run/an0/plugins.sock，Linux 推荐）
  auth_token: ""                     # 建议配置高强度随机 Token（也可用环境变量 AN0_CHANNEL_PLUGIN_TOKEN 注入）

plugins:
  auto_start_enabled: true           # 是否自动扫描 <AN0_ROOT>/plugins/ 并托管其中 enabled: true 的插件
```

使用以下命令查看已发现的本地插件及启用状态：

```bash
an0 plugin list
# 或直接运行：
an0-server plugins
```

---

## 2. 方式一：本地插件 `plugins/qq-napcat`（OneBot 11 / NapCat）

适用于直连 NapCat / Lagrange 等标准 OneBot 11 实现，自带 **20 个 QQ 专属工具**（群成员/群列表查询、禁言、踢人、改群名片、精华消息、入群审批、群文件浏览与上传、表情回应、跨群代发、遥控退群等）、QQ 表情映射表及 4 个专属 Skill。

### 启用步骤

1. **编译插件二进制**：
   ```bash
   # 使用一键脚本同时编译并安装服务端 + 插件二进制：
   sh deploy/install.sh --build --bins all

   # 或手动编译：
   cargo build --release -p an0-plugin-napcat
   ```
2. **创建并启用插件配置**：
   ```bash
   cp -n plugins/qq-napcat/config.template.yaml plugins/qq-napcat/config.yaml
   chmod 600 plugins/qq-napcat/config.yaml
   ```
   编辑 `plugins/qq-napcat/config.yaml`，将 `enabled` 改为 `true` 并填入实例信息（推荐 `reverse_ws`，由 NapCat 主动连接插件）：
   ```yaml
   enabled: true

   instances:
     - enabled: true
       plugin_id: "napcat-main"
       bot_id: "123456789"              # 机器人 QQ 号
       display_name: "主 QQ 机器人"
       mode: "reverse_ws"               # reverse_ws | forward_ws
       bind: "127.0.0.1:8705"           # reverse_ws 监听地址
       ws_path: "/onebot/v11/ws"        # reverse_ws 路径
       forward_url: ""                  # forward_ws 时填 NapCat 地址，如 ws://127.0.0.1:3001
       access_token: "替换为OneBot令牌"
       master_qq_ids: ["你的主人QQ号"]
   ```
3. **重启服务端生效**：
   ```bash
   an0 restart
   an0 plugin list
   ```
   `an0-server` 会自动拉起并托管 `an0-plugin-napcat` 子进程，使用自动生成的临时内部 Token 连接网关。如需将插件拆为独立 systemd 守护进程，也可用 `sh deploy/install.sh --build --bins all --systemd-plugin napcat` 并通过 `an0 plugin start napcat` 管理。

---

## 3. 方式二：本地插件 `plugins/qq-official`（QQ 官方机器人 OpenAPI v2）

适用于直连 QQ 开放平台官方机器人，原生支持 **OpenAPI v2 WebSocket Gateway** 与 **Ed25519 Webhook 验签回调**、富媒体上传，以及官方通道的特殊防风控与身份隔离逻辑。

### 启用步骤

1. **编译插件二进制**：
   ```bash
   cargo build --release -p an0-plugin-qq-official
   # 或 sh deploy/install.sh --build --bins all
   ```
2. **创建并启用插件配置**：
   ```bash
   cp -n plugins/qq-official/config.template.yaml plugins/qq-official/config.yaml
   chmod 600 plugins/qq-official/config.yaml
   ```
   编辑 `plugins/qq-official/config.yaml`：
   ```yaml
   enabled: true

   instances:
     - enabled: true
       plugin_id: "qq-official-main"
       bot_id: "102000000"              # 开放平台 AppID
       display_name: "QQ 官方 Bot"
       app_id: "102000000"
       client_secret: ""                # 建议留空并通过环境变量 AN0_QQ_OFFICIAL_SECRET 注入
       sandbox: false
       mode: "ws"                       # ws | webhook
       webhook_bind: "127.0.0.1:8706"
       webhook_path: "/qq-official/webhook"
       master_open_ids: []              # 允许以主人权限操作该官 Bot 的 32 位 OpenID 列表
   ```
3. **重启服务端生效**：`an0 restart`。

### QQ 官方机器人能力边界与身份安全规则

- **不透明 OpenID 与记忆隔离**：官方平台下发的用户与群 ID 均为 32 位 OpenID（非 QQ 号），默认按机器人 ID + OpenID 隔离存储记忆，绝不尝试反推 QQ 号。
- **与普通 QQ 共享个人记忆**（绑定映射存储在 `data/mobile_client_db/account.db`，**仅共享个人记忆与档案，绝不授予主人权限或绕过黑白名单**）：
  - **双端验证绑定**：在普通 QQ 私聊发送 `#an0官方绑定码`（5 分钟有效、一次性），再在官 Bot 私聊发送 `#an0官方绑定 <32位绑定码>`；
  - **无普通 QQ 通道时的申请审批**：在官 Bot 私聊发送 `#an0官方申请绑定 <QQ号>`（2 小时有效），由主人在私聊使用 `#an0官方绑定申请列表 [页码]`、`#an0官方批准绑定 <12位编号> <QQ号>` 或 `#an0官方拒绝绑定 <12位编号>` 处理；
  - **解除绑定**：官 Bot 私聊 `#an0官方解绑`，或主人私聊 `#an0官方解绑QQ <QQ号>`（既有记忆不会删除）。
  - 注意：`#an0绑定`（移动端自助绑定短码）会在官方机器人通道被明确拒绝，因为官 Bot 无法核验真实数字 QQ 号；该场景请改用移动端管理员在 App「设置 → 管理 → 用户管理」中代为绑定。
- **自动防 URL 拦截**：官方机器人通道自动启用 `NO_URLS_IN_TEXT` 能力标记，提示词约束叠加 5 步出站 URL 脱敏器，同时精确保留版本号（如 `Node.js 24.22.1`）与合法文本不被误伤。
- **黑白名单与信任群完整适配 OpenID**：`#an0权限添加/删除 白名单群|黑名单群|白名单用户|黑名单用户` 与 `#an0信任群添加/删除` 完整兼容纯数字 QQ、32 位 OpenID（忽略大小写）及同机器人带前缀 ID，严格隔离不同机器人前缀，自动过滤 `@机器人` 与 `@全体成员`。

---

## 4. 方式三：云崽 ↔ AN0 双向对接（`AN0-Yunzai-Adapter`）

如果服务器上已经在运行 **TRSS-Yunzai / Miao-Yunzai**（例如挂载了 `qq-official-bot-plugin` 或 OneBot 适配器，并希望保留其他云崽插件同时接入 AN0），推荐使用独立仓库 **[AN0-Yunzai-Adapter](https://github.com/AozoraYui/AN0-Yunzai-Adapter)**：

1. **在 AN0 侧开启外部网关**：编辑 `config/channels.yaml`：
   ```yaml
   gateway:
     enabled: true
     ws_bind: "127.0.0.1:8702"
     ws_path: "/an0/channel-plugin"
     auth_token: "设置一个强随机共享Token"
   ```
   重启 AN0：`an0 restart`。
2. **在云崽侧安装适配器插件**：
   ```bash
   cd /path/to/Yunzai/plugins
   git clone https://github.com/AozoraYui/AN0-Yunzai-Adapter.git
   cd AN0-Yunzai-Adapter
   npm install --omit=dev
   ```
3. **配置并启用适配器**：编辑 `plugins/AN0-Yunzai-Adapter/config/config.yaml`，将 `enabled` 设为 `true`，填入与 AN0 一致的 `ws_url: "ws://127.0.0.1:8702/an0/channel-plugin"` 与 `auth_token`，重启云崽即可。
4. **验证联调**：在 QQ 中发送 `#an0状态` 查看适配器与 AN0 网关连接状态，发送 `#an0帮助` 验证 AN0 服务端已通过网关正常响应。

> `AN0-Yunzai-Adapter` 会自动区分普通 QQ 协议端与 TRSS 下的 QQ 官方 Bot（含运行时 32 位 OpenID 自动升级为官方通道），确保移动端与 QQ 的跨端记忆同步及消息来源标签（QQ 协议端私聊/群聊、QQ 官 Bot 私聊/群聊）完全一致。

---

## 5. 相关文档

- [指令与运维命令手册](commands.md)
- [跨渠道身份映射说明](identity-roster.md)
- [AN0 完整部署与运维指南](deployment.md)
