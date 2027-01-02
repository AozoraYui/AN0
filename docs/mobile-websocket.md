# 移动客户端 WebSocket / 账户协议 v3

> **部署与网络配置实操指南**：关于域名解析、Cloudflare 小黄云/灰云规则、Let's Encrypt TLS 证书（DNS-01）申请与自动续期、Nginx WSS 反向代理、FRP 内网穿透 + `PROXY Protocol v2` 真实客户端 IP 透传、防火墙/SELinux 放行以及客户端连接排障，请直接阅读 **[AN0 移动客户端与服务端完整对接部署指南](mobile-deployment.md)**。

本服务由 AN0 服务端自身提供，与云崽的其他 WebSocket 服务相互独立。默认关闭，插件仅监听回环地址 `127.0.0.1:8700`，默认路径为 `/ai-plugin/mobile`（可在 `mobile_ws.yaml` 中自定义，例如 `/an0/mobile-client`）。协议 v3 在 HTTP Upgrade 阶段强制校验接入凭据，通过后仍需独立账户和设备会话认证。不读取旧版的 `AI_PLUGIN_MOBILE_WS_TOKEN`，不兼容 v1/v2 客户端。

## 启用与访问地址

1. 编辑云崽下的 `plugins/AN0/config/mobile_ws.yaml`，设置 `enabled: true`，并按需设置 `path` 与 `registration_mode`（推荐 `invite_only`）。首次加载插件会从 `config_template/mobile_ws.yaml` 复制默认配置。
2. 确认 `model_group` 对应的对话模型可用，然后重启云崽。首次成功启动时，控制台显示一条 43 位全局服务器接入码，请妥善保存；后续重启不会再次显示明文。遗失或泄露时由机器人主人发送 `#an0移动端重置接入码`，从控制台取得新码。
3. 同机测试可使用 `ws://127.0.0.1:8700<path>`。Android 远程访问需要同机反向代理提供 WSS；客户端必须填写包含完整路径的 `wss://` 地址（AN0 客户端 `v0.5.7+` 不再隐式追加 `/ai-plugin/mobile` 默认路径）。插件的 `8700` 是回环端口，直接从手机连接明文 `ws://服务器IP:8700` 不会连通。客户端可选配置「直连 IP」绕过 DNS 解析，但仍会严格校验域名对应的 TLS 证书。
4. Android 服务器设置将接入凭据保存在本机加密存储，在握手中设置 `Authorization: Bearer <接入凭据>`，并在 `User-Agent` 中携带客户端版本（如 `AN0/0.5.8 (Build 41; Android)`）。不要把接入码放入 URL、聊天消息或硬编码进 APK。
5. 注册策略由 `registration_mode` 控制（向后兼容旧字段 `registration_enabled`）：
   - `invite_only`（推荐）：仅允许持有管理员在移动端签发的限时邀请码（支持 1 分钟–7 天自定义窗口期）注册；
   - `open`：允许已通过全局接入码握手的连接自由注册；
   - `closed`：完全关闭新账号注册，不影响已有账号登录。
   移动端管理员也可在客户端「设置 → 连接 → 邀请码管理」中实时切换该策略并持久化回 `mobile_ws.yaml`，无需重启云崽。

Nginx HTTPS 反向代理示例（假设 `mobile_ws.yaml` 中 `path: /an0/mobile-client`，证书与监听端口按实际环境配置）：

```nginx
location = /an0/mobile-client {
    proxy_pass http://127.0.0.1:8700;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Authorization $http_authorization;
    # 覆盖为客户端真实单 IP，切勿透传客户端自报的 X-Forwarded-* 头。
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Forwarded-Proto https;
    proxy_buffering off;
    proxy_read_timeout 660s;
    proxy_send_timeout 660s;
}
```

配合上面的代理头设置 `trust_proxy: true`，握手、认证、注册及绑定的 IP 限流才能区分真实用户。此模式只接受实际来自回环地址、`X-Forwarded-Proto: https`、且 `X-Forwarded-For` 为单个合法 IP 的连接；缺失或带有地址链时返回 403。如有 CDN/多层代理，需要先在可信代理层把最终真实客户端地址收敛覆盖为单个 IP。默认 `false` 忽略代理头，同一代理后的连接共享回环 IP 限额。

HTTP 握手示意（客户端的 WebSocket 库生成 Upgrade 所需其他头）：

```http
GET /an0/mobile-client HTTP/1.1
Authorization: Bearer <43-character-access-credential>
User-Agent: AN0/0.6.0 (Build 43; Android)
```

无接入凭据、格式错误、已过期或版本不匹配时，在分配 WebSocket 和执行密码校验前返回 **401**；路径、Origin 或代理头不合法返回 **403**；握手过频返回 **429**（`Retry-After: 60`）；连接额度满返回 **503**。客户端不要对这些错误无限立即重连。服务端通过严格白名单正则 `parseMobileClientAgent` 提取 `User-Agent` 中的客户端名、版本号与 Build 号，记录到请求日志并以安全文本注入 AI 系统上下文；畸形或可疑 `User-Agent` 会被降级为通用标签 `AN0 移动客户端`，绝不原样拼入 Prompt。

原生 Android WebSocket 库需支持自定义握手头。原生客户端不用发送 `Origin`，有该头时必须精确匹配 `allowed_origins`。浏览器原生 WebSocket API 不能设置 `Authorization`，因此普通网页不能仅靠 Origin 白名单接入。URL 查询参数、二进制帧和协议未声明字段都会被拒绝。

## 凭据分层与隔离

