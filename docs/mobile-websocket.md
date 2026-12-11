# 移动客户端 WebSocket / 账户协议 v3

本服务由 AI-Plugin 自己提供，与云崽的其他 WebSocket 服务相互独立。默认关闭，插件监听 `127.0.0.1:8700`，路径为 `/ai-plugin/mobile`。协议 v3 在 HTTP Upgrade 阶段强制校验服务器接入码，通过后仍需独立账户和设备会话认证。不读取旧版的 `AI_PLUGIN_MOBILE_WS_TOKEN`，不兼容 v1/v2 客户端。

## 启用与访问地址

1. 编辑云崽下的 `plugins/AI-Plugin/config/mobile_ws.yaml`，设置 `enabled: true`。首次加载插件会从 `config_template/mobile_ws.yaml` 复制默认配置。
2. 确认 `model_group` 对应的对话模型可用，然后重启云崽。首次成功启动时，控制台显示一条 43 位服务器接入码，请保存；后续重启不会再次显示明文。遗失或泄露时由机器人主人发送 `#ai移动端重置接入码`，从控制台取得新码。
3. 同机测试可使用 `ws://127.0.0.1:8700/ai-plugin/mobile`。Android 远程访问需要同机反向代理提供 WSS；客户端填写的是代理对外的 IP/域名及 TLS 端口，常见为 `443`，路径保持一致。插件的 `8700` 是回环地址端口，直接从手机连接 `ws://服务器IP:8700` 不会连通。
4. Android 服务器设置需保存 WSS 地址（含路径）和接入码，在握手中设置 `Authorization: Bearer <接入码>`。不要把接入码放入 URL、聊天消息或硬编码进 APK；公网客户端必须验证 TLS 证书，使用 IP 时证书也需要匹配该 IP。
5. 创建所需账户后可设置 `registration_enabled: false`，重启后关闭注册，不影响已有账号登录。

Nginx HTTPS 站点内示例（证书、域名和站点的 `listen 443 ssl` 按实际环境配置）：

```nginx
location = /ai-plugin/mobile {
    proxy_pass http://127.0.0.1:8700/ai-plugin/mobile;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header Host $host;
    proxy_set_header Authorization $http_authorization;
    # 覆盖为客户端实际 IP，不要透传客户端自报的地址。
    proxy_set_header X-Forwarded-For $remote_addr;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_read_timeout 900s;
}
```

配合上面的代理头设置 `trust_proxy: true`，握手、认证、注册及绑定的 IP 限流才能区分真实用户。此模式只接受实际来自回环地址、`X-Forwarded-Proto: https`、且 `X-Forwarded-For` 为单个合法 IP 的连接；缺失或带有地址链时返回 403。该示例适用于 Nginx 直接终止 TLS 的单层代理。如果有 CDN/多层代理，需要先正确配置可信代理并把最终可信地址覆盖为单个 IP，不能直接转发客户端自报的这些头。默认 `false` 忽略代理头，同一代理后的用户共享 IP 限额。

HTTP 握手示意（客户端的 WebSocket 库生成 Upgrade 所需其他头）：

```http
GET /ai-plugin/mobile HTTP/1.1
Authorization: Bearer <43-character-server-access-key>
```

无接入码、格式错误或接入码不匹配时，在分配 WebSocket 和执行密码校验前返回 **401**；路径、Origin 或代理头不合法返回 **403**；握手过频返回 **429**（`Retry-After: 60`）；连接额度满返回 **503**。客户端不要对这些错误无限立即重连。

原生 Android WebSocket 库需支持自定义握手头。原生客户端不用发送 `Origin`，有该头时必须精确匹配 `allowed_origins`。浏览器原生 WebSocket API 不能设置 `Authorization`，所以普通网页不能仅靠 Origin 白名单接入；当前协议面向原生客户端。URL 查询参数、二进制帧和协议未声明字段都会被拒绝。

三种凭据用途独立：

| 凭据 | 用途 | 来源与保管 |
| --- | --- | --- |
| 服务器接入码 | 允许建立 WebSocket | 服务器控制台生成，用户按服务器配置；不代替账号登录 |
| 账号会话 token | 认证某个账号、某台设备 | 登录/续期返回，客户端安全保存；只有它授权访问账号与记忆 |
| QQ 一次性绑定码 | 证明有权绑定指定 QQ | 主人生成、控制台复制；5 分钟、限用一次 |

