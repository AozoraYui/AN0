# 移动客户端 WebSocket / 账户协议（v3 / v4 渐进扩展）

> **部署与网络配置实操指南**：关于 AN0 本体编译安装、域名解析、Cloudflare 灰云/小黄云规则、Let's Encrypt TLS 证书（DNS-01）签发与续期、Nginx WSS 反向代理、FRP 内网穿透（PROXY Protocol v2 真实 IP 透传）及排障，请参阅 **[AN0 完整部署与运维指南](deployment.md)**。

本服务内置于独立 Rust 服务端 `an0-server`（`crates/an0-mobile-ws` + `crates/an0-protocol`），默认关闭；开启后固定仅监听回环地址 `127.0.0.1:8700`（路径可在 `config/mobile_ws.yaml` 自定义，推荐 `/an0/mobile-client`），并在同一监听端口提供仅限本机访问的健康检查端点 `GET /healthz` 与 `GET /readyz`。

协议在 HTTP Upgrade 阶段强制校验接入凭据（`Authorization: Bearer <凭据>`），通过后仍需完成独立账户与设备会话认证；保持 `server.hello.protocol = 3` 兼容既有 `AN0-APP` 客户端，同时通过 `features` 能力位渐进开启 v4 多终端实时协同、跨设备审批、草稿同步、流式输出、系统事件审计与无固定体积上限工作区文件 I/O。

---

## 1. 握手与反向代理安全校验

客户端在 HTTP Upgrade 握手中发送：

```http
GET /an0/mobile-client HTTP/1.1
Host: an0.example.com
Upgrade: websocket
Connection: Upgrade
Authorization: Bearer <43-character-access-credential>
User-Agent: AN0/0.9.2 (Build 77; Android)
```

- **HTTP 拒绝状态码**（均在进入 WebSocket 会话与密码校验前拦截）：
  - `401`（`X-AN0-Reject-Reason: server_access_denied`）：缺少接入凭据、格式错误、已过期或已撤销；
  - `403`（`invalid_endpoint` / `invalid_proxy` / `invalid_origin`）：路径不精确匹配、开启 `trust_proxy: true` 时缺失 `X-Forwarded-Proto: https` 或 `X-Forwarded-For` 非单个合法 IP、或 `Origin` 未命中 `allowed_origins`；
  - `429`（`Retry-After: 60`）：单 IP / 全服握手频率超限；
  - `503`（`X-AN0-Reject-Reason: connection_limit`）：总连接或未认证连接额度已满。
- **代理头要求**：仅当同机反向代理固定覆盖 `X-Forwarded-For $remote_addr`（单 IP）和 `X-Forwarded-Proto https` 时开启 `trust_proxy: true`。
- **User-Agent 白名单解析**：服务端按白名单提取客户端名、版本号与 Build 号用于日志与安全上下文展示，畸形内容降级为通用标签 `AN0 移动客户端`，绝不原样拼接进 Prompt。
- **二进制帧与未知查询参数**：URL 携带查询参数或发送非 JSON 文本帧会被直接拒绝。

---

## 2. 凭据分层与隔离

数据库中全部凭据与令牌均只保存 SHA-256 哈希，登录密码使用 `scrypt-v2`（并发哈希计算内置排队保护，最多 2 并发 + 默认 8 等待）：

| 凭据 | 用途与权限边界 | 来源、有效期与失效规则 |
| --- | --- | --- |
| 全局服务器接入码 | 允许建立完整权限握手（登录、续期、重置密码，以及在 `open` / `invite_only` 模式下注册） | 首次启动自动生成并仅打印到控制台一次；`#an0移动端重置接入码` 默认仅轮换主码（不影响个人专属凭据），追加 `全部` / `all` 全员清场 |
| 限时临时接入码 | 允许受邀用户在窗口期内握手并执行 `account.register` 或已有账号换机 `account.login`（`features.onboarding_login: true`） | 管理员签发邀请码时配套生成；支持 **1 分钟–7 天**自定义窗口期，用满次数、撤销或切换为 `closed` 时失效 |
| 注册邀请码 | `AN0-XXXX-XXXX-XXXX`，在 `invite_only` 或临时接入连接上创建普通账号 | 与临时接入码同窗口期，可设 1–10 次使用，支持可选预绑定 QQ 号（预绑时强制 `max_uses = 1`） |
| 账号专属接入凭据 (`client_access_code`) | 注册成功或受邀换机登录后单次返回客户端加密保存；**仅允许该账号自身登录、续期与改密/找回密码**，禁止注册新账号或登录他人账号 | 随全员重置接入码或账号删除同步作废 |
| 设备会话 Token | 认证单个账号、单台设备的登录态；每次 `account.session` 续期自动轮换 | 30 天有效，每账号最多 10 个常规设备会话，超出撤销最早会话 |
| 备份迁移会话 Token | 独立隔离池（每账号最多 5 条，不被日常登录挤掉），支持 `1–365` 天或 `never_expires: true` 长期有效 | 首次导入消费后单次轮换转为常规 30 天设备会话；改密、找回密码或删号时全部作废 |
| QQ 绑定码 / 密码恢复码 | 分别用于控制台备用绑定 QQ、或在忘记密码时重置密码 | 主人通过 `#an0移动端绑定码` / `#an0移动端找回码` 生成并仅输出到控制台；分别 5 分钟 / 10 分钟有效，限用一次 |