协议采用多层独立凭据，数据库中所有密钥/令牌均只存 SHA-256 哈希（密码采用 `scrypt-v2`）：

| 凭据 | 用途与权限边界 | 来源、有效期与失效规则 |
| --- | --- | --- |
| 全局服务器接入码 | 允许建立完整权限的 WebSocket 握手（可登录、续期、重置密码，以及在开放/邀请模式下注册） | 首次启动自动生成；`#an0移动端重置接入码` 默认仅轮换全局主接入码（不影响个人专属凭据），`#an0移动端重置接入码 全部` 全员清场 |
| 限时临时接入码 | 仅允许受邀新用户在窗口期内握手并执行 `account.register`（禁止登录已有账号或重置密码） | 管理员在客户端签发邀请码时配套生成；**默认 5 分钟、支持 1 分钟–7 天自定义窗口期**，用满次数、管理员撤销或切为 `closed` 时立即 401 |
| 限时注册邀请码 | 证明有权在 `invite_only` 或临时接入连接上创建普通用户账号 | 格式 `AN0-XXXX-XXXX-XXXX`，**与临时接入码同步窗口期（1 分钟–7 天）**、可设 1–10 次；用户名冲突或密码不合规等失败不会扣减次数 |
| 账号专属接入凭据 (`client_access_code`) | 受邀注册成功后自动签发并替换客户端本地临时接入码；**仅允许该账号自身登录、续期与找回密码**，禁止注册新账号或登录其他账号 | 注册成功时单次返回客户端加密保存；随全局服务器接入码轮换或账号停用同步作废 |
| 账号设备会话 token | 认证某个账号、某台设备的登录态；每次 `account.session` 续期自动轮换 | 登录/注册/续期返回，30 天有效，每账号最多 10 个常规设备会话；另支持通过 `account.backup_session` 在独立隔离池（每账号最多 5 条）中签发自定义有效期（默认 7 天、支持 1–365 天或长期有效、导入一次后单次轮换转为常规设备会话）的备份迁移令牌 |
| QQ 一次性绑定码 / 密码恢复码 | 分别用于绑定指定 QQ 共享记忆、或在忘记密码时重置登录密码 | 均由主人在 QQ 发送管理指令生成并仅在服务器控制台输出；绑定码 5 分钟有效，恢复码 10 分钟有效，均限用一次 |

全局接入码重置会立即中断所有旧连接和正在生成的任务，同时作废所有已签发的个人 `client_access_code` 与未过期邀请码；账号与设备会话本身保留（持有新接入码即可续期）。普通插件日志、QQ 回复、`server.hello`、邀请列表与状态查询绝不返回任何凭据明文。

## 连接、注册与账号认证

全部消息为 JSON 文本帧。服务端连接后主动发送：

```json
{
  "type": "server.hello",
  "protocol": 3,
  "registration_enabled": true,
  "registration_mode": "invite_only",
  "invite_required": true,
  "onboarding_only": false,
  "app_releases_url": "https://gitea.example.com/owner/AN0-APP/releases",
  "app_releases_direct_url": "https://an0.example.com:8700/owner/AN0-APP/releases",
  "model_groups": {
    "default": "flash",
    "available": ["flash", "pro"],
    "draw_default": "flash",
    "draw_available": ["flash", "pro"]
  },
  "authentication": ["account.login", "account.session", "account.password_reset", "account.register"],
  "limits": {
    "max_text_chars": 12000,
    "auth_timeout_seconds": 180,
    "request_timeout_seconds": 600,
    "max_message_bytes": 104857600,
    "max_frame_bytes": 8388608,
    "max_image_chunk_bytes": 4194304,
    "max_output_image_bytes": 33554432
  },
  "features": {
    "text_chat": true,
    "markdown": true,
    "app_update": true,
    "qq_binding": true,
    "qq_self_bind": true,
    "invite_prebind_qq": true,
    "admin_user_qq_binding": true,
    "image_input": true,
    "chunked_image_upload": true,
    "tool_calling": true,
    "role_scoped_tools": true,
    "chat_options": true,
    "password_reset": true,
    "draw_image": true,
    "draw_only": true,
    "draw_presets": true,
    "admin_draw_presets": true,
    "output_images": true,
    "admin_enrollment": true,
    "admin_tools": true,
    "approval_modes": true,
    "interactive_approval": true,
    "chat_process_trace": true,
    "backup_session": true,
    "backup_session_ttl": true,
    "invite_codes": true,
    "streaming": false,
    "history_pagination": true,
    "history_search": true,
    "history_around": true,
    "history_images": true,
    "model_group_status": true,
    "admin_model_test": true,
    "request_id_required": true
  }
}
```

当客户端使用 **临时接入码** 握手时，`server.hello` 中 `onboarding_only: true`、`invite_required: true`、`authentication: ["account.register"]`，并额外携带 `onboarding_expires_at`（毫秒时间戳）与 `onboarding_ttl_seconds`（窗口期总秒数），单次连接未认证等待时长对齐到邀请剩余有效期（单连接最长保活 15 分钟，超时前或重连均可继续注册）；其他普通连接默认须在 180 秒内完成认证，心跳不会延长此期限。同一连接连续 3 次密码错误或 5 次无效邀请码错误会关闭连接。

注册后自动登录（当 `invite_required: true` 或 `onboarding_only: true` 时必须携带 `invite_code`）：

```json
{
  "type": "account.register",
  "username": "alice",
  "password": "your-long-password",
  "device_name": "Android phone",
  "invite_code": "AN0-ABCD-EFGH-JKLM",
  "request_id": "register-1"
}
```