接入码重置会立即中断所有旧连接和正在生成的任务，旧接入码无法重新握手；账号与设备会话保留，更新接入码后可用原有账号会话续期。控制台输出可能被 systemd、PM2、容器等收集为日志，访问这些日志也需要妥善控制。普通插件日志、QQ 回复、`server.hello` 和状态查询不会显示凭据明文。接入码泄露后应重置，并检查设备会话与绑定状态。

## 连接与账号

全部消息为 JSON 文本帧。服务端连接后主动发送：

```json
{
  "type":"server.hello","protocol":3,"registration_enabled":true,
  "model_groups":{"default":"flash","available":["flash","pro"],"draw_default":"flash","draw_available":["flash","pro"]},
  "authentication":["account.login","account.session","account.password_reset","account.register"],
  "limits":{"max_text_chars":12000,"auth_timeout_seconds":30,"request_timeout_seconds":600,"max_message_bytes":104857600,"max_frame_bytes":8388608,"max_image_chunk_bytes":4194304},
  "features":{"text_chat":true,"markdown":true,"qq_binding":true,"image_input":true,"chunked_image_upload":true,"tool_calling":true,"role_scoped_tools":true,"chat_options":true,"password_reset":true,"draw_image":false,"draw_only":false,"output_images":false,"admin_enrollment":true,"admin_tools":true,"streaming":false,"history_pagination":true,"history_images":true,"request_id_required":true}
}
```

默认须在连接后 30 秒内完成账号认证，心跳不会延长此期限。同一连接连续 3 次凭据错误会关闭。`features.image_input` 与 `features.chunked_image_upload` 表示图片能力；`features.tool_calling` 表示服务端工具能力，实际工具还受账号角色、插件配置和本轮用户意图限制。`max_frame_bytes` 是固定 8 MiB 的单帧上限，`max_image_chunk_bytes` 是每块原始图片数据上限（默认 4 MiB）。`max_message_bytes` 是每轮图片原始字节总预算，默认 100 MiB、可配置为 32 KiB–1 GiB；服务端同时以此预算限制所有尚未完成的上传预留内存。协议不另设单图大小或图片数量限制，但设备、服务端内存、代理与上游模型仍有实际资源限制。模板不会覆盖已有的 `config/mobile_ws.yaml`，旧安装需将 `max_message_bytes` 调整为 `104857600` 并重启。支持 JPEG、PNG、WebP、GIF；客户端发送并由服务端转交的是原始字节，均不缩放、不转码、不压缩。`chat.send` 必须携带 `request_id`（1–64 位 ASCII 字母、数字、下划线或连字符），`chat.cancel` 使用目标请求 ID；其他请求也建议携带，响应尽可能原样带回。服务端按账号记录已受理的聊天 ID，在本次进程内保留 30 分钟、覆盖重连；重复发送返回 `duplicate_request_id`，不重放结果。不提供跨重启的幂等保证。账号操作失败返回 `error`；聊天失败返回 `chat.error`，均包含 `code`，可附带便于展示的 `message`。

注册后自动登录：

```json
{"type":"account.register","username":"alice","password":"your-long-password","device_name":"Android phone","request_id":"register-1"}
```

密码登录（每次登录创建独立的设备会话）：

```json
{"type":"account.login","username":"alice","password":"your-long-password","device_name":"Android phone","request_id":"login-1"}
```

用户名为 3–32 位 ASCII 字母、数字或 `._-`，不区分大小写。密码为 10–128 个 Unicode 字符、最多 512 个 UTF-8 字节；设备名最多保留 80 个字符。

注册、登录、会话续期和修改密码成功均返回同一结构：

```json
{
  "type":"account.authenticated",
  "protocol":3,
  "request_id":"login-1",
  "account":{"id":"account-uuid","username":"alice","qq_user_id":null,"role":"user"},
  "memory":{"shared_with_qq":false},
  "session":{"id":"session-uuid","token":"43-character-base64url-secret","expires_at":1797081600000}
}
```