---

## 3. 连接初始化（`server.hello`）与账号认证

连接建立后服务端立即推送 `server.hello`：

```json
{
  "type": "server.hello",
  "protocol": 3,
  "registration_enabled": true,
  "registration_mode": "invite_only",
  "invite_required": true,
  "onboarding_only": false,
  "app_releases_url": "https://github.com/AozoraYui/AN0-APP/releases",
  "app_releases_direct_url": null,
  "model_groups": {
    "default": "flash",
    "available": ["flash", "pro", "ultra"],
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
    "max_output_image_bytes": 16777216
  },
  "features": {
    "text_chat": true,
    "markdown": true,
    "app_update": true,
    "qq_binding": true,
    "qq_self_bind": true,
    "invite_prebind_qq": true,
    "admin_user_qq_binding": true,
    "admin_user_management": true,
    "onboarding_login": true,
    "invite_prune_expired": true,
    "image_input": true,
    "chunked_image_upload": true,
    "tool_calling": true,
    "role_scoped_tools": true,
    "chat_options": true,
    "password_reset": true,
    "password_change": true,
    "username_change": true,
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
    "streaming": true,
    "history_pagination": true,
    "history_search": true,
    "history_around": true,
    "history_images": true,
    "history_sync": true,
    "model_group_status": true,
    "admin_model_test": true,
    "request_id_required": true,
    "multi_device_sync": true,
    "cross_device_approval": true,
    "draft_sync": true,
    "workspace_file_io": true,
    "system_events": true,
    "structured_interaction": false
  }
}
```

### 认证与账户管理帧

| 方向 | 帧类型 | 说明 |
| --- | --- | --- |
| C → S | `account.register` | 注册普通账号（`username` 3–32 位 ASCII 字母/数字/`._-`，`password` 10–128 字符，可选 `device_name` / `invite_code`）→ `account.authenticated` |
| C → S | `account.login` | 密码登录并签发独立设备会话 → `account.authenticated`（临时接入连接登录已有账号时自动换发个人 `client_access_code`） |
| C → S | `account.session` | 会话续期并**单次轮换 Token**（旧 Token 立即作废）→ `account.authenticated` |
| C → S | `account.password_reset` | 使用 10 分钟一次性恢复码重置密码并撤销该账号全部旧会话 → `account.password_reset.completed` |
| C → S | `account.change_password` | 校验当前密码后修改登录密码，撤销其他设备会话并为当前设备签发新 `account.authenticated` |
| C → S | `account.rename` | 免密自助修改用户名（每 10 分钟最多 3 次）→ `account.renamed`，并向同账号在线设备推送 `account.changed` |
| C → S | `account.info` | 查询当前账户信息（含 `role: "user" \| "admin"`）与记忆绑定状态 → `account.info` |
| C → S | `account.sessions` / `account.revoke_session` | 列出设备与备份迁移会话 / 撤销指定会话（在线设备立即断开） |
| C → S | `account.backup_session` / `account.revoke_backup_sessions` | 签发独立隔离池备份迁移令牌（默认 7 天，可选 `ttl_days: 1..365` 或 `never_expires: true`）/ 一键撤销全部未用迁移令牌 |
| C → S | `account.qq_bind_challenge` / `account.bind_qq` | 生成 5 分钟 QQ 自助验证短码（`#an0绑定 <用户名> <验证码>`）/ 提交控制台一次性绑定码绑定 QQ → `account.bound` |
| C → S | `account.logout` | 退出当前设备并撤销当前会话 → `account.logged_out` |

---

## 4. 对话、流式输出、三态绘图与交互审批