密码登录（每次登录创建独立的设备会话）：

```json
{"type":"account.login","username":"alice","password":"your-long-password","device_name":"Android phone","request_id":"login-1"}
```

用户名为 3–32 位 ASCII 字母、数字或 `._-`，不区分大小写。密码为 10–128 个 Unicode 字符、最多 512 个 UTF-8 字节；设备名最多保留 80 个字符。

注册、登录、会话续期和修改密码成功均返回 `account.authenticated`（若本次通过临时接入码注册成功，还会额外返回一次性的 `client_access_code`，客户端应立即用它覆盖本地保存的临时接入码）：

```json
{
  "type": "account.authenticated",
  "protocol": 3,
  "request_id": "register-1",
  "account": {"id": "account-uuid", "username": "alice", "qq_user_id": null, "role": "user"},
  "memory": {"shared_with_qq": false},
  "session": {"id": "session-uuid", "token": "43-character-base64url-secret", "expires_at": 1797081600000},
  "client_access_code": "43-character-personal-handshake-secret"
}
```

`expires_at` 为 Unix 毫秒时间戳。设备会话有效期为 30 天，每个账户最多保留 10 个有效设备会话；超过后撤销最早的会话。

会话续期：

```json
{"type":"account.session","token":"saved-43-char-session-token","device_name":"Android phone","request_id":"resume-1"}
```

**每次成功续期都会轮换会话 token，并延长 30 天。客户端必须保存返回的新 token；旧 token 立即失效。** 会话 ID 保持不变，旧连接若正使用该会话会被关闭。多个设备应分别使用密码登录或独立备份迁移会话。

账号忘记密码时，由服务器主人在 QQ 发送 `#an0移动端找回码 用户名`，10 分钟有效的一次性恢复码仅输出到服务器控制台。客户端连接服务器后在登录页点击「忘记密码」提交：

```json
{"type":"account.password_reset","username":"alice","token":"43-character-recovery-token","new_password":"your-new-long-password","request_id":"reset-1"}
```

成功返回 `account.password_reset.completed`，并撤销该账号所有旧设备会话后关闭连接，客户端随后使用新密码重新登录（若使用个人 `client_access_code` 连接，仅允许重置该凭据归属账号自身的密码）。

已认证连接可查询当前账户与绑定状态：

```json
{"type":"account.info","request_id":"info-1"}
```

返回 `account.info`，包含 `account`（`role` 为 `user` 或 `admin`，完全由服务端 `admin_account_ids` 决定）和 `memory`。

## 移动端管理员授权与邀请码管理

### 1. 管理员身份申请与确认

登录后的账户可发起管理员授权申请（申请与确认必须由同一有效登录会话完成）：

```json
{"type":"admin.enrollment.request","request_id":"admin-enroll-1"}
```

服务端仅在插件控制台输出随机一次性授权码（5 分钟有效），向移动端返回 `{"type":"admin.enrollment.pending","request_id":"admin-enroll-1","expires_at":1797081600000}`。提交控制台授权码确认：

```json
{"type":"admin.enrollment.confirm","code":"粘贴控制台授权码","request_id":"admin-enroll-2"}
```

成功后服务端将账户 UUID 原子写入 `config/mobile_ws.yaml` 的 `admin_account_ids`，返回 `admin.enrollment.completed`，并向该账户其他在线连接推送 `account.role_changed`。主人可在 QQ 发送 `#an0移动端管理员列表` 查看、发送 `#an0移动端管理员移除 账户UUID` 撤销管理员权限并强制下线其现有会话。

### 2. 管理员邀请码管理（`features.invite_codes: true`）

以下接口**仅限管理员账号**调用（非管理员返回 `error` / `forbidden`）：

- **查看邀请码列表与当前注册模式**：
  ```json
  {"type":"admin.invite.list","request_id":"inv-list-1"}
  ```
  返回 `admin.invite.list`，包含 `registration_mode`、默认 `invite_ttl_seconds: 300`、可选范围 `min_invite_ttl_seconds: 60` / `max_invite_ttl_seconds: 604800` 及最近记录 `invites`（仅含脱敏提示 `invite_code_hint` / `access_code_hint`、备注 `note`、`used_count` / `max_uses`、`expires_at`、`ttl_seconds`、`status: "active" | "used" | "expired" | "revoked"`，绝不回传明文）。
- **签发限时邀请码与配套临时接入码（支持自定义生效窗口期）**：
  ```json
  {"type":"admin.invite.create","note":"给小伙伴","max_uses":1,"ttl_minutes":30,"request_id":"inv-create-1"}
  ```
  `max_uses` 支持 `1–10`（默认 `1`），`ttl_minutes` 可选支持 `1–10080`（即 1 分钟–7 天，也可传 `ttl_seconds: 60..604800`，未传时默认 5 分钟 / 300 秒），`note` 可选（最多 40 字），同时有效邀请码上限为 20 个。返回 `admin.invite.created`，其中 `invite` 对象单次携带明文 `invite_code`（`AN0-XXXX-XXXX-XXXX`）、43 位临时 `access_code` 与实际生效的 `ttl_seconds`。
- **随时撤销邀请码**：
  ```json
  {"type":"admin.invite.revoke","invite_id":"invite-uuid","request_id":"inv-revoke-1"}
  ```
  返回 `admin.invite.revoked`；同时立即断开所有正在使用该临时接入码但尚未完成注册的连接（推送 `account.invalidated` / `invite_revoked`）。