`expires_at` 为 Unix 毫秒时间戳。设备会话有效期为 30 天，每个账户最多保留 10 个有效设备会话；超过后撤销最早的会话。客户端使用 Android Keystore 等安全存储持久保存 token，不必保存登录密码。
账号密码忘记后，客户端可以使用服务器主人生成的一次性恢复码重置密码。主人通过 QQ 向机器人发送 `#ai移动端找回码 用户名`，恢复码只输出到插件所在服务器的控制台，10 分钟有效且仅可使用一次；不要通过群聊、普通日志或不可信渠道转发。客户端先连接服务器，在登录页选择“忘记密码”，提交用户名、恢复码和新密码。服务端数据库只保存恢复码摘要，密码重置成功后会撤销此账号的所有已登录设备会话，客户端需重新登录。恢复码不支持自行邮件找回，必须由服务器主人核验身份后生成。

```json
{"type":"account.password_reset","username":"alice","token":"43-character-recovery-token","new_password":"your-new-long-password","request_id":"reset-1"}
```

成功响应为 `account.password_reset.completed`；失败返回通用恢复码错误或限流错误。客户端不应记录恢复码或新密码。

连接地址可以使用域名或 IP；插件本身仍只监听回环地址。手机远程连接必须使用 `wss://`，且 TLS 证书 SAN 必须包含客户端填写的 IP 地址，例如 `wss://1.13.179.251:443/ai-plugin/mobile`。仅有 FRP TCP 映射并不会自动提供 TLS；如果 `1.13.179.251:8700` 后端是普通 WS，就不能直接当作 WSS 地址使用。仅本机调试地址允许明文 `ws://`。不要在公网开放明文 WebSocket。

`account.role` 为 `user` 或 `admin`，由服务端配置决定，不接受客户端自报身份。

## 移动端管理员授权（服务端协议）

登录后的账户可以发起管理员授权申请。申请与确认必须由同一个有效登录会话完成；申请不会直接授予权限。

```json
{"type":"admin.enrollment.request","request_id":"admin-enroll-1"}
```

服务端只在插件控制台输出随机一次性授权码，移动端响应不包含授权码：

```json
{"type":"admin.enrollment.pending","request_id":"admin-enroll-1","expires_at":1797081600000}
```

将控制台中的码提交回同一登录会话：

```json
{"type":"admin.enrollment.confirm","code":"粘贴控制台授权码","request_id":"admin-enroll-2"}
```

成功返回 `admin.enrollment.completed`，账户角色变为 `admin`；服务端会把 UUID 形式的 `account.id` 追加到 `plugins/AI-Plugin/config/mobile_ws.yaml` 的 `admin_account_ids`，以原子替换方式保存并保留其他 YAML 设置。管理员身份在后续认证、`account.info` 中返回；服务重启后仍有效。授权码随机生成、5 分钟过期、每账户 5 分钟最多申请一次、每服务 5 分钟最多 5 次；单个挑战最多允许 5 次错误提交。挑战只保存在内存中，服务重启、会话失效或接入码重置后作废。配置文件里的管理员 ID 是唯一授权来源。QQ 绑定不会自动授予管理员身份。主人可以通过 `#ai移动端管理员列表` 查看 ID，或用 `#ai移动端管理员移除 账户ID` 撤销；撤销会立即关闭该账户的现有设备会话。也可手动编辑 `admin_account_ids`，编辑后重启插件使配置重新加载。

工具调用由服务端在每轮请求中规划、校验和执行（包含语义工具发现与歧义裁决、主模型结构化规划与参数编译、轮次观察验证、受限多轮 Agent 闭环，以及按 `mobile_agent:<account.id>` 隔离的近期任务续接语境），不接受客户端直接提交工具名或参数。普通账号开放联网搜索、天气、本人记忆检索、本人个人档案更新（屏蔽 QQ 群聊日志），以及在客户端允许绘图时的 `draw_image`；纯文本模型组接收图片时可按 `enable_vision_relay` 自动转述。已授权的移动管理员按与 QQ 端一致的服务端配置开关（`enable_web_search` / `enable_web_fetch`、`enable_shell_exec`、`enable_shell_session`）额外开放网页抓取、系统状态、结构化配置管理、工作区读写/校验以及受限 Shell / 持久 Shell 会话，其中高风险 Shell 命令需在移动端直接回复「确认执行」或「取消」完成二次确认（与 QQ 端待确认队列隔离）。移动端始终不开放任何 QQ 平台强关联工具（群聊上下文/摘要/消息/退群/群管理/群文件/QQ 用户查询）和文件收发工具（`file_send` / `file_download`）；工具权限在服务端按账户角色、全局开关和当前用户指令多重校验。搜索图片发送能力仅属于 QQ 渠道，移动端搜索固定为纯文字结果。