### 4.1 发起对话（`chat.send`）与图片上传

```json
{
  "type": "chat.send",
  "request_id": "chat-1",
  "text": "帮我检查最近的构建日志",
  "model_group": "flash",
  "allow_draw": false,
  "draw_only": false,
  "draw_model_group": "flash",
  "draw_preset": null,
  "approval_mode": "auto",
  "workspace_files": []
}
```

- **原图上传**：支持小图内嵌 `images`，或使用分块协议 `chat.image_upload.start` → `chat.image_upload.ready` → `chat.image_upload.chunk` / `chat.image_upload.chunk_accepted` → `chat.image_upload.completed` 后在 `chat.send` 携带 `upload_id`。支持 `JPEG`、`PNG`、`APNG`、`WebP`（静态与动图）、`GIF`、`SVG`/`SVGZ`、`ICO`、`BMP`、`TIFF`（移动端还自动转码 `HEIC`/`HEIF`/`AVIF`）；服务端在送入多模态模型前自动将非通用格式/动图规范化为高兼容 PNG/JPEG（多帧 APNG/WebP/GIF 生成关键帧拼图），并在持久化历史媒体时将 `SVG`/`ICO`/`BMP`/`TIFF` 规范为通用 PNG 以保证多端兼容。单块上限 **4 MiB**，单轮最多 **20 张图**、总预算默认 **100 MiB**（`max_message_bytes` 可配 32 KiB–1 GiB），用户图片落盘至 `data/mobile_client/pictures/<owner-hash>/`，AI 生成图落盘至 `data/mobile_client/ai_pictures/<owner-hash>/`。
- **三态绘图与作图预设**：
  - 关闭绘图（`allow_draw: false, draw_only: false`）；
  - 对话绘图（`allow_draw: true, draw_only: false`）：显式授权本轮按需调用 `draw_image`；
  - 仅绘图（`draw_only: true` 或指定 `draw_preset`）：零上下文直通绘图链路，标记 `draw_only: true`，不进入后续对话上下文、记忆摘要、FTS5 或向量索引。
  - 生成图在 `chat.done` 前经 `chat.image.start` → `chat.image.chunk`（24 KiB 分块）→ `chat.image.end` 下发，单张输出上限 **16 MiB**。
- **实时流式回复与处理流程**：
  - `chat.started`：确认任务已受理；
  - `chat.delta`：实时推送最终正文增量块（`features.streaming: true`）；
  - `chat.progress`：实时推送处理流程节点（`action: "append" | "update" | "snapshot"`，涵盖向量召回、工具调用、子代理探索、审批流转、模型容灾切换、最终回复等，每轮最多持久化 48 步到 `meta.process_steps`）；
  - `chat.done`：最终文本、Markdown 标志、落库时间戳、实际成功模型 ID、耗时、Token 用量、`process_steps`、`user_images` / `assistant_images`、截断标志，以及可选的工作区变更汇总字段 `workspace_changes`（含路径、增删行数、工具名与 Unified Diff 预览 `diff_preview`）、`deliverables` 与可撤回检查点 ID `checkpoint_turn_id`（无改动时自动省略，旧版客户端无缝兼容）；
  - `chat.blocked` / `chat.cancelled` / `chat.error`：安全审核拦截、取消完成或执行异常。
- **断连宽限续跑与取消**：客户端弱网闪断后，服务端为进行中任务保留 **120 秒**断连宽限期（重连后通过 `sync.*` 或重挂自动回放进度与结果）；发送 `chat.cancel` 可随时中止生成或工具调用。

### 4.2 管理员权限分级与交互审批

- 普通账号仅可使用本人安全工具（联网搜索、天气查询、本人记忆检索、本人档案更新及授权后的 `draw_image`），记忆检索严格隔离他人与群聊数据；普通账号携带 `approval_mode` 将被 `admin_required` 拒绝。
- 移动管理员可调用全部委托工具（`web_fetch`、`system_info`、`system_events_query`、`config_manage`、`workspace_*`、`apply_patch`、`workspace_undo`、`code_intel`、`shell_exec`、`shell_session`、`job_*`、`enter/exit_worktree`、`present_file`、`subagent_explore`、`schedule_*`、`goal_*`、`lesson_*` 及已启用的 `mcp__*`），并按 `approval_mode` 控制放行粒度：
  - `auto`（默认）：只读与低风险直接放行，中/高风险或白名单外内网访问触发审批弹窗；
  - `ask`：修改操作、命令执行与非白名单抓取均触发审批；
  - `full_access`：放行已启用的管理员工具（仍遵守硬红线，如云元数据 SSRF 防护、敏感配置文件保护与明确否定绘图拦截）。