- **实时切换服务端注册模式**：
  ```json
  {"type":"admin.invite.set_mode","registration_mode":"invite_only","request_id":"inv-mode-1"}
  ```
  `registration_mode` 取值 `invite_only`、`open` 或 `closed`，原子写回 `mobile_ws.yaml` 并返回 `admin.invite.mode_updated`。

### 3. 管理员代管用户 QQ 绑定（`features.admin_user_qq_binding: true`）

当普通 QQ 协议不可用（如仅启用 QQ 官方机器人 OpenID 通道）时，管理员可在客户端「设置 → 连接 → 用户 QQ 绑定管理」直接为已注册用户绑定、更换或解绑 QQ 号（非管理员调用一律返回 `forbidden` 并记录安全审计）：

- **查询已注册移动账号列表**：
  ```json
  {"type":"admin.account.list","request_id":"acc-list-1"}
  ```
  返回 `admin.account.list`（仅含 `id`、`username`、`qq_user_id`、`is_admin`、`online`、`created_at`、`bound_at`，绝不返回密码哈希或会话凭据）。
- **为指定账号绑定或更换 QQ 号**：
  ```json
  {"type":"admin.account.bind_qq","account_id":"target-account-uuid","qq":"123456789","request_id":"acc-bind-1"}
  ```
  返回 `admin.account.qq_bound`，并实时向目标账号所有在线连接推送 `account.changed`（客户端自动开启 QQ 历史同步并重载共享记忆）。若该 QQ 已绑定其他账号，返回 `qq_already_bound`。
- **解除指定账号的 QQ 绑定**：
  ```json
  {"type":"admin.account.unbind_qq","account_id":"target-account-uuid","request_id":"acc-unbind-1"}
  ```
  返回 `admin.account.qq_unbound`，实时向目标账号在线连接推送 `account.changed` 切回独立 `mobile_<UUID>` 记忆（保持登录态不断线）。

## QQ 绑定与共享记忆

未绑定 QQ 时移动账号可独立对话，记忆保存在 `mobile_<account UUID>` 身份下。支持以下四种方式将移动账号与指定 QQ 绑定（一个移动账号最多绑定一个 QQ，一个 QQ 最多绑定一个移动账号）：

1. **邀请码预绑定 QQ（注册即自动绑定）**：管理员调用 `admin.invite.create` 时传入可选字段 `"bound_qq": "123456789"`（强制 `max_uses = 1`），受邀用户完成 `account.register` 时原子写入 `mobile_qq_links`，首帧 `account.authenticated` 即返回 `qq_user_id: "123456789"` 与 `shared_with_qq: true`。
2. **QQ 自助挑战码验证（推荐已注册账号使用）**：
   - 客户端请求生成 5 分钟有效的一次性挑战指令（数据库仅存 SHA-256 摘要）：
     ```json
     {"type":"account.qq_bind_challenge","qq":"123456789","request_id":"ch-1"}
     ```
     服务端返回 `{"type":"account.qq_bind_challenge","qq":"123456789","username":"alice","code":"7H3K-9P2M","command":"#an0绑定 alice 7H3K-9P2M","expires_at":...,"ttl_seconds":300}`。
   - 用户使用普通 QQ `123456789` 在机器人私聊或群聊发送 `#an0绑定 alice 7H3K-9P2M`，服务端核验真实发送者 `user_id === 123456789` 且账号名与短码匹配后原子完成绑定，并通过 WebSocket 向该账号在线连接实时推送 `account.changed`。
3. **管理员在移动端直接代为绑定 / 更换（适用于 QQ 官方机器人 OpenID 场景）**：管理员在客户端调用 `admin.account.bind_qq` 为指定账号绑定或更换数字 QQ 号，目标账号在线时实时收到 `account.changed` 并自动同步 QQ 记忆。
4. **服务器控制台一次性绑定码（备用）**：主人在 QQ 发送 `#an0移动端绑定码 123456789`，从服务器控制台复制 43 位绑定码后在客户端提交 `{"type":"account.bind_qq","qq":"123456789","token":"console-pairing-token","request_id":"bind-1"}`，成功返回 `account.bound`。

绑定后，移动端与该 QQ（以及绑定到同一 QQ 的官方机器人 OpenID，详见 [跨渠道身份映射](identity-roster.md)）共享个人对话历史、摘要、个人档案与语义记忆检索范围；多端并发写入均以追加方式提交，互不覆盖。绑定前的移动独立记忆保留在原 `mobile_<UUID>` 下，不自动合并；主人执行 `#an0移动端解绑 QQ号` 后会解除绑定并撤销该移动账号所有会话，QQ 记忆原样保留。

## 对话、绘图模式、权限审批与取消

### 1. 发送消息与图片上传

```json
{
  "type": "chat.send",
  "request_id": "chat-1",
  "text": "继续聊上次的话题",
  "model_group": "flash",
  "allow_draw": false,
  "draw_only": false,
  "draw_model_group": "flash",
  "approval_mode": "auto"
}
```

