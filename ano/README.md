# ANO Android 客户端

ANO 是 AI-Plugin 的原生 Android 客户端第一版。应用名为 `ANO`，包名为 `com.ai.plugin.ano`，版本 `0.1.9`（Build 10）。使用 Kotlin、Jetpack Compose 和 Material 3，支持浅色/深色主题，聊天为主界面，账号与设置从右上角三点菜单进入。

工程目标为 Android 16（`compileSdk 36`、`targetSdk 36`），最低支持 Android 8.0（`minSdk 26`）。已为 Android 16 的边到边布局、键盘和手势区域留出空间，支持横竖屏。目标手机为 Xiaomi 13 Pro / Android 16 / HyperOS 3.0.312.0；当前尚未在这台实机上验证。

## 安装和构建

Debug APK 输出：`ano/app/build/outputs/apk/debug/app-debug.apk`。这是开发测试包，复制到手机后可以安装。连接并授权 USB 调试设备时，也可以执行：

```bash
adb install -r app/build/outputs/apk/debug/app-debug.apk
```

使用 Android Studio 打开 `ano/` 目录，等待 Gradle 同步后运行 `app`。命令行需要 Java 17+、Android SDK 36；在 `ano/` 下执行：

```bash
ANDROID_HOME="$HOME/Android/Sdk" ./gradlew :app:assembleDebug
```

Gradle Wrapper 固定为 8.13，使用官方分发包及 SHA-256 校验。未保存本机 SDK 绝对路径，其他机器可用 Android Studio 或 `local.properties` 配置 SDK。

## 首次使用

1. 在 AI-Plugin 服务端启用移动 WebSocket，并从控制台取得 43 位服务器接入码。接口协议为 v3。
2. 插件默认监听 `127.0.0.1:8700`。远程访问需要反向代理提供 WSS；ANO 填写代理的对外地址，例如 `wss://example.com:443/ai-plugin/mobile`。8700 是插件内部端口，手机不能直接访问服务器的回环监听。
3. 地址可包含 IP、端口和路径，省略路径时自动使用 `/ai-plugin/mobile`。IP 连接的证书必须匹配该 IP。远程连接要求 WSS，本机调试支持 `ws://127.0.0.1:8700`、`ws://localhost:8700`，模拟器调试支持 `ws://10.0.2.2:8700`。
4. 在 ANO 填入接入码，连接后注册或登录。再次打开 App 会用保存的 session 续期；每次续期返回的新 token 会覆盖旧 token。
5. 忘记密码时，联系服务器主人核验身份后在机器人发送 `#ai移动端找回码 用户名`。恢复码只在服务器控制台显示，10 分钟内有效且仅用一次；客户端登录页的“忘记密码”入口输入恢复码后设置新密码。重置会让所有设备退出登录。
6. 从右上角三点菜单进入「我的与设置」，再打开「绑定 QQ 记忆」提交 QQ 号和一次性绑定码。机器人主人在 QQ 发送 `#ai移动端绑定码 QQ号`，再从服务器控制台复制绑定码。绑定码有效期为 5 分钟且只能使用一次。
7. 绑定后继续使用 QQ 的共享记忆，双方的新对话会保存到同一记忆身份，AI 会知道消息来自 QQ 还是移动端。绑定前的移动端独立记忆保留，不会自动合并到 QQ 记忆。

更换服务器地址会清除本机旧服务器的账号 session，避免把它发送到另一台服务器。同一地址更换接入码会保留 session，重新连接后续期。编辑相同服务器时，接入码留空可沿用已保存值。

## 已接入的功能