- 触发审批时服务端下发 `chat.approval.required`（含 `approval_id`、`tool`、`title`、`risk`、`reason`、`preview`、`cwd`、`expires_at`，等待窗口 **180 秒**），管理员任意在线设备提交 `chat.approval.decision`（`"approve"` 或 `"deny"`），服务端原子裁决并向全部订阅端广播 `chat.approval.resolved`。

---

## 5. 历史分页、差量同步、全文搜索与媒体拉取

| 方向 | 帧类型 | 说明 |
| --- | --- | --- |
| C → S | `chat.history` | 双向游标分页（`scope: "mobile" \| "all"`、`before_id` / `after_id`、单页字符预算 180 KiB）→ `chat.history` |
| C → S | `chat.history.search` | 服务端全文检索（`query`、`role: "all" \| "user" \| "assistant"`、`scope`、`before_id`）→ `chat.history.search` |
| C → S | `chat.history.around` | 围绕 `target_id` 拉取前后上下文窗口与双向翻页游标 → `chat.history.around` |
| C → S | `chat.history.sync_manifest` | 返回按固定桶大小 **200 条**计算的 SHA-256 桶哈希清单（零冗余拉取未变历史）→ `chat.history.sync_manifest` |
| C → S | `chat.history.sync_range` | 按命中差异的 ID 区间批量同步历史（单页预算 384 KiB）→ `chat.history.sync_range` |
| C → S | `chat.media.get` | 校验归属权后按 **64 KiB** 分块流式下发原图（`chat.media.start` / `chunk` / `end`） |

---

## 6. 管理员接口、多端实时协同（`sync.*`）与工作区文件 I/O

### 6.1 管理员管理接口（仅 `role == "admin"`）

- **管理员提权**：`admin.enrollment.request`（控制台打印 5 分钟一次性授权码）→ `admin.enrollment.pending`；提交 `admin.enrollment.confirm` → `admin.enrollment.completed`（自动持久化 UUID 到 `config/mobile_ws.yaml` 并广播 `account.role_changed`）。
- **邀请码与注册策略**：`admin.invite.list`、`admin.invite.create`（支持 `ttl_minutes: 1..10080` 或 `ttl_seconds: 60..604800`、`max_uses: 1..10`、可选 `bound_qq` 与 `note`）、`admin.invite.revoke`、`admin.invite.delete`、`admin.invite.prune_expired`、`admin.invite.set_mode`（`invite_only` / `open` / `closed`）。
- **用户与 QQ 绑定管理**：`admin.account.list`、`admin.account.bind_qq`、`admin.account.unbind_qq`、`admin.account.rename`、`admin.account.delete`（删除普通账号及凭据但保留历史记忆，禁止删除本人或其他管理员）。
- **作图预设管理**：`draw.presets`（所有已登录用户可读）、`admin.draw_preset.upsert` / `admin.draw_preset.delete`（原子写回 `config/draw_presets.yaml` 并实时广播全部在线客户端）。
- **模型状态与直连测速**：`models.group_status`（查询各组健康状态）；`admin.models.test` / `admin.models.test.cancel`（流式回传 `started` / `progress` / `result` / `done` / `cancelled` 并写回 `data/model_status.json`）。
- **系统事件与告警审计**：`admin.events.list`、`admin.events.ack`，以及新告警实时推送 `system.event`（来源为 `events.db`）。

### 6.2 多终端实时协同（`sync.*`）

| 方向 | 帧类型 | 说明 |
| --- | --- | --- |
| C → S | `sync.tasks.list` | 查询当前账号全部进行中/断连宽限期任务及挂起审批 → `sync.tasks.snapshot` |
| C → S | `sync.task.subscribe` / `unsubscribe` | 订阅指定任务或整个账号的实时进度、审批与草稿变更，订阅成功立即回放未决状态 → `sync.task.subscribed` |
| C → S | `sync.draft.get` / `sync.draft.update` | 获取/更新同账号跨设备输入草稿（单调 `revision`，上限 32,768 字符），实时向其他设备广播 `sync.draft.changed` |

### 6.3 受限工作区流式文件 I/O（`workspace.file.*`，仅管理员）

上传与删除严格隔离在 `<workspace_dir>/.an0_mobile_io/<account_owner_key>/` 沙箱内，全路径强制符号链接穿透校验与敏感文件黑名单（拦截 `.env`、`*.key`、`models_config.yaml`、`mobile_ws.yaml`、`channels.yaml`、`access_control.yaml`、`.git` 等）：