- **原图上传**：小图可直接以 `images: [{"mime_type":"image/jpeg","data":"<base64>"}]` 内嵌在 `chat.send`；大图使用分块协议 `chat.image_upload.start` → `chat.image_upload.ready` → 循环 `chat.image_upload.chunk` / `chat.image_upload.chunk_accepted` → `chat.image_upload.completed` → 带 `upload_id` 的 `chat.send`。每块最多 4 MiB 原始字节，单轮总图片预算 `max_message_bytes` 默认 100 MiB（可配 32 KiB–1 GiB），支持 JPEG/PNG/WebP/GIF 原图无损直传，不压缩不缩放。用户原图落盘至 `data/mobile_client/pictures/<owner-hash>/`，AI 生成图独立落盘至 `data/mobile_client/ai_pictures/<owner-hash>/`。后续轮次若用户未传新图但明确指代上轮图片或追问被截断的含图回复，服务端会按需自动回载最近一轮原图。
- **三态绘图模式**（需服务端 `draw_image_enabled: true` 且配置了可用绘图模型）：
  - **关闭绘图**（默认，`allow_draw: false, draw_only: false`）：普通文字与常规工具对话，不授权 `draw_image`。
  - **对话绘图**（`allow_draw: true, draw_only: false`）：**本轮显式授权 `draw_image`**（`explicitDrawAuthorized`）。只要用户消息未包含明确否定绘图意图（如“先别画图”），主模型即可结合当前文字、附图与近期聊天上下文主动整理提示词并调用 `draw_image`，**无需用户在文字里重复写出“帮我画/调用绘图工具”**。
  - **仅绘图**（`draw_only: true`，需 `features.draw_only: true`）：零上下文隔离直通绘图链路——不读取任何历史对话、摘要、档案或 Agent 任务，不经过聊天模型，直接将本轮描述与参考图送往 `draw_model_group`；保存记录带 `draw_only: true` 仅用于移动端历史回看，绝不进入后续对话上下文、记忆总结或向量索引。
  - **作图预设与管理员管理**（`features.draw_presets: true` / `features.admin_draw_presets: true`）：已认证客户端可发送 `{"type":"draw.presets","request_id":"..."}` 获取服务端 `config/draw_presets.yaml` 中的预设列表（含 `command`、`name`、`aliases`、完整 `prompt` 与向后兼容的 `prompt_preview`，文件修改后自动按 mtime 热更新，所有用户均可复制完整提示词）；发送 `chat.send` 时携带 `draw_preset`（匹配 `command` 或别名）即自动走零上下文仅绘图链路，支持纯预设文生图、附参考图或叠加补充说明，历史记录仅保存精简的 `[作图预设: <command>]` 标签。管理员还可通过 `admin.draw_preset.upsert`（`original_command` 可选，`command`、`name`、`aliases`、`prompt`）与 `admin.draw_preset.delete`（`command`）实时新增、编辑或删除预设；服务端原子写回 `config/draw_presets.yaml`、热更新内存与 QQ 端动态作图指令，返回 `admin.draw_preset.saved` / `admin.draw_preset.deleted` 并向其他在线移动端广播最新 `draw.presets`。
  - 绘图结果在 `chat.done` 前通过 `chat.image.start` → `chat.image.chunk` → `chat.image.end` 分块下发。`request_timeout_seconds` 默认 600 秒，可配置 `5–3600` 秒或 `0`（不设总超时）；配置为正整数时 `allow_draw`、`draw_only` 与 `ultra` 组运行时自动保底至少 600 秒，且多轮 Agent 在剩余时间不足时会自动提前收口进入最终回复。
- **实时处理流程（`chat.progress`）**：开启 `features.chat_process_trace` 时，服务端在向量记忆检索（命中时）、历史图片追问回载、视觉转译（Vision Relay）、规划理由、工具执行（含脱敏参数摘要与 `waiting_approval` / `approved` / `rejected` / `timeout` 审批状态流转）、轮间观察器决策、最终回复生成、回复校验定向纠正、仅绘图、模型容灾切换与提前收口/自动校验等节点实时下发 `chat.progress`（`action: "append" | "update"` + `step`）；弱网 120s 断连重挂时会下发 `action: "snapshot"` + `steps` 回放已完成步骤。精简脱敏后的 `process_steps`（最多 48 条）同时持久化在 `user_histories.meta.process_steps`，并随 `chat.done` 与 `chat.history` / `chat.history.around` / `chat.history.sync_range` 返回。
- **回复完成与截断提示**：先返回 `chat.started`，生成并原子写入 SQLite 后返回 `chat.done`（含 `text`、`format: "markdown"`、`saved`、`date`、`created_at_ms`、实际成功的最终聊天 `model_id`、`elapsed_ms`、`usage`、`process_steps`、持久化后的 `user_images` / `assistant_images` 引用，以及达到 `max_tokens` 默认 16384 或字符上限时的 `truncated: true`）。

### 2. 管理员分级访问权限与交互审批（`features.approval_modes` & `features.interactive_approval`）

- 普通账号仅开放本人安全工具（联网搜索、天气查询、本人记忆检索、本人档案更新及开启对话绘图时的 `draw_image`，且记忆检索排除 QQ 群聊流水）；普通账号提交 `approval_mode` 会被服务端以 `admin_required` 拒绝。
- 移动管理员在对应服务端全局开关开启时，可额外使用网页抓取（`web_fetch`）、系统信息（`system_info`）、结构化配置管理（`config_manage`）、结构化工作区（`workspace_*`）以及受限 Shell（`shell_exec`）和持久 tmux 会话（`shell_session`），并可在 `chat.send` 中指定三档 `approval_mode`：
  - `auto`（默认，帮我批准）：只读与低风险工具直接放行，中/高风险命令或修改操作触发交互审批弹窗；主动提供未列入白名单的本机/内网链接时也会触发高风险审批。
  - `ask`（请求批准）：执行命令、修改文件/配置及联网抓取前请求确认；服务端明确列入内网白名单的 `web_fetch` 免确认。
  - `full_access`（完全访问权限）：管理员显式授权本轮放行全部已启用管理员工具而不再二次弹窗；白名单外的内网放行仅针对管理员本条消息里明确提供的链接，不接受网页或其他工具输出中的地址作为授权。