授权码只在控制台输出，但 systemd、PM2 或容器可能采集 stdout；请像 QQ 绑定码一样保护这些日志。

断线重连时用本设备 token 认证：

```json
{"type":"account.session","token":"saved-session-token","device_name":"Android phone","request_id":"resume-1"}
```

**每次成功续期都会轮换 token，并延长 30 天。必须保存返回的新 token；旧 token 立即失效。** 会话 ID 保持不变，旧连接若正使用该会话会被关闭。多个设备应分别使用密码登录获得独立会话。续期响应丢失时可用密码重新登录。

已经认证的连接不能再次调用注册/登录/续期；需要另建连接。获取当前账户与绑定状态：

```json
{"type":"account.info","request_id":"info-1"}
```

返回 `account.info`，包含 `account` 和 `memory`。

## QQ 绑定与共享记忆

1. 在移动端注册或登录。未绑定时也可以聊天，记忆归属于该移动账户，使用内部的 `mobile_<account UUID>` 身份保存。
2. 在 QQ 中由机器人主人发送 `#ai移动端绑定码 123456789`。
3. **一次性绑定码只输出到服务器控制台，不发到 QQ 回复，也不送给 AI。** 5 分钟过期，重新生成会作废该 QQ 的旧码。
4. 登录后的移动端同时提交 QQ 和绑定码：

```json
{"type":"account.bind_qq","qq":"123456789","token":"console-pairing-token","request_id":"bind-1"}
```

成功：

```json
{
  "type":"account.bound",
  "request_id":"bind-1",
  "account":{"id":"account-uuid","username":"alice","qq_user_id":"123456789"},
  "memory":{"shared_with_qq":true}
}
```

QQ 字段必须是字符串，不能只凭 QQ 号绑定。绑定码只能成功消费一次；一个账户最多绑定一个 QQ，一个 QQ 最多绑定一个账户。

绑定后，每轮移动端对话读取该 QQ 现有的个人历史、记忆摘要和档案，新对话也追加到同一份 QQ 记忆中。QQ 普通聊天和畅聊保存也改为追加本轮消息，避免两端同时保存时覆盖对方的新记录。当前会话和历史记录都向模型标明来自 QQ 或移动客户端；摘要及向量记忆保留来源信息。若插件已启用向量记忆，移动端也会自动检索当前已验证身份有权访问的个人记忆，不取得主人或跨用户查询权限。

绑定前的移动独立记忆保留在原身份下，**不会自动合并到 QQ 记忆**。解绑后重新登录，移动账号重新使用原来的独立记忆。QQ 原始记忆不会因为解绑被删除。绑定发生时，同账号正在生成的聊天被取消，其他在线设备收到 `account.changed`。

主人命令：

| 命令 | 行为 |
| --- | --- |
| `#ai移动端绑定码 QQ号` | 在服务器控制台生成一次性绑定码 |
| `#ai移动端绑定状态 QQ号` | 查看绑定账号 |
| `#ai移动端解绑 QQ号` | 作废未使用的绑定码、解除绑定、撤销该账号全部设备会话 |

已经绑定的 QQ 须先由主人解绑再换绑。解绑、设备撤销、改密和 token 轮换后，旧会话不能继续读取或保存 QQ 记忆；正在生成的响应也会重新检查授权。token 持有人拥有对应会话权限，应仅在本人设备中使用。

## 对话、取消与心跳

```json
{"type":"chat.send","request_id":"chat-1","text":"继续聊上次的话题"}
```

文字和图片可以作为同一条 `chat.send` 的组成部分发送，不需要 QQ 的“合并转发”或合并消息协议；客户端界面可以在同一个用户气泡中展示说明文字和多张图片。纯图片消息也允许，服务端会补充一个默认观察请求。图片使用 Base64 内嵌在 JSON 文本帧中：