- 服务器接入码握手认证、账号注册和登录、session 续期与退出。
- QQ 一次性绑定与共享记忆状态展示。
- 管理员申请入口默认隐藏；在「我的与设置」中连续点击客户端版本号 16 次后显示。授权码仅显示于插件服务器控制台，需在 5 分钟内回填；角色只接受服务端响应，不在客户端持久化授权码，服务端仍执行完整认证和权限校验。
- 对话可由服务端按当前指令调用工具：普通账号开放联网搜索、天气和本人记忆检索；管理员额外开放网页抓取、系统信息及工作区只读查询。Shell、写入、QQ 消息与群操作不向移动端开放。
- 输入栏可选择服务端开放的模型组；服务端 `draw_image_enabled` 启用后，可为单轮勾选绘图权限。绘图仍须由当前消息明确要求，服务端按账号权限和内容审核规则执行。
- 可接收绘图工具生成的图片并与最终 Markdown 回复一起展示，图片通过 WebSocket 分块传输。
- Markdown 标题、粗体、斜体、行内代码、代码块、引用、嵌套列表、表格及 HTTP/HTTPS 链接。
- Android 系统图片选择器多选图文混合发送；原图字节和 MIME 不压缩、不缩放、不转码，数量和单图大小无应用层限制。完整消息仍受服务端 `max_message_bytes` 帧上限及 Android/网络/上游模型实际能力约束；仅为聊天气泡另外生成小预览，长期记忆不保存图片本体。
- 代码块复制、正文选择、停止生成、持久保存的大字号阅读设置。
- 连接状态、手动重连、前台恢复时对断开的连接续期、生成失败/取消/结果未知提示；最近一条失败请求可手动重试，图片原图仅在该请求待重试期间暂存。
- 断线、超时或记忆提交失败时不会自动重发；手动重试前会提示结果可能已经执行，避免误以为重试没有副作用。
- AI 回复下显示服务端统计的输入/输出 Token 与整轮耗时；若模型供应商未返回完整用量，会标记为部分统计或不显示缺失数据。

## 安全与数据

服务器接入码和账号 session token 存在 Android Keystore 支持的 `EncryptedSharedPreferences` 中，不保存登录密码。密码、接入码和 QQ 绑定码输入不进入界面保存状态；凭据文件也已排除云备份与设备迁移。

接入码通过 WebSocket HTTP Upgrade 的 `Authorization` 头发送，不写入 URL、聊天消息或 APK。客户端保留 TLS 证书校验；仅本机调试地址允许明文 WS。Markdown 使用 CommonMark + GFM 表格解析，在原生 Compose 文本组件中显示，不执行 HTML/JavaScript，不自动下载外部图片，链接仅允许 HTTP/HTTPS。

账号和记忆仍保存于插件服务端的独立数据库。Android 工程没有改变插件端账户库位置 `plugins/AI-Plugin/data/mobile_client_db/account.db`。

## 验证

在 `ano/` 下执行：

```bash
ANDROID_HOME="$HOME/Android/Sdk" ./gradlew :app:testDebugUnitTest :app:assembleDebug :app:lintDebug
```

JVM 测试包括地址与凭据边界、Markdown 解析、WebSocket 握手、管理员授权消息解析、旧连接回调隔离，以及对实际插件服务的注册/QQ 绑定/聊天/session 轮换/退出集成测试。集成测试需要 PATH 中有 Node.js，并先在仓库根目录安装插件依赖。测试使用系统临时目录中的账户库和记忆库、动态本机端口及模拟 AI 回复，不会访问生产账号或调用真实模型。

当前未连接 Android 设备，也没有安装可用模拟器；APK 已构建，实机安装、视觉显示、键盘和 HyperOS 后台行为仍待验证。

## 首版限制

- 插件端当前为非流式回复，等待 `chat.done` 后一次显示完整答复。
- 聊天页记录只保存在当前 App 进程内，尚无本地持久记录、历史分页或服务器历史浏览；服务端记忆仍会保存，不随 App 重启清空。
- 无断线后请求结果查询和自动重发；生成过程中断线会显示「结果未知」，需要用户确认后手动重试。
- 尚无设备会话列表、撤销其他设备、改密和找回密码界面。服务端已有会话管理与改密接口，找回密码还需要单独设计。
- 尚不支持语音、推送通知或后台常驻服务。用户图片发送依赖服务端 `server.hello.features.image_input: true`；如旧服务配置的帧上限较小，需将 `plugins/AI-Plugin/config/mobile_ws.yaml` 的 `max_message_bytes` 调整到所需值（默认建议 `104857600`）后重启。