- `web_fetch_allowed_private_origins` 在 `config/models_config.yaml` 中配置精确的内网 origin 白名单（完整协议、主机、端口，无通配符与路径）。内网请求使用直连，不交给第三方 Reader；授权仅限起始 origin，跳转到其他内网服务时阻止请求，不自动追认。未指定 `approval_mode` 的旧客户端只能访问白名单内的内网服务；搜索结果自动补读始终仅限公网。云元数据地址和链路本地地址始终硬拦截，包括 `169.254.0.0/16`、`100.100.100.200`、`fe80::/10`、`fd00:ec2::254` 与常见云元数据主机名。
- 网页抓取支持 HTTP/浏览器/公开 Reader 降级，HTML 主体提取、常见中文编码识别、Gitea/Forgejo 与 GitHub 结构化读取。移动端单次正文上限为 5000 字符，可按返回的 `offset` 续读，或通过 `query` 搜索关键词和上下文。正文快照最多保留 3 分钟，按账号和权限隔离；临时审批不能跨轮复用。详见 [网页抓取与自建 Gitea](../README.md#网页抓取与自建-gitea)。
- 当触发交互审批时，服务端暂停当前工具执行并下发：
  ```json
  {
    "type": "chat.approval.required",
    "request_id": "chat-1",
    "approval_id": "approval-uuid",
    "tool": "shell_exec",
    "title": "执行 Shell 命令",
    "risk": "high",
    "reason": "检测到高风险系统操作",
    "preview": "systemctl restart ...",
    "cwd": "/root/Yunzai",
    "expires_at": 1797081780000
  }
  ```
  管理员客户端在 3 分钟有效期内提交决策：
  ```json
  {"type":"chat.approval.decision","request_id":"decision-1","approval_id":"approval-uuid","decision":"approve"}
  ```
  `decision` 取值 `"approve"` 或 `"deny"`；服务端返回 `chat.approval.resolved` 并继续或中止工具调用（期间会自动顺延请求超时计时，避免等待审批导致整轮超时）。若客户端不支持弹窗或超时未响应，则安全降级为拒绝/文本待确认提示。

### 3. 取消与心跳

- 取消正在审核或生成的请求：`{"type":"chat.cancel","request_id":"chat-1"}`，成功返回 `chat.cancelled`（已进入记忆落库阶段返回 `request_already_finishing`）。
- 应用心跳：`{"type":"ping","id":"hb-1"}` → `{"type":"pong","id":"hb-1"}`。无活动请求且 15 分钟无消息时自动断开。

## 聊天历史、双向分页、全文搜索与媒体拉取

1. **双向游标分页历史**（`features.history_pagination: true`）：
   ```json
   {"type":"chat.history","request_id":"hist-1","limit":30,"scope":"mobile","before_id":120}
   ```
   `scope` 支持 `mobile`（默认，仅移动端记录）和 `all`（合并已绑定 QQ 的对话记录）。省略 `before_id` / `after_id` 返回最新一页；传 `before_id` 向更早历史翻页（返回 `has_more`、`next_before_id`），传 `after_id` 向更新历史翻页（返回 `has_newer`、`next_after_id`）。
2. **服务端历史全文搜索**（`features.history_search: true`）：
   ```json
   {"type":"chat.history.search","request_id":"search-1","query":"向量库","role":"all","scope":"mobile","limit":20}
   ```
   `role` 支持 `all` / `user` / `assistant`，支持传入 `before_id` 继续向更早记录翻页检索；服务端对 SQLite `LIKE` 通配符严格转义并设扫描上限保护，返回匹配条目、片段预览及 `has_more` / `next_before_id` / `scanned_limit_reached`。
3. **搜索命中上下文定位**（`features.history_around: true`）：
   ```json
   {"type":"chat.history.around","request_id":"around-1","target_id":512,"scope":"mobile","before":15,"after":15}
   ```
   围绕 `target_id` 一次性返回前后消息窗口以及双向续翻游标（`has_older` / `next_before_id`、`has_newer` / `next_after_id`），供客户端从搜索结果或目录直接跳转到历史现场并平滑上下滚动。
4. **按需拉取历史原图**（`features.history_images: true`）：
   ```json
   {"type":"chat.media.get","request_id":"media-1","media_id":"<uuid>"}
   ```
   严格校验该 `media_id` 归属当前账号记忆身份后，通过 `chat.media.start` → `chat.media.chunk` → `chat.media.end` 分块下发原图字节。

## 设备会话、改密与加密备份迁移会话

- **查看设备会话与迁移令牌**：`{"type":"account.sessions","request_id":"sessions-1"}` → 返回 `account.sessions`（每条含 `id`、`kind`（`"device"` 或 `"backup"`）、`device_name`、`created_at`、`expires_at`（长期有效为 `0`）、`never_expires`、`current`，绝不含明文 token）。
- **撤销指定会话 / 迁移令牌**：`{"type":"account.revoke_session","session_id":"target-uuid","request_id":"revoke-1"}` → 返回 `account.session_revoked`，若目标为在线设备会话则立即断开。
- **一键撤销全部未使用迁移令牌**：`{"type":"account.revoke_backup_sessions","request_id":"revoke-bak-all"}` → 仅作废本账号所有 `kind = "backup"` 的未使用迁移令牌，不影响当前及其他在线设备，返回 `account.backup_sessions_revoked`（`revoked_count`、`session_ids`）。
- **签发独立备份迁移令牌**（`features.backup_session: true`，自定义时长见 `features.backup_session_ttl: true`）：
  ```json
  {"type":"account.backup_session","device_name":"AN0 配置备份","ttl_days":30,"request_id":"bak-1"}
  ```
  或签发长期有效（未导入前不过期）：
  ```json
  {"type":"account.backup_session","device_name":"AN0 配置备份","never_expires":true,"request_id":"bak-2"}
  ```
  未传 `ttl_days` / `never_expires` 时默认 7 天；`ttl_days` 允许 `1–365` 天且与 `never_expires: true` 互斥。迁移令牌保存在独立隔离池（每账号最多 5 条，不被日常设备登录挤掉，也不会挤掉在线设备）；新设备导入消费一次后立即单次轮换并转为常规 30 天设备会话，原令牌作废；修改密码、重置密码或删号时所有迁移令牌自动同步作废。
- **退出当前设备**：`{"type":"account.logout","request_id":"logout-1"}` → 撤销当前会话并关闭连接。
- **自助修改用户名**：`{"type":"account.rename","username":"new_name","request_id":"rn-1"}` → 校验格式（3–32 位字母/数字/`._-`）与唯一性（大小写不敏感），返回 `account.renamed` 并向同账号其他在线设备静默推送 `account.changed`（不中断会话或历史记忆，不需密码，每 10 分钟最多 3 次）。
- **已登录修改密码**：`{"type":"account.change_password","current_password":"...","new_password":"...","request_id":"pwd-1"}` → 校验当前密码（错误返回 `invalid_current_password` 且不断开当前会话）及新旧密码不同（相同返回 `password_unchanged`），成功后撤销其他设备旧会话并向当前设备签发新 `account.authenticated`；忘记密码时可通过 `#an0移动端找回码 用户名` + `account.password_reset` 重置。
- **管理员模型连通性直测**（`features.admin_model_test: true`，仅管理员可用）：
  - 发起单模型或当前分组全量直测：`{"type":"admin.models.test","category":"chat|draw","group":"flash|pro|ultra","provider_id":"可选","model_key":"可选","request_id":"mt-1"}`（同时传 `provider_id` 与 `model_key` 为单测，都不传则仅测试当前 `(category, group)` 下所有未禁用模型；不走模型池兜底）；
  - 服务端流式推送 `admin.models.test.started` → `admin.models.test.progress` → `admin.models.test.result` → `admin.models.test.done`（对话最多 2 并发，绘图固定串行），每次测完立即将成功率与平均延迟落盘写入 `data/model_status.json`；
  - 中途可发 `{"type":"admin.models.test.cancel","test_id":"可选","request_id":"mt-c1"}` 立即停止剩余队列，已取消项不计失败。
- **管理员用户管理**：除 `admin.account.list`（含 `last_seen_at`）、`admin.account.bind_qq`、`admin.account.unbind_qq` 外，还支持 `admin.account.rename`（代改普通用户或本人用户名，禁止修改其他管理员）与 `admin.account.delete`（删除普通用户账号及会话/凭据/QQ 绑定，保留历史记忆，禁止删除本人或其他管理员）。

## 数据、限制与错误码

账户、会话、邀请码、个人接入凭据、每日对话配额、QQ 绑定与官方机器人身份映射均存储在独立的 `plugins/AN0/data/mobile_client_db/account.db`（目录 `0700`、文件 `0600`、开启 WAL 与 `secure_delete`）。

默认限额（可在 `config/mobile_ws.yaml` 调整）：

| 项目 | 默认值与行为 |
| --- | --- |
| 连接 | 总连接 24、未认证 8、每 IP 12、每账号 3（握手超限时 HTTP 503 携带 `X-AN0-Reject-Reason: connection_limit`） |
| HTTP 握手 | 每 IP 每分钟 30 次、全服务每分钟 240 次；错误接入码也计次 |
| 账号认证 / 重置 | 认证每 IP 每分钟 20 次、每用户名 10 次、全局 120 次（并发哈希计算自动排队，最多 2 并发 + 8 等待（2.5 秒排队上限））；密码重置每 IP 10 分钟 6 次 |
| 注册 / 邀请签发 | 开放无邀请码注册限每 IP 每小时 10 次（仅在基本格式校验通过后计次）；持邀请码注册受邀请码次数上限保护并限每 IP 10 分钟 30 次；管理员签发邀请限每 10 分钟 20 次、同时最多 20 个有效邀请码 |
| 备份迁移会话 | 每账号每 10 分钟最多签发 5 次、每 IP 10 次；有效期 7 天 |
| 聊天与每日额度 | 每账号每分钟 20 次；每记忆身份同时 1 个请求；默认每账号每日 200 次、全服务每日 2000 次（UTC 自然日持久化） |
| 帧、图片与输出 | 单帧上限 8 MiB；图片分块每块 4 MiB，单轮总预算默认 100 MiB；`max_tokens` 默认 16384（128–32768），`max_output_chars` 默认 32000 |
| 超时 | 普通未认证 180 秒（临时接入码对齐剩余窗口期，单连接最长 15 分钟）、对话与绘图默认 600 秒、交互审批 180 秒、空闲 15 分钟断开 |

常见错误码：

| 错误码 | 含义与客户端处理 |
| --- | --- |
| `authentication_required` | 尚未登录，先注册/登录/续期 |
| `authentication_failed` | 用户名/密码/token 无效，或个人接入凭据尝试登录了其他账号 |
| `session_expired`、`session_revoked` | 当前会话失效或被撤销，清除本地会话 token 重新登录 |
| `registration_disabled` | 当前服务器处于 `closed` 关闭注册状态 |
| `invalid_invite_code` | 邀请码无效、已过期、已用完或与当前临时接入码不匹配 |
| `onboarding_register_only` | 临时接入码连接仅允许 `account.register`，禁止登录或重置密码 |
| `client_key_cannot_register` | 个人专属接入凭据连接禁止注册新账号 |
| `invite_revoked` | 临时接入码已被管理员撤销或关闭注册，连接失效返回服务器设置页 |
| `invite_not_found`、`invite_limit_reached` | 邀请码记录不存在，或当前有效邀请码已达 20 个上限 |
| `invalid_recovery_code` | 10 分钟密码恢复码无效、已过期或已使用 |
| `forbidden`、`admin_required` | 非管理员账号尝试调用管理员专属接口 |
| `approval_not_found`、`invalid_approval_mode`、`invalid_approval_decision` | 交互审批已过期/不存在，或权限档位/审批参数非法 |
| `username_taken`、`invalid_username`、`invalid_password` | 展示账号或密码格式校验错误 |
| `invalid_pairing_token`、`already_bound`、`qq_already_bound` | QQ 绑定码无效/过期，或账号/QQ 存在既有绑定 |
| `account_changed` | 账号绑定状态变更，刷新后重新发送请求 |
| `server_access_rotated` | 全局服务器接入码已轮换，返回服务器设置页更新接入码 |
| `account_connection_limit` | 该账号在线设备连接数达上限 |
| `authentication_timeout` | 未在规定时间内完成认证 |
| `duplicate_request_id` | 30 分钟内已受理过相同请求 ID，勿自动重放 |
| `account_daily_limit`、`server_daily_limit` | 当日对话配额已满（UTC 次日重置） |
| `rate_limited`、`server_busy`、`busy` | 触发限流或当前有进行中请求，稍后重试 |
| `request_timeout`、`generation_failed`、`unsafe_model_output`、`memory_save_failed` | 模型超时、生成失败、安全拦截或落库异常 |

## WS v4 渐进增强扩展（完全兼容 v3 `AN0-APP v0.8.14`）

Rust 独立后端保持 `server.hello.protocol = 3`（确保既有 `v0.8.14` 客户端零改动直连、零额外噪声帧），同时在 `server.hello.features` 中通告 4 个渐进能力位：

- `multi_device_sync`: 同账号多设备实时任务进度镜像（`TaskHub`）
- `cross_device_approval`: 管理员跨设备响应交互式工具审批
- `draft_sync`: 同账号多终端输入草稿与选项实时同步
- `workspace_file_io`: 管理员移动端分块文件上传/列出/下载/删除与受限工作区联动

### 多终端实时协同（`sync.*`）

| 方向 | 帧类型 | 说明 |
| --- | --- | --- |
| C → S | `sync.tasks.list` | 查询当前账号所有进行中/断连宽限期任务及挂起审批快照 |
| S → C | `sync.tasks.snapshot` | 返回 `ActiveTaskSummary[]`（含来源设备、阶段、步骤与审批列表） |
| C → S | `sync.task.subscribe` | 订阅指定 `target_request_id` 或缺省订阅整个账号的所有实时任务、审批与草稿变更；订阅成功立即回放当前进度与未决审批 |
| C → S | `sync.task.unsubscribe` | 取消订阅 |
| C → S | `sync.draft.get` / `sync.draft.update` | 获取或更新账号输入草稿（含单调 `revision` 与 `text <= 32768` 字符限制），并向同账号其他已订阅设备推送 `sync.draft.changed` |
| C → S | `chat.approval.decision` / `chat.cancel` | 同账号任意已登录管理员连接均可跨设备审批或取消进行中任务；审批采用先到先胜原子裁决并向全部订阅端广播 `chat.approval.resolved` |

### 移动端受限工作区文件 I/O（`workspace.file.*`，仅管理员）

上传与删除严格隔离在 `<workspace_dir>/.an0_mobile_io/<account_owner_key>/` 沙箱内，且全部读写路径强制经过 12 跳符号链接校验与敏感路径黑名单（阻止 `.env`、`*.key`、`models_config.yaml`、`mobile_ws.yaml`、`channels.yaml`、`access_control.yaml`、`../` 遍历等）：

| 方向 | 帧类型 | 说明 |
| --- | --- | --- |
| C → S | `workspace.file.upload.start` / `workspace.file.upload.chunk` | 单文件最大 64 MiB、每片最大 4 MiB 规范 Base64 流式落盘（`.tmp/*.part` 完成后原子重命名并回传 SHA-256）；支持 `overwrite` 保护 |
| C → S | `workspace.file.list` | 列出 `scope = "sandbox"`（默认）或 `scope = "workspace"` 下的安全文件与子目录 |
| C → S | `workspace.file.download` | 64 KiB 分块流式回传 AI 生成产物或上传文件（含 128 KiB 背压让出与 SHA-256 校验） |
| C → S | `workspace.file.delete` | 删除沙箱内单个普通文件（禁止跨出沙箱或删除符号链接） |
| C → S | `chat.send`（可选字段 `workspace_files: string[]`） | 管理员可在发消息时附带最多 16 个已校验受限工作区文件路径，模型可通过 `workspace_read` / `workspace_patch` 读取分析并产出文件（不污染持久化对话历史） |

## 回归测试

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

所有回归测试均使用临时 SQLite 数据库与本地模拟模型，不触碰线上记忆与真实 API。