```json
{"type":"chat.send","request_id":"chat-image-1","text":"这张图里是什么？","images":[{"mime_type":"image/jpeg","data":"/9j/4AAQ..."}]}
```

`images` 可省略；兼容小图时可直接内嵌于 `chat.send`，但大图应使用下方的分块协议，避免超过固定的 8 MiB 单帧限制。服务端不设单张大小或图片数量限制，`max_message_bytes` 仅限制每轮所有图片原始字节的合计，且预留上传内存也受同一预算控制。客户端发送原文件字节与 MIME，不压缩、不缩放、不转码、不限制图片分辨率尺寸；服务端校验 MIME 与文件签名后，将相同字节送入内容安全审核和模型，并将原图落盘至对应账号目录。对话记忆默认只保存文字、图片元数据与“本轮附带 N 张图片”的标记；当用户后续轮次未传新图但明确指代此前图片，或紧邻追问上一轮含图/被截断的回复（如“重新说一下”“其他的呢”）时，服务端会按需从当前账号的历史图片目录自动回载最近一轮的原图（受单轮字节预算保护，不重复落盘）；切换无关话题时不会回载。若模型因达到 `max_tokens`（默认 16384，可配 128–32768）或输出字符上限截断回复，服务端会在正文末尾追加截断提示并在 `chat.done` 中标记 `truncated: true`。Markdown 图片链接不代表服务器会自动传回或托管图片。

大图分块流程为：发送图片描述，收到 `ready` 后逐块发送并等待每个 ACK；所有图片收到 `completed` 后，再发送带 `upload_id` 的 `chat.send`。每块 `data` 是该块原始字节的独立 Base64，默认每块最多 4 MiB。上传最多保留 5 分钟；客户端可用同一 `request_id` 的 `chat.cancel` 释放未完成上传。

```json
{"type":"chat.image_upload.start","request_id":"chat-image-1","images":[{"mime_type":"image/jpeg","size_bytes":12582912}]}
{"type":"chat.image_upload.ready","request_id":"chat-image-1","upload_id":"upload-id","image_index":0,"next_offset":0}
{"type":"chat.image_upload.chunk","request_id":"chat-image-1","upload_id":"upload-id","image_index":0,"offset":0,"data":"<base64 chunk>"}
{"type":"chat.image_upload.chunk_accepted","request_id":"chat-image-1","upload_id":"upload-id","image_index":0,"next_offset":4194304}
{"type":"chat.image_upload.completed","request_id":"chat-image-1","upload_id":"upload-id","total_bytes":12582912}
{"type":"chat.send","request_id":"chat-image-1","text":"这张图里是什么？","upload_id":"upload-id"}
```

先返回：

```json
{"type":"chat.started","request_id":"chat-1"}
```

完成时先将用户和 AI 两条消息作为同一批追加到 SQLite，再返回：

```json
{"type":"chat.done","request_id":"chat-1","text":"## 回复标题\n\n**AI 的最终回复**","format":"markdown","saved":true,"date":"2026-12-07","created_at_ms":1796608800123,"model_id":"example-chat-model","elapsed_ms":1420,"usage":{"input_tokens":320,"output_tokens":128,"incomplete":false}}
```

`chat.done.model_id` 是可选字段，表示插件在最终回复的成功请求中使用的模型 ID（故障切换时是成功的候选模型），不是 `model_group`，也不是审核、工具调用或绘图模型的 ID。旧版服务端可能不返回此字段，客户端此时隐藏模型名，仍正常显示其他数据。

`server.hello.features.markdown: true` 声明 Markdown 输出能力，`chat.done.format: "markdown"` 表示 `text` 是 Markdown 源文本，由客户端解析和渲染。JSON 中的 `\n` 会在解析后成为真正的换行，不要再次转义，也不要把整段答复包成代码块。移动端可支持标题、加粗、斜体、列表、引用、表格、链接和带语言标记的代码块；普通文字也能作为 Markdown 显示。错误、绑定和状态提示的 `message` 字段按普通文字展示。

