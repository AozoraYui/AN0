# AN0 移动客户端与服务端完整对接部署指南

本文档面向从零部署或迁移 **AN0 服务端** 与 **AN0 Android 客户端（`an0.assistant.a01`）** 的管理员，完整覆盖从 **域名与 Cloudflare DNS 配置、Let's Encrypt TLS 证书自动签发与续期、云崽 `mobile_ws.yaml` 服务端配置、Nginx HTTPS/WSS 反向代理、FRP 内网穿透与真实客户端 IP（PROXY Protocol v2）透传，到客户端首次连接、管理员提权与好友邀请分发** 的全部环节。

> 如需查阅底层 JSON 帧格式、字段 Schema 与错误码定义，请参阅 [移动客户端 WebSocket / 账户协议 v3](mobile-websocket.md)。

---

## 目录

1. [整体架构与网络拓扑](#1-整体架构与网络拓扑)
2. [对接前准备清单（需要哪些东西）](#2-对接前准备清单需要哪些东西)
3. [第一步：域名与 Cloudflare DNS 配置](#3-第一步域名与-cloudflare-dns-配置)
4. [第二步：申请受信任的 TLS 证书与自动续期（Cloudflare DNS-01）](#4-第二步申请受信任的-tls-证书与自动续期cloudflare-dns-01)
5. [第三步：配置 AN0 服务端 `mobile_ws.yaml`](#5-第三步配置-an0-服务端-mobile_wsyaml)
6. [第四步：配置 Nginx 反向代理（含直连与 FRP 穿透两种方案）](#6-第四步配置-nginx-反向代理含直连与-frp-穿透两种方案)
7. [第五步：防火墙、安全组与 SELinux 放行检查](#7-第五步防火墙安全组与-selinux-放行检查)
8. [第六步：上线前 `curl` 一键连通性自检](#8-第六步上线前-curl-一键连通性自检)
9. [第七步：移动客户端首次连接、管理员提权与邀请好友](#9-第七步移动客户端首次连接管理员提权与邀请好友)
10. [常见故障排查速查表](#10-常见故障排查速查表)

---

## 1. 整体架构与网络拓扑

在开始配置前，必须明确 AN0 协议 v3 的 **三条硬性安全边界**（也是为什么不能直接填 `ws://公网IP:8700` 连接的原因）：

1. **服务端仅监听回环地址**：插件内置的 WebSocket 服务固定绑定 `127.0.0.1`（如 `127.0.0.1:8700`），绝不直接暴露到公网网卡。
2. **移动端强制要求合法 `wss://` 加密**：AN0 Android 客户端仅允许对本机调试回环地址（`127.0.0.1` / `localhost` / `10.0.2.2`）使用明文 `ws://`；所有远程连接**强制要求 `wss://`**，且严格校验系统根证书信任链与证书域名（SNI），绝不绕过或忽略自签/过期/域名不匹配的证书。
3. **HTTP Upgrade 握手级鉴权**：客户端在建立 WebSocket 前必须在 HTTP 请求头携带 `Authorization: Bearer <43位接入凭据>`，未授权探测在进入业务层前即被 `401` 拦截。

根据你的云崽运行位置，常见有两种标准部署拓扑（下文均提供完整配置）：

### 拓扑 A：公网云服务器单机部署（云崽与 Nginx 在同一台公网服务器）

```text
AN0 Android 客户端
   │  wss://an0.example.com:8443/an0/mobile-client
   ▼
公网云服务器 Nginx（监听 0.0.0.0:8443，终结 TLS，注入真实客户端单 IP）
   │  http://127.0.0.1:8700/an0/mobile-client (WebSocket Upgrade)
   ▼
云崽 AN0 服务端 mobile_ws（仅监听 127.0.0.1:8700）
```

> **端口避坑**：单机部署时，Nginx 对外监听的公网端口（如 `8443` 或 `443`）**不能**与 `mobile_ws.yaml` 的内部回环端口（默认 `8700`）相同，否则 Nginx 监听 `0.0.0.0:8700` 会与 `127.0.0.1:8700` 发生端口占用冲突。若希望对外公网端口就是 `8700`，只需将 `mobile_ws.yaml` 的内部 `port` 改为 `18700`，Nginx 监听 `8700` 转发至 `127.0.0.1:18700` 即可。

### 拓扑 B：家用服务器 / 内网主机 + 公网云服务器 FRP 穿透（推荐内网自建方案）

当云崽运行在家用服务器 / NAS / 内网 Linux 主机（算力强、硬盘大，但无公网 IP 或无 80/443 端口），借助一台轻量公网云服务器运行 `frps` 进行 TCP 穿透：

```text
AN0 Android 客户端
   │  wss://an0.example.com:8700/an0/mobile-client（可选配直连 IP: 203.0.113.10）
   ▼
公网云服务器 frps（203.0.113.10，对外开放 TCP 8700 远程映射端口）
   │  FRP 隧道（透传 TLS 密文流 + PROXY Protocol v2 真实客户端 IP 头）
   ▼
内网主机 frpc ──▶ 内网主机 Nginx（127.0.0.1:8743，解析 PROXY Protocol + 终结 TLS）
                     │  http://127.0.0.1:8700/an0/mobile-client
                     ▼
                 内网主机 云崽 AN0 mobile_ws（127.0.0.1:8700，trust_proxy: true）
```

> **为什么推荐在“内网主机 Nginx”终结 TLS？**
> 证书私钥（`privkey.pem`）全程保存在你自己的内网机器上，无需上传到公网中转云服务器；经过公网 FRP 隧道的流量本身也是完整 TLS 加密密文；且开启 `PROXY Protocol v2` 后，内网服务端依然能精准识别每一台手机的真实公网 IP，限流与防爆破按人头独立隔离。

---

## 2. 对接前准备清单（需要哪些东西）

在动手配置前，请确认以下 7 项物料均已就绪：

| 序号 | 所需项目 | 具体要求与用途 | 是否必需 |
| --- | --- | --- | --- |
| 1 | **独立域名 / 子域名** | 例如 `an0.example.com`。用于申请受 Android 系统信任的公网 TLS 证书及客户端域名校验（纯 IP 无法签发常规免费受信任域名证书）。 | 必需 |
| 2 | **域名 DNS 托管平台** | 推荐 **Cloudflare**（或阿里云/DNSPod）。用于添加 `A` / `AAAA` 解析记录，并通过 DNS API 自动申请与续期证书（无需开放 80/443 端口）。 | 必需 |
| 3 | **公网可达入口与端口** | 一台具有公网 IP 的服务器（直接跑云崽，或跑 `frps` 穿透回内网主机），并在云厂商安全组与系统防火墙放行选定的 TCP 端口（如 `8700` 或 `8443`）。 | 必需 |
| 4 | **受信任的 TLS 证书** | 由 Let's Encrypt / ZeroSSL 等公认 CA 签发，需包含**完整证书链 `fullchain.pem`** 与**私钥 `privkey.pem`**（不可使用自签证书或不含中间链的单张 `cert.pem`）。 | 必需 |
| 5 | **Nginx 反向代理** | 需包含 `--with-http_ssl_module` 模块；若使用 FRP `PROXY Protocol` 或 Cloudflare CDN 还原真实 IP，还需包含 `--with-http_realip_module`（主流发行版官方包默认均已内置）。 | 必需 |
| 6 | **云崽与 AN0 服务端** | 已将 AN0 服务端安装于云崽 `plugins/AN0` 目录并正常运行（兼容旧目录名 `plugins/AI-Plugin`），且 `config/models_config.yaml` 中至少已配通一个对话模型组（如 `flash`）。 | 必需 |
| 7 | **AN0 Android 客户端** | 正式签名的 `AN0` APK（包名 `an0.assistant.a01`，建议 `v0.5.8+`，支持自定义窗口期邀请码与「从剪贴板获取」一键填表）。 | 必需 |

---

## 3. 第一步：域名与 Cloudflare DNS 配置

以下假定你的主域名 `example.com` 已接入 Cloudflare，准备将子域名 `an0.example.com` 用于移动客户端连接，公网入口服务器 IP 为 `203.0.113.10`。

### 3.1 添加 DNS 解析记录

1. 登录 [Cloudflare Dashboard](https://dash.cloudflare.com/)，点击进入你的域名 `example.com`。
2. 左侧菜单进入 **DNS** → **记录 (Records)** → 点击 **添加记录 (Add record)**：
   - **类型 (Type)**：`A`（若有公网 IPv6 可额外添加一条 `AAAA`）
   - **名称 (Name)**：`an0`（即完整域名 `an0.example.com`）
   - **IPv4 地址 (Content)**：`203.0.113.10`（单机部署填云崽服务器公网 IP；FRP 穿透方案填**运行 `frps` 的公网云服务器 IP**）
   - **代理状态 (Proxy status)**：**请务必根据下方 3.2 规则选择！**
   - **TTL**：自动 (Auto)

### 3.2 关键避坑：Cloudflare「小黄云（已代理）」与「灰色云朵（仅 DNS）」怎么选？

这是新手对接最容易踩坑连不上的地方：

#### 方案一（强烈推荐）：关闭小黄云，使用 **「仅 DNS / DNS Only（灰色云朵）」**
- **适用场景**：使用任意自定义端口（如 `8700`、`8743`、`9000` 等）、或使用 FRP TCP 隧道穿透、或追求最低延迟与大原图分块上传稳定性。
- **原因**：Cloudflare 免费/常规计划的橙色小黄云 CDN **只转发固定的几个 HTTPS 端口**（`443, 2053, 2083, 2087, 2096, 8443`）。**只要端口是 `8700` 等非列表端口且开启了小黄云，客户端请求会被 Cloudflare 边缘节点直接丢弃，表现为一直连接超时！**
- **配合客户端「直连 IP」食用更佳**：在国内移动网络下，有时新改的 DNS 记录会被当地运营商缓存或干扰。灰色云朵模式下，你可以在 AN0 客户端连接页同时填写：
  - `服务器地址`：`wss://an0.example.com:8700/an0/mobile-client`
  - `直连 IP（可选）`：`203.0.113.10`
  客户端会直接连接 `203.0.113.10:8700` 绕过 DNS 解析延迟，同时在 TLS 层依然发送 `SNI = an0.example.com` 并严格校验域名证书，既秒连又不牺牲任何安全性。

#### 方案二（可选）：开启小黄云 **「已代理 / Proxied（橙色云朵）」** 隐藏源站 IP
如果你确实需要通过 Cloudflare CDN 隐藏源站公网 IP，必须**同时满足以下 5 个条件**：
1. **端口限制**：对外端口**必须**选用 Cloudflare 支持的 HTTPS 端口之一：`443`、`2053`、`2083`、`2087`、`2096` 或 `8443`（不能用 `8700`）。
2. **SSL/TLS 加密模式**：在 Cloudflare 左侧 **SSL/TLS** → **概述** 中，将加密模式设为 **「完全（严格）/ Full (Strict)」**（切勿设为「灵活 / Flexible」，否则 Cloudflare 会用明文 HTTP 回源导致握手失败）。
3. **开启 WebSockets 转发**：在 Cloudflare 左侧 **网络 (Network)** 中，确认 **WebSockets** 开关处于开启状态。
4. **客户端不要填源站直连 IP**：开启小黄云后，客户端「直连 IP」栏请留空，让域名自然解析到 Cloudflare 节点。
5. **Nginx 真实 IP 收敛**：若服务端开启 `trust_proxy: true`，必须在 Nginx 中通过 `real_ip_header CF-Connecting-IP;` 将 Cloudflare 节点回源地址还原为**单个**客户端真实 IP（详见第 6.3 节），绝不能把带逗号的多级 `X-Forwarded-For` 链直接传给 AN0 服务端。

---

## 4. 第二步：申请受信任的 TLS 证书与自动续期（Cloudflare DNS-01）

无论是云服务器还是没有公网 80/443 端口的家用内网服务器，都强烈推荐使用 **Certbot + Cloudflare DNS-01 插件** 申请 Let's Encrypt 证书：全程通过 Cloudflare API 写入临时 TXT 记录完成域名所有权验证，**不需要开放公网 80 或 443 端口**，且支持每 60 天全自动续期。

> 以下操作在**运行 Nginx 的那台机器**上执行（拓扑 A 在公网服务器执行；拓扑 B 在**内网主机**执行）。

### 4.1 在 Cloudflare 创建最小权限 API 令牌（API Token）

> 安全提示：请创建仅限该域名 DNS 编辑权限的子令牌，**不要**使用权限过大的 Global API Key。

1. 点击 Cloudflare 右上角头像 → **我的个人资料 (My Profile)** → 左侧 **API 令牌 (API Tokens)** → **创建令牌 (Create Token)**。
2. 选择第一项模板 **「编辑区域 DNS (Edit zone DNS)」** → 点击 **使用模板**：
   - **权限 (Permissions)**：`区域 (Zone)` / `DNS` / `编辑 (Edit)`
   - **区域资源 (Zone Resources)**：`包括 (Include)` / `特定区域 (Specific zone)` / 选择你的主域名 `example.com`
3. 点击 **继续以显示摘要** → **创建令牌**，复制生成的令牌字符串（只显示一次）。

### 4.2 安装 Certbot 与 Cloudflare DNS 插件

- **Fedora / RHEL / Rocky / AlmaLinux**：
  ```bash
  sudo dnf install -y certbot python3-certbot-dns-cloudflare
  ```
- **Debian / Ubuntu**：
  ```bash
  sudo apt update
  sudo apt install -y certbot python3-certbot-dns-cloudflare
  ```

### 4.3 保存凭据文件并签发证书

1. 创建严格限制权限（目录 `700`、文件 `600`）的凭据文件：
   ```bash
   sudo mkdir -p /root/.config/an0
   sudo chmod 700 /root/.config/an0
   sudo tee /root/.config/an0/cloudflare.ini >/dev/null <<'INI'
   dns_cloudflare_api_token = 在此处替换为你的_Cloudflare_API_Token
   INI
   sudo chmod 600 /root/.config/an0/cloudflare.ini
   ```

2. 执行 DNS-01 验证签发证书：
   ```bash
   sudo certbot certonly \
     --dns-cloudflare \
     --dns-cloudflare-credentials /root/.config/an0/cloudflare.ini \
     --dns-cloudflare-propagation-seconds 60 \
     -d an0.example.com
   ```
   看到 `Successfully received certificate` 后，证书会保存在：
   - **完整证书链（Nginx 必须用这个！）**：`/etc/letsencrypt/live/an0.example.com/fullchain.pem`
   - **证书私钥**：`/etc/letsencrypt/live/an0.example.com/privkey.pem`

   > **重要提醒**：Android 系统校验证书链极其严格，Nginx 的 `ssl_certificate` **必须指向 `fullchain.pem`**。如果误指向了同目录下的 `cert.pem`（缺少 Let's Encrypt 中间证书），桌面浏览器可能自动补全中间链而看似正常，但 Android 客户端连接时一定会报错 `TLS 安全连接失败`！

### 4.4 配置证书自动续期后自动重载 Nginx

Certbot 安装后自带 `certbot-renew.timer`（或 cron）定时续期，但续期完成后需要通知 Nginx 重新加载磁盘上的新证书。创建一个专属 Deploy Hook：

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
```

（可选）测试自动续期演练是否正常：
```bash
sudo certbot renew --dry-run
```

### 4.5 附：域名不在 Cloudflare 时的其他证书申请方式

- **公网云服务器且 80 端口空闲（Certbot HTTP-01 验证）**：
  将域名 `A` 记录直接解析到该公网服务器 IP 后执行：
  ```bash
  sudo certbot certonly --standalone -d an0.example.com
  ```
- **阿里云 DNS / 腾讯云 DNSPod 等国内 DNS 平台（`acme.sh` DNS-01 验证）**：
  如果域名托管在国内 DNS 服务商且无公网 80/443 端口，可使用 `acme.sh` 通过对应 DNS API 自动签发并安装到固定目录（注意使用 `--fullchain-file` 导出完整证书链，并配置 `--reloadcmd "systemctl reload nginx"`）：
  ```bash
  curl https://get.acme.sh | sh -s email=admin@example.com
  # 以腾讯云 DNSPod 为例（阿里云为 export Ali_Key=... Ali_Secret=... 并用 --dns dns_ali）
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

## 5. 第三步：配置 AN0 服务端 `mobile_ws.yaml`

1. 若尚未启动过插件，先从模板复制生成配置文件并设置安全权限：
   ```bash
   cd /path/to/Yunzai/plugins/AN0
   cp -n config_template/mobile_ws.yaml config/mobile_ws.yaml
   chmod 600 config/mobile_ws.yaml
   ```

2. 编辑 `plugins/AN0/config/mobile_ws.yaml`，重点确认以下核心字段（完整 29 个字段的逐项说明可直接查看 `config_template/mobile_ws.yaml` 内的注释）：

   ```yaml
   # 启用移动客户端服务
   enabled: true

   # 本机回环监听端口（固定仅绑定 127.0.0.1）
   port: 8700

   # WebSocket 握手路径：
   # 1. 建议自定义为非默认路径（如 /an0/mobile-client）；
   # 2. 末尾不要带斜杠 /（客户端会自动规范化去除末尾斜杠）；
   # 3. 必须与下文 Nginx 的 location = ... 以及手机端填写的路径完全一致！
   path: /an0/mobile-client

   # 注册策略：
   # - 首次部署机主本人还没注册账号时，可先设为 open 注册完你自己的第 1 个账号，
   #   升级为管理员后直接在手机 App「设置 → 连接 → 邀请码管理」一键切为 invite_only；
   # - 日常运行强烈推荐 invite_only（仅凭管理员签发的限时邀请码注册）。
   registration_mode: invite_only
   registration_enabled: true

   # 同机 Nginx 反代已按第 6 节正确配置覆盖单值 X-Forwarded-For 与 X-Forwarded-Proto: https 后开启！
   trust_proxy: true

   # 默认对话模型组与允许客户端切换的模型组（对应组在 models_config.yaml 中须有可用模型）
   model_group: flash
   allowed_model_groups: [flash, pro, ultra]

   # 是否允许移动端使用三态绘图（关闭绘图 / 对话绘图 / 仅绘图）与绘图模型组切换
   draw_image_enabled: true

   # 连接数与未认证等待窗口（多人/多设备使用时避免过小触发 503 繁忙）
   max_connections: 24
   max_unauthenticated_connections: 8
   max_connections_per_ip: 12
   max_connections_per_account: 3
   auth_timeout_seconds: 180

   # 单轮请求超时（600 秒）与最大输出 Token（16384）
   request_timeout_seconds: 600
   max_tokens: 16384

   # 可选：客户端版本更新检查的公网 HTTPS 仓库 Releases 地址（支持 Gitea / Forgejo / GitHub）
   # 配置后客户端在「设置 → 连接 → 检测更新」原位内联展示新版本并支持一键下载覆盖安装（全程无弹窗）
   app_releases_url: https://gitea.example.com/owner/AN0-APP/releases
   # 可选：高速直连 HTTPS Releases 地址（如复用移动端 Nginx 端口只读反代 Gitea Releases，客户端优先使用、失败回退 app_releases_url）
   app_releases_direct_url: https://an0.example.com:8700/owner/AN0-APP/releases
   ```

3. **重启云崽并保存全局服务器接入码**：
   首次以 `enabled: true` 启动云崽时，服务端控制台（标准输出）会一次性打印一条 **43 位全局服务器接入码**：
   ```text
   [AI-Plugin] 移动端服务器接入码（首次生成，请保存；不要写入 APK）：
   xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
   ```
   - 请立即复制妥善保管（数据库中仅存 SHA-256 哈希，后续重启不会再次打印明文）。
   - 若日后遗忘或怀疑泄露，使用机器人主人 QQ 私聊机器人发送 `#an0移动端重置接入码`，即可在服务器控制台重新生成新码（旧码与所有旧连接立即作废）。

---

## 6. 第四步：配置 Nginx 反向代理（含直连与 FRP 穿透两种方案）

先在运行 Nginx 的机器上检查模块是否齐全：
```bash
/usr/sbin/nginx -V 2>&1 | tr ' ' '\n' | grep -E 'http_ssl_module|http_realip_module'
```
确认输出中包含 `--with-http_ssl_module`（若走场景 B 的 FRP 真实 IP 透传或 6.3 的 Cloudflare CDN，还须包含 `--with-http_realip_module`）。

---

### 6.1 场景 A：公网云服务器直连部署（无 FRP）

假设云崽 `mobile_ws` 在本机 `127.0.0.1:8700`，Nginx 对外监听公网 TCP `8443` 端口（再次提醒：同机部署时 Nginx 公网端口不要与 `127.0.0.1:8700` 重合；若想对外使用 `8700`，请把 `mobile_ws.yaml` 的 `port` 改为 `18700` 并把下方 `proxy_pass` 改为 `http://127.0.0.1:18700`）。

新建 `/etc/nginx/conf.d/an0-mobile.conf`：

```nginx
# AN0 移动客户端 WebSocket 反向代理（公网直连模式）
server {
    listen 8443 ssl;
    listen [::]:8443 ssl;
    server_name an0.example.com;

    # 务必使用 fullchain.pem（含中间证书链），切勿使用单张 cert.pem
    ssl_certificate /etc/letsencrypt/live/an0.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/an0.example.com/privkey.pem;
    ssl_protocols TLSv1.2 TLSv1.3;

    access_log /var/log/nginx/an0_access.log main;
    error_log /var/log/nginx/an0_error.log warn;

    # 精确匹配路径，须与 mobile_ws.yaml 的 path 完全一致（末尾不加 /）
    location = /an0/mobile-client {
        proxy_pass http://127.0.0.1:8700;
        proxy_http_version 1.1;

        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        # 透传协议 v3 握手必需的 Bearer 接入凭据
        proxy_set_header Authorization $http_authorization;

        # 关键安全项：用 $remote_addr 强制覆盖为单个真实 IP！
        # 绝不能写成 $proxy_add_x_forwarded_for，否则客户端伪造的请求头会形成多级 IP 链导致服务端 403 拒绝。
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto https;

        # 关闭缓冲并放宽读写超时（须大于 mobile_ws.yaml 的 request_timeout_seconds；若设为 0 不限总超时，建议调至 3600s 或更高）
        proxy_buffering off;
        proxy_read_timeout 660s;
        proxy_send_timeout 660s;
    }

    # 其余任何路径直接返回 404，减少公网暴露面
    location / {
        return 404;
    }
}
```

检验配置并重载 Nginx：
```bash
sudo /usr/sbin/nginx -t && sudo systemctl reload nginx
```
此时手机端填写的服务器地址即为：`wss://an0.example.com:8443/an0/mobile-client`（若 Nginx 监听的是标准 `443` 端口，则无需带端口号，直接填 `wss://an0.example.com/an0/mobile-client`）。

---

### 6.2 场景 B：内网主机 + 公网服务器 FRP 穿透（含 PROXY Protocol v2 真实 IP 透传）

如果你使用 FRP 将内网机器穿透到公网服务器，**默认纯 TCP 转发会让内网 Nginx 和云崽看到的所有连接 IP 全变成 `127.0.0.1`**——这会导致你和所有朋友共用同一个 IP 的连接数与限流配额（一人输错或重连过多就会牵连全服报“操作太频繁”或“服务器繁忙”）。

通过开启 **FRP `PROXY Protocol v2` + Nginx `real_ip`**，即可在不损失 TLS 私钥安全性的前提下，把每台手机的真实公网 IP 原封不动透传给云崽！

> **三步同步原则**：以下 `frpc.toml`、Nginx `proxy_protocol`、`mobile_ws.yaml` 三处配置需配套启用（因为开启 `proxy_protocol` 后，Nginx `8743` 端口只接受带 PROXY Protocol v2 协议头的连接）。

#### ① 公网云服务器 `frps.toml`
保持常规 `frps` 配置即可，无需特殊改动，但请确保**公网云服务器的系统防火墙与云厂商安全组已放行远程映射端口（如 TCP `8700`）**：
```toml
bindPort = 7000
# 其余 token / tls 等按你现有 frps 配置保持不变
```

#### ② 内网主机 `frpc.toml`（要求 `frp v0.52+`，推荐 `v0.60+`）
在你的 `frpc.toml` 末尾添加（或修改）`an0_mobile_client` 代理块，将公网 `remotePort = 8700` 转发到内网 Nginx 的 `127.0.0.1:8743`，并加上 `transport.proxyProtocolVersion = "v2"`：

```toml
[[proxies]]
name = "an0_mobile_client"
type = "tcp"
localIP = "127.0.0.1"
localPort = 8743
remotePort = 8700
transport.proxyProtocolVersion = "v2"
```

> **TOML 语法致命陷阱警示**：
> 必须写成点分属性 `transport.proxyProtocolVersion = "v2"` 紧跟在该 `[[proxies]]` 块内部！**千万不要**换行写成独立节头 `[transport]`，因为在 TOML 语法中 `[transport]` 代表顶层全局配置而非当前代理的子表，会导致 `frpc` 报错或断连！

#### ③ 内网主机 Nginx `/etc/nginx/conf.d/an0-mobile.conf`
Nginx 仅监听本机回环 `127.0.0.1:8743`（既不与云崽 `127.0.0.1:8700` 冲突，也不暴露到局域网），同时开启 `ssl` 与 `proxy_protocol`，并用 `real_ip_header proxy_protocol;` 把 `$remote_addr` 还原为手机真实公网 IP：

```nginx
# AN0 移动客户端 WebSocket 反向代理（FRP + PROXY Protocol v2 真实 IP 模式）
server {
    listen 127.0.0.1:8743 ssl proxy_protocol;
    server_name an0.example.com;

    # 信任本机 frpc 发来的 PROXY Protocol v2 头部，将 $remote_addr 还原为客户端真实公网 IP
    set_real_ip_from 127.0.0.1;
    real_ip_header proxy_protocol;

    # 务必使用 fullchain.pem（含中间证书链）
    ssl_certificate /etc/letsencrypt/live/an0.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/an0.example.com/privkey.pem;
    ssl_protocols TLSv1.2 TLSv1.3;

    access_log /var/log/nginx/an0_access.log main;
    error_log /var/log/nginx/an0_error.log warn;

    location = /an0/mobile-client {
        proxy_pass http://127.0.0.1:8700;
        proxy_http_version 1.1;

        proxy_set_header Host $host;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Authorization $http_authorization;

        # 此时 $remote_addr 已被 real_ip 模块替换为手机的真实公网 IP
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto https;

        proxy_buffering off;
        proxy_read_timeout 660s;
        proxy_send_timeout 660s;
    }

    location / {
        return 404;
    }
}
```

#### ④ 校验并热重载 Nginx 与 `frpc`
```bash
# 1. 校验并重载 Nginx
sudo /usr/sbin/nginx -t && sudo systemctl reload nginx

# 2. 校验并重载 frpc（若配置了 frpc webServer 热重载）或重启 frpc 服务
/usr/local/frp/frpc verify -c /usr/local/frp/frpc.toml
sudo systemctl restart frpc
```
确认 `mobile_ws.yaml` 中 `trust_proxy: true` 并重启云崽后，手机端填写的服务器地址即为：`wss://an0.example.com:8700/an0/mobile-client`（直连 IP 可选填公网 `frps` 服务器 IP `203.0.113.10`）。

---

### 6.3 补充：开启 Cloudflare 小黄云（CDN 代理）时的 Nginx 真实 IP 配置

如果你按第 3.2 节「方案二」开启了 Cloudflare 橙色小黄云（例如公网监听 `8443` 或 `443`），连入 Nginx 的 TCP 地址是 Cloudflare 边缘节点 IP。此时请在 6.1 的 `server { ... }` 块中加入 Cloudflare 官方回源网段信任配置，使 `$remote_addr` 还原为真实用户 IP：

```nginx
    # 信任 Cloudflare IPv4 回源网段（最新列表见 https://www.cloudflare.com/ips-v4）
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
    # 信任 Cloudflare IPv6 回源网段（最新列表见 https://www.cloudflare.com/ips-v6）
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

## 7. 第五步：防火墙、安全组与 SELinux 放行检查

很多时候配置完全正确却报连接超时或 `502 Bad Gateway`，是因为以下两处系统级拦截：

1. **公网服务器防火墙与云厂商安全组**：
   - 必须在阿里云 / 腾讯云 / AWS 等控制台的**安全组 / 防火墙**入方向放行对外端口（如 `TCP 8700` 或 `TCP 8443`）；
   - 同时检查服务器系统防火墙：
     ```bash
     # Fedora / RHEL (firewalld)
     sudo firewall-cmd --permanent --add-port=8700/tcp && sudo firewall-cmd --reload

     # Ubuntu / Debian (ufw)
     sudo ufw allow 8700/tcp
     ```
2. **Fedora / RHEL / CentOS 的 SELinux 网络连接限制（高频 502 元凶）**：
   - 在开启了 SELinux（`getenforce` 输出 `Enforcing`）的系统上，SELinux 默认禁止 Nginx 进程向本机 `8700` 等自定义端口发起反向代理连接，导致客户端收到 `502 Bad Gateway` 且 `/var/log/nginx/an0_error.log` 出现 `(13: Permission denied) while connecting to upstream`。
   - 执行以下命令永久允许 Nginx 发起网络连接即可解决：
     ```bash
     sudo setsebool -P httpd_can_network_connect 1
     ```

---

## 8. 第六步：上线前 `curl` 一键连通性自检

在拿起手机测试前，可以在任意电脑终端执行下面这条**不带接入码**的 WebSocket 握手探测命令，一次性检验 **DNS/直连 IP → 防火墙 → FRP → TLS 证书链 → Nginx 路径转发 → `trust_proxy` 真实 IP 校验** 全链路是否通畅：

```bash
curl -i --resolve an0.example.com:8700:203.0.113.10 \
  https://an0.example.com:8700/an0/mobile-client \
  -H "Connection: Upgrade" \
  -H "Upgrade: websocket" \
  -H "Sec-WebSocket-Version: 13" \
  -H "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ=="
```

### 如何判读自检结果？

- **预期成功输出（全链路 100% 正常）**：
  ```http
  HTTP/1.1 401 Unauthorized
  Server: nginx/...
  Cache-Control: no-store
  WWW-Authenticate: Bearer realm="AN0 Mobile"
  X-AN0-Reject-Reason: server_access_denied
  ```
  看到来自 `AN0 Mobile` 的 `401` 和 `X-AN0-Reject-Reason: server_access_denied`，说明 TLS 证书合法、路径完全匹配、Upgrade 头与 `trust_proxy` 真实 IP 全部校验通过！（返回 401 仅仅因为这条测试命令没有携带 Bearer 接入码）。
- 此时再看一眼 Nginx 访问日志与 AN0 插件日志：
  ```bash
  tail -n 5 /var/log/nginx/an0_access.log
  ```
  Nginx 日志第一列应当显示你当前测试机器的**真实公网 IP**（而非 `127.0.0.1`）；同时云崽控制台与 `plugins/AN0/logs/an0.YYYY-MM-DD.log` 中的安全事件、登录/注册成功及每条移动端消息日志（`[mobile <真实IP> #<追踪短码>]`）也会同步显示该真实来源 IP（可在插件目录执行 `npm run log -- --mobile -f` 实时着色查看）。

---

## 9. 第七步：移动客户端首次连接、管理员提权与邀请好友

### 9.1 机主首次连接与注册账号

1. 在手机上安装并打开 **AN0** 客户端（`an0.assistant.a01`）。
2. 在「连接你的 AI」页面填写：
   - **服务器地址**：`wss://an0.example.com:8700/an0/mobile-client`（**必须包含完整路径**，客户端不会自动拼接默认路径）
   - **直连 IP（可选）**：`203.0.113.10`（未开 Cloudflare 小黄云时可填，彻底绕过运营商 DNS 缓存/污染）
   - **服务器接入码**：粘贴第 5 步云崽控制台输出的 **43 位全局服务器接入码**
3. 点击 **「连接服务器」**：
   - 若服务端当前为 `open` 模式，点击底部切换至注册，填写用户名（`3–32` 位字母、数字或 `._-`）与两遍密码（`10–128` 位字符）即可创建账号并自动登录；
   - 若服务端初始设为 `invite_only` 且尚无管理员账号，可临时将 `mobile_ws.yaml` 的 `registration_mode` 改为 `open` 重启注册完你的首个账号，紧接着按下方 9.2 提权为管理员后，直接在手机 App 内一键切回「仅邀请码」。

### 9.2 将自己的移动账号提权为「移动端管理员」

为了严防越权，移动端管理员身份采用 **「客户端发起 + 服务端物理控制台一次性授权码确认」** 机制：

1. 登录账号后，点击右上角进入 **「设置」**。
2. 向下滑到「连接」分组，**连续点击「AN0 客户端版本」16 次**，即可唤出隐藏的 **「管理员授权」** 卡片。
3. 点击 **「申请管理员身份」**，此时运行云崽的服务器控制台会输出一条 5 分钟有效的一次性 12 位授权码：
   ```text
   [AI-Plugin] 移动端管理员授权码（账号 xxxxxxxx-xxxx-...，5 分钟有效，一次性）：
   AbCdEfGh1234
   ```
4. 将这 12 位授权码填入手机端点击确认，服务端会自动将该账号的稳定 UUID 原子写入 `config/mobile_ws.yaml` 的 `admin_account_ids`，你的账号立即获得管理员工具权限、底部三级访问权限切换胶囊（`自动 / 询问 / 完全权限`）以及「邀请码管理」入口。

### 9.3 绑定 QQ 共享个人记忆（支持邀请预绑定 & QQ 一句话自助绑定）

如果你或朋友希望在手机 AN0 上无缝延续以前在 QQ 里和 AI 聊过的历史对话、摘要与个人档案，提供三种方式（无需查看服务器控制台）：
- **方式一：签发邀请码时预绑定 QQ（新朋友零操作，最省心）**：管理员在「邀请码管理」生成邀请码时填入朋友的 QQ 号，朋友注册成功瞬间即自动完成绑定并同步显示历史记录。
- **方式二：本人 QQ 发一句话自助验证（已注册账号推荐）**：在手机 AN0「设置 → 绑定 QQ 记忆」输入自己的 QQ 号点「生成 QQ 验证指令」，复制生成的 `#an0绑定 <用户名> <验证码>`，用本人 QQ 在机器人私聊或所在群聊发送出去，手机端即通过 WebSocket 实时自动完成绑定。
- **方式三：控制台一次性绑定码（备用）**：主人发送 `#an0移动端绑定码 <QQ号>`，从服务器控制台复制 5 分钟一次性绑定码填入客户端备用入口。

### 9.4 邀请好友注册（无需暴露主接入码 +「从剪贴板获取」一键填表）

向小伙伴开放使用时，**千万不要把你的 43 位全局服务器接入码发给他人**，请使用内置的限时邀请机制：

1. **管理员签发邀请**：
   - 打开 AN0「设置 → 连接 → **邀请码管理**」；
   - 将顶部「注册策略」切换为 **「仅邀请码」**（实时同步持久化到服务端）；
   - 选择 **生效窗口期**（支持 `5 分钟` / `30 分钟` / `1 小时` / `24 小时` / `7 天`，或点击 `自定义` 输入 `1–10080` 分钟）与 **可用次数**（`1 / 3 / 5 / 10 次`），可选填备注，点击生成；
   - 点击生成结果卡片上的 **「复制完整邀请信息」**，将整段文字与 APK 发给朋友。
2. **受邀好友一键接入**：
   - 朋友复制整段邀请信息后打开 AN0，在首页直接点击 **「从剪贴板获取」**；
   - 客户端会自动提取并填好 `服务器地址`、`直连 IP` 与 `临时接入码`，同时暂存 `注册邀请码`；
   - 点击 **「连接服务器」**，握手通过后自动进入注册页并预填好邀请码，朋友只需填好用户名和两遍 10 位以上密码点「注册并登录」即可；
   - 注册成功瞬间，服务端会自动为该好友签发一枚**仅绑定其个人账号的长期专属接入凭据（`client_access_code`）**静默替换掉本地临时接入码——后续该好友重连、换密码或正常登录都无需再找你要接入码，也无法用这枚凭据注册小号或登录他人账号。

---

## 10. 常见故障排查速查表

| 现象 / 客户端提示 | 常见 HTTP 状态码 / 错误码 | 精确根因 | 解决方法 |
| --- | --- | --- | --- |
| 一直转圈后提示 **「连接失败，请检查服务器地址、网络和 TLS 证书」** | 无 HTTP 响应（TCP 超时或拒绝） | 1. Cloudflare 开了橙色小黄云但端口用了 `8700` 等非支持端口；<br>2. 云服务器安全组或系统防火墙未放行端口；<br>3. `frpc` / Nginx 未启动；<br>4. 运营商 DNS 尚未刷新。 | 1. 非 `443/8443` 等标准端口务必把 Cloudflare 设为**灰色云朵（仅 DNS）**；<br>2. 检查安全组、`firewalld`/`ufw`、`systemctl status nginx frpc`；<br>3. 在连接页填上公网入口「直连 IP」。 |
| **「TLS 安全连接失败，请检查服务器证书配置」** | TLS 握手失败（`SSLHandshakeException`） | 1. Nginx `ssl_certificate` 误用了 `cert.pem` 导致缺少中间证书链；<br>2. 使用了自签证书或证书已过期；<br>3. `frpc` 开了 `proxyProtocolVersion = "v2"` 但 Nginx `listen` 漏写了 `proxy_protocol`。 | 1. 确保 Nginx `ssl_certificate` 指向 **`fullchain.pem`** 并 `reload nginx`；<br>2. 检查 Nginx `listen` 与 `frpc.toml` 的 PROXY Protocol 配置是否成对开启。 |
| **「服务器证书与地址中的域名不匹配」** | TLS 主机名校验失败（`SSLPeerUnverifiedException`） | 在 `wss://` 服务器地址里直接写了公网 IP，或访问的域名不在证书包含的域名（SAN）列表内。 | `服务器地址` 栏必须填写证书对应的域名（如 `wss://an0.example.com:8700/an0/mobile-client`），把 IP 填在下方 `直连 IP` 栏。 |
| **HTTP 502 Bad Gateway**（连接失败） | `502` | 1. 云崽未启动或 `mobile_ws.yaml` 中 `enabled: false`；<br>2. `proxy_pass` 端口与 `mobile_ws.yaml` 的 `port` 不一致；<br>3. Fedora/RHEL 开启了 SELinux 阻止 Nginx 连本机端口；<br>4. Nginx 写了 `proxy_protocol` 但 `frpc` 没开 `proxyProtocolVersion = "v2"`（错误日志见 `broken header while reading PROXY protocol`）。 | 1. 确认云崽控制台打印了 `移动端账户服务已启动`；<br>2. 执行 `sudo setsebool -P httpd_can_network_connect 1`；<br>3. 查看 `/var/log/nginx/an0_error.log` 定位具体报错行。 |
| **「服务器拒绝了连接，请检查代理和访问配置」** | `403`（`invalid_endpoint` 或 `invalid_proxy`） | 1. `invalid_endpoint`：客户端 URL 路径、Nginx `location`、`mobile_ws.yaml` 的 `path` 三者不一致（如末尾多了 `/`）；<br>2. `invalid_proxy`：开启了 `trust_proxy: true`，但 Nginx 漏设 `X-Forwarded-Proto https` 或误用了 `$proxy_add_x_forwarded_for` 传了多 IP 链。 | 1. 核对三处路径完全一致且末尾不带 `/`；<br>2. 确保 Nginx 固定写 `proxy_set_header X-Forwarded-For $remote_addr;` 与 `proxy_set_header X-Forwarded-Proto https;`。 |
| **「服务器接入码无效，请填写控制台中的新码」** | `401`（`server_access_denied`） | 1. 接入码填错，或临时接入码已超过生效窗口期 / 用满可用次数 / 被管理员撤销；<br>2. 服务端处于 `closed` 关闭注册状态时尝试用临时接入码握手；<br>3. 主人执行过 `#an0移动端重置接入码` 使旧码与旧个人凭据失效。 | 1. 管理员重新签发一张有效窗口期更长（如 30 分钟或 24 小时）的邀请码，朋友点「从剪贴板获取」重连；<br>2. 若重置过全局接入码，需使用新码重新连接。 |
| **「操作太频繁，请稍后再连接」** 或 **「服务器繁忙 / 当前服务器连接数已达上限」** | `429` / `503` / `rate_limited` / `connection_limit` | 走 FRP 或多层反代时未打通真实客户端 IP，导致所有人共用 `127.0.0.1` 挤占同一 IP 的连接数上限（`max_connections_per_ip`）或限流桶。 | 按第 6.2 节打通 `frpc` `PROXY Protocol v2` + Nginx `real_ip` + `trust_proxy: true`，并适当调大 `max_connections`、`max_unauthenticated_connections`、`max_connections_per_ip`。 |
| 思考复杂问题或 AI 绘图约 60 秒时连接突然断开 | WebSocket 异常关闭 | Nginx 未配置长超时，触发了默认的 `proxy_read_timeout 60s` 自动掐断空闲连接。 | 在 Nginx 对应 `location` 中显式配置 `proxy_read_timeout 660s;` 与 `proxy_send_timeout 660s;` 并重载 Nginx。 |