| 方向 | 帧类型 | 说明 |
| --- | --- | --- |
| C → S | `workspace.file.upload.start` / `chunk` | **无固定单文件体积上限**（受磁盘最低 **512 MiB** 安全余量守护），每片最大 **4 MiB** 规范 Base64 流式直写磁盘 `.tmp/*.part`，完成后原子重命名并校验/回传 SHA-256（空闲超时 5 分钟） |
| C → S | `workspace.file.list` | 列出 `scope = "sandbox"`（默认）或 `scope = "workspace"` 下的安全目录项（单次最多 500 项） |
| C → S | `workspace.file.download` | 按 **256 KiB** 分块流式回传文件（含 128 KiB 背压让出与 SHA-256 校验） |
| C → S | `workspace.file.delete` | 删除沙箱内单个普通文件（禁止越界或删除符号链接） |
| C → S | `chat.send`（`workspace_files`） | 单轮可附带最多 **16 个**已校验工作区路径供 Agent 直接分析或产出交付物（不污染持久化对话历史） |

---

## 7. 心跳、限流与常见错误码

### 连接保活与默认限额

| 项目 | 默认配置与行为 |
| --- | --- |
| 应用层心跳 | `{"type":"ping","id":"..."}` → `{"type":"pong","id":"..."}`；服务端每 **15 秒**巡检，已认证连接最多容忍 40 次未回应（10 分钟，适配 Android Doze）与 **30 分钟**空闲；未认证连接最多 2 次未回应 / 5 分钟空闲 |
| 写缓冲背压 | 单连接待发送队列达 **2 MiB** 时主动断开防内存膨胀 |
| 连接额度 | 总连接 24、未认证 8、单 IP 12、单账号 3（可在 `config/mobile_ws.yaml` 调整） |
| 频率与日配额 | 握手单 IP 30/min（全服 240/min）；认证单 IP 20/min；对话单账号 20/min、每日 200 次、全服每日 2000 次（UTC 日持久化在 `account.db`） |
| 超时 | 普通未认证 180s（临时接入码对齐邀请剩余时间，单连最长 15 分钟）；对话与绘图默认 600s（可设 `0` 不限总超时）；交互审批 180s |

### 常见错误码

| 错误码 | 含义 |
| --- | --- |
| `authentication_required` / `authentication_failed` | 未登录、凭据错误，或个人接入凭据尝试登录其他账号 |
| `session_expired` / `session_revoked` | 会话失效或被撤销，清除本地会话 Token 重新登录 |
| `registration_disabled` / `invalid_invite_code` / `invite_revoked` | 关闭注册、邀请码无效/过期/用完或已被撤销 |
| `onboarding_register_only` / `client_key_cannot_register` | 当前接入凭据权限不允许该操作 |
| `forbidden` / `admin_required` | 非管理员账号调用管理员专属接口 |
| `approval_not_found` / `invalid_approval_mode` / `invalid_approval_decision` | 交互审批不存在/已过期，或审批参数非法 |
| `username_taken` / `invalid_username` / `invalid_password` / `invalid_current_password` / `password_unchanged` | 用户名或密码校验失败 |
| `invalid_pairing_token` / `already_bound` / `qq_already_bound` | QQ 绑定码无效或存在冲突绑定 |
| `server_access_rotated` / `account_connection_limit` / `authentication_timeout` | 主接入码轮换、同账号设备数满或认证超时 |
| `duplicate_request_id` / `busy` / `rate_limited` / `server_busy` | 重复请求 ID、当前记忆身份正忙或触发限流 |
| `account_daily_limit` / `server_daily_limit` | 当日调用额度已满（UTC 次日重置） |
| `request_timeout` / `generation_failed` / `unsafe_model_output` / `memory_save_failed` | 执行超时、模型失败、内容安全拦截或落库失败 |

---

## 8. 协议回归与联调验证

```bash
# AN0 服务端全量 lint 与回归测试（含 WS v3/v4、工作区 I/O、多端同步测试）
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 与 AN0-APP 真实联调（Rust an0-test-fixture 驱动 Android OkHttp 客户端单测）
cargo build --bin an0-test-fixture
cd ../AN0-APP
NODE_BINARY=/path/to/AN0/target/debug/an0-test-fixture \
  ./gradlew testDebugUnitTest --tests an0.assistant.a01.data.AnoSocketTest
```