当 `features.chat_options` 为 true 时，`model_groups.available` 是本连接允许选择的对话模型组，`model_groups.default` 是默认组；`model_groups.draw_available` 是实际配置了可用绘图模型的组，`model_groups.draw_default` 是默认绘图组。客户端可在 `chat.send` 增加 `model_group`、布尔值 `allow_draw`、`draw_only` 和 `draw_model_group`；未提供时分别回退到默认对话组、关闭绘图、关闭仅绘图和默认绘图组。当 `draw_only: true`（需 `features.draw_only: true`）时，服务端走无上下文污染的独立绘图直通链路：不读取历史对话、记忆摘要或向量记忆，不触发意图路由或二次聊天模型，直接将本轮文本与参考图送往 `draw_model_group`；落库记录带 `draw_only: true` 标记，仅用于移动端 `chat.history` 回看，不写入向量索引、不触发记忆摘要，且在所有 AI 上下文与记忆读取路径中被排除。整轮 `request_timeout_seconds` 默认与上限均为 600 秒；即使旧配置设为较小值，`allow_draw`、`draw_only` 与 `ultra` 对话组也会在运行时自动保底至少 600 秒。服务端会再次校验模型组，绘图组还会校验必须存在于 `draw_available`。绘图还必须由服务端 `draw_image_enabled: true` 开启、存在可用绘图模型、客户端本轮勾选，并由服务端确认用户明确提出绘图请求。绘图组内配置多个模型时仍按服务端故障转移顺序选择具体模型。绘图结果通过 `chat.image.start`、`chat.image.chunk`、`chat.image.end` 分块返回；单张输出上限由 `limits.max_output_image_bytes` 声明。

移动端提示词明确允许 Markdown，QQ 的纯文本限制只在 QQ 渠道生效。已有 `ai_prompt.yaml` 中旧模板的 QQ 格式要求会在构造移动端人设时限定作用范围，无需重写已有配置；其他自定义人设继续保留。共享记忆保留移动端的 Markdown 源文本及来源标记，当前回复格式由当前渠道决定，不随历史消息的来源变化。

客户端将 Markdown 视为展示内容，不执行其中的 HTML、JavaScript 或其他脚本。渲染层关闭原始 HTML，链接仅接受 `http`/`https`；代码块始终作为可复制的文本。移动客户端支持在同一条消息中发送文字和图片；AI 回复中的 Markdown 图片链接不会自动联网加载。渲染可能被长度上限截断的 Markdown 时，也应保持界面可用。

审核阻止生成时返回 `chat.blocked`，带 `request_id` 和可展示的 `message`。失败返回 `chat.error`。被阻止、生成失败、输出不可发送、或者在生成阶段成功取消的请求不会追加记忆。每轮使用已有的内容安全审核，审核不确定或不可用时也不继续生成。

取消正在审核或生成的请求：

```json
{"type":"chat.cancel","request_id":"chat-1"}
```

成功返回 `chat.cancelled`。已经进入记忆提交阶段时返回 `chat.error` / `request_already_finishing`；已保存的消息不能再通过取消撤回。若连接恰在提交后断开，服务端可能已保存但客户端尚未收到 `chat.done`。同一 ID 在 30 分钟内会被拒绝，无法用它查询之前的结果；改用新 ID 会作为另一轮对话处理，因此断线后的未知结果应交由用户确认，避免自动重复扣额度或写入记忆。已占用的请求 ID 在取消、失败或额度拒绝后也需换新 ID 重试。

拉取聊天历史（`features.history_pagination: true`）：

```json
{"type":"chat.history","request_id":"hist-1","limit":30,"scope":"mobile","before_id":120}
```

`scope` 支持 `mobile`（默认，仅移动客户端消息）和 `all`（包含同记忆身份下的 QQ 对话）；省略 `before_id` 返回最新一页。返回 `chat.history`，`items` 按时间升序排列，每条包含 `id`、`role`、`text`、`format`、`date`、`created_at`、`created_at_ms`（优先取记录写入时的毫秒 UTC 时间戳，旧记录由数据库 UTC `created_at` 换算）和 `source`；助手回复在有记录时还会携带 `model_id`、`elapsed_ms` 和 `usage`（`input_tokens`、`output_tokens`、`incomplete`）；用户发送的原图保存在 `plugins/AI-Plugin/data/mobile_client/pictures/<owner-hash>/`，AI 回复/生成的原图独立保存在 `plugins/AI-Plugin/data/mobile_client/ai_pictures/<owner-hash>/`（均不做自动清理；`chat.media.get` 兼容读取历史遗留在 `pictures/` 中的 AI 图片），并在历史条目中携带 `images` 元数据列表；仅绘图条目额外携带 `draw_only: true`。

按 `media_id` 拉取历史原图（`features.history_images: true`，按当前账号记忆身份严格隔离）：

```json
{"type":"chat.media.get","request_id":"media-1","media_id":"<uuid>"}
```

服务端校验归属后依次分块返回 `chat.media.start`、多个 `chat.media.chunk`（每块 64 KiB Base64）和 `chat.media.end`；文件不存在或不属于当前账号时统一返回 `chat.error`（`media_not_found`）。

应用心跳（传输层也每 30 秒发送 WebSocket ping）：

```json
{"type":"ping","id":"heartbeat-1"}
```

返回 `{"type":"pong","id":"heartbeat-1"}`。无活动请求且 15 分钟没有客户端消息的连接被关闭。

## 设备会话与改密

查看当前账号有效设备会话：

```json
{"type":"account.sessions","request_id":"sessions-1"}
```

返回 `account.sessions` / `sessions` 数组，条目包含 `id`、`device_name`、`created_at`、`expires_at`、`current`，不返回任何设备 token。

撤销某个属于自己的设备会话：

```json
{"type":"account.revoke_session","session_id":"target-session-uuid","request_id":"revoke-1"}
```

返回 `account.session_revoked`。被撤销的在线连接收到 `account.invalidated` 并关闭。无权撤销其他账户的会话。

退出当前设备：

```json
{"type":"account.logout","request_id":"logout-1"}
```

返回 `account.logged_out`，撤销当前会话并正常关闭连接。客户端删除本地 token。

修改密码（须提供当前密码）：

```json
{"type":"account.change_password","current_password":"old-long-password","new_password":"new-long-password","request_id":"password-1"}
```

成功撤销所有旧会话，再返回一个新的 `account.authenticated` 给当前设备。客户端替换本地 token，其余设备须重新登录。暂未提供忘记密码恢复/管理员重置接口。

## 数据、限制与错误码

账户库固定为云崽目录下的 `plugins/AI-Plugin/data/mobile_client_db/account.db`，与原有 `data/database/ai_plugin.db` 记忆库分开。账户库保存加盐 scrypt 密码摘要、服务器接入码/设备 token/QQ 绑定码的 SHA-256 摘要、QQ 绑定和每日对话计数，不保存密码或 token 明文，不保存聊天内容。新密码使用 scrypt `N=16384,r=8,p=5`；旧账号数据库会自动迁移，旧密码摘要在成功登录时升级。目录权限 `0700`、数据库权限 `0600`；使用 SQLite WAL，备份运行中的数据库应使用 SQLite 备份方式，或停机后完整处理 WAL 状态。

默认资源限制：

| 项目 | 默认值/行为 |
| --- | --- |
| 全部连接 / 未登录连接 | 8 / 2 |
| 单 IP / 单账号在线连接 | 4 / 3；同一会话续期会替换旧连接 |
| 握手 | 每 IP 每分钟 30 次，全服务每分钟 240 次；错误接入码也计次 |
| 账号认证 | 每 IP 每分钟 20 次、每用户名每分钟 10 次、全服务每分钟 120 次；最多同时处理 2 个认证任务 |
| 注册 | 额外限制每 IP 每小时 5 次 |
| QQ 绑定 / 修改密码 | 每账号每分钟 5 次；绑定另限每 IP 每分钟 10 次 |
| 聊天 | 每账号每分钟 20 次；每个记忆身份同时一个移动端请求 |
| 每日对话额度 | 每账号 200 次、全服务 2000 次，按 UTC 自然日统计 |
| 待完成底层调用 | 最多 `max_connections` 个；取消但尚未结束的调用仍占名额 |
| 帧与队列 | 每连接每分钟 180 个数据/控制帧；等待处理最多 8 个消息；不启用压缩 |
| 消息 | 单 WebSocket 帧固定最多 8 MiB；每轮图片原始字节默认 100 MiB（`max_message_bytes` 可配置 32 KiB–1 GiB），每块最多 4 MiB；图片无单张大小/数量限制 |
| 上下文 | 最近 12 条历史、合计约 16,000 字符；摘要、档案、语义检索另有限长 |
| 超时 | 账号认证 30 秒、对话与仅绘图默认 600 秒；无请求且 15 分钟没有客户端消息时关闭 |

以上可配置项见 `config_template/mobile_ws.yaml`。每日额度保存在账户库，重连、重启、QQ 绑定状态变化都不会重置；额度检查与占用在同一个事务内，拒绝不会部分扣减。通过参数/并发/频率校验并取得额度后即计一次，后续审核拦截、取消或模型失败仍计次，防止反复取消消耗模型资源。只保留最近约一周的每日计数。其他短期限流、重复请求 ID 记录保存在进程内，重启清空。每日次数限制不是 token 或费用精确预算：一次请求可涉及审核、语义检索、生成及记忆总结。

大流量攻击仍需要上游代理、网络防火墙等处理。对外使用 WSS，避免公开原始 8700 端口，按需关闭注册；这些部署措施与插件内的认证和限流配合使用。

主人可在 QQ 中发送 `#ai移动端状态` 查看协议、接入码版本、连接数、任务数和安全拦截计数，不会显示任何凭据。`#ai移动端重置接入码` 生成新入口凭据，只在服务器控制台显示。

常见错误码：

| 错误码 | 客户端处理 |
| --- | --- |
| `authentication_required` | 先注册/登录/续期 |
| `authentication_failed` | 检查密码，或改用密码登录获取新会话 |
| `session_expired`、`session_revoked` | 删除失效 token，重新登录 |
| `registration_disabled` | 当前服务器关闭注册 |
| `username_taken`、`invalid_username`、`invalid_password` | 展示账号输入错误 |
| `invalid_pairing_token` | 检查 QQ、绑定码和有效期 |
| `already_bound`、`qq_already_bound` | 由主人检查旧绑定 |
| `account_changed` | 刷新绑定状态，再发送新请求 |
| `unsupported_fields`、`unsupported_message` | 检查协议版本与字段 |
| `rate_limited`、`server_busy` | 稍后重试，避免立即重连循环 |
| `server_access_rotated` | 更新服务器接入码，再建立连接并认证账号 |
| `account_connection_limit` | 关闭其他设备连接后重试；此次登录产生的会话已撤销 |
| `authentication_timeout` | 在新连接的认证期限内完成登录 |
| `request_id_required`、`invalid_request_id` | 生成合法请求 ID |
| `duplicate_request_id` | 已受理过该 ID；不自动重复提交，不提供结果重放 |
| `account_daily_limit`、`server_daily_limit` | 当天额度已用完，等 UTC 次日或联系管理员调整配置 |
| `busy` | 等当前账号请求完成 |
| `request_timeout`、`generation_failed` | 提示用户稍后重试 |
| `unsafe_model_output`、`empty_model_output` | 本轮没有可发送回复 |
| `memory_save_failed` | 未确认保存成功，提示用户检查服务状态 |

当前使用 JSON 文本帧，AI 回复支持 Markdown，采用非流式接口，不开放 QQ 平台工具、文件收发工具、底层模型参数或客户端自报历史/用户身份。普通用户可调用联网搜索、天气、本人记忆检索、本人档案更新与按需绘图；移动管理员在对应全局开关开启时，可额外调用网页抓取、系统状态、配置管理、工作区读写/校验与高风险二次确认保护的 Shell / 持久 Shell 会话（支持只读硬件诊断命令如 `smartctl`/`nvme`/`sensors` 低风险直通，以及与 QQ 端隔离的多轮 Agent 任务追踪；`draw_only` 仅绘图路径不读写 Agent 任务上下文）。后续移动端可补断线结果恢复、跨重启的请求幂等、流式回复、账户恢复与注销。绑定前后的独立记忆合并需要明确的迁移策略，当前不自动执行。

## 回归测试

```sh
node scripts/mobile_account_eval.js
node scripts/mobile_memory_eval.js
node scripts/mobile_ws_eval.js
node scripts/mobile_ws_security_eval.js
npm test
```

新增测试使用临时账户/记忆库和本地假模型，不读取线上记忆，也不请求真实 AI 服务。
