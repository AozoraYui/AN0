# AN0 独立 Rust 后端迁移与灰度切换 SOP

本文档适用于将线上 **TRSS-Yunzai + Node.js AN0 插件 + Redis + `vector_server.py`** 平滑切换至独立 Rust 后端 **`an0-server`**（含可选独立渠道守护进程 `an0-plugin-napcat` / `an0-plugin-qq-official`）。

---

## 1. 淘汰与保留组件清单

- **可正式停用淘汰**：
  - TRSS-Yunzai 进程（如 `tmux noa`）
  - Node.js 运行时与 `node_modules/`
  - Redis（所有限流、幂等投递、加群请求、入群记录与外号映射均已迁移至 SQLite + `moka`）
  - `scripts/vector_server.py`（Python venv / PyTorch / ChromaDB 均已被 `an0-vector` 替代）
- **保持原样无需改动**：
  - Cloudflare DNS（灰色云朵仅 DNS）
  - 公网 `frps` / 内网 `frpc`（PROXY Protocol v2）
  - 本机 Nginx（`127.0.0.1:8743` TLS 终结与 Gitea Releases 反代）
  - Android 客户端 `AN0-APP v0.8.14+`（WS v3/v4 渐进兼容，零改动直连）

---

## 2. 构建发布产物

```bash
cargo build --release --bins
ls -lh target/release/an0-server \
       target/release/an0-plugin-napcat \
       target/release/an0-plugin-qq-official
```

安装至目标目录（以 `/opt/an0` 为例）：

```bash
sudo mkdir -p /opt/an0/{bin,config,config_template,data,logs,skills,workspace}
sudo install -m 0755 target/release/an0-server /opt/an0/bin/
sudo install -m 0755 target/release/an0-plugin-napcat /opt/an0/bin/
sudo install -m 0755 target/release/an0-plugin-qq-official /opt/an0/bin/
sudo cp -a config_template/. /opt/an0/config_template/
sudo cp -a skills/. /opt/an0/skills/
sudo cp -a data/qq_face_map.json /opt/an0/data/
```

---

## 3. 阶段一：只读副本影子端口冒烟（零影响线上）

在停止旧云崽之前，先拷贝一份配置与数据库副本到临时目录，在独立端口 `127.0.0.1:8702` 启动 `an0-server` 验证：

```bash
mkdir -p /tmp/an0-shadow/{config,data,logs}
cp -a /path/to/old-AN0/config/*.yaml /tmp/an0-shadow/config/
cp -a /path/to/old-AN0/data/database /tmp/an0-shadow/data/
cp -a /path/to/old-AN0/data/mobile_client_db /tmp/an0-shadow/data/
cp -a /path/to/old-AN0/data/mobile_client /tmp/an0-shadow/data/

# 将副本 mobile_ws.yaml 中 port 临时改为 8702，并确保 channels.yaml 中插件 enabled=false
sed -i 's/^port:.*/port: 8702/' /tmp/an0-shadow/config/mobile_ws.yaml

AN0_CONFIG_DIR=/tmp/an0-shadow/config \
AN0_CONFIG_TEMPLATE_DIR=/opt/an0/config_template \
AN0_DATA_DIR=/tmp/an0-shadow/data \
AN0_LOG_DIR=/tmp/an0-shadow/logs \
AN0_SKILLS_DIR=/opt/an0/skills \
  /opt/an0/bin/an0-server
```

验证健康检查接口：

```bash
curl -fsS http://127.0.0.1:8702/healthz
curl -fsS http://127.0.0.1:8702/readyz
```

确认启动日志无报错后按 `Ctrl+C` 停止并删除 `/tmp/an0-shadow`。

---

## 4. 阶段二：正式备份与生产切换

1. **停止旧 TRSS-Yunzai 与 Python 向量服务**（发送 `SIGTERM` 等待 SQLite WAL flush 完成）：
   ```bash
   # 根据实际进程管理方式停止 TRSS-Yunzai 与 vector_server.py
   ```
2. **冷备份生产双库与配置（务必保留）**：
   ```bash
   TS=$(date +%Y%m%d-%H%M%S)
   mkdir -p "/opt/an0/backups/$TS"
   cp -a /path/to/old-AN0/data/database "/opt/an0/backups/$TS/"
   cp -a /path/to/old-AN0/data/mobile_client_db "/opt/an0/backups/$TS/"
   cp -a /path/to/old-AN0/config "/opt/an0/backups/$TS/"
   ```
3. **迁移配置与数据至 `/opt/an0` 并收紧权限**：
   ```bash
   cp -a /path/to/old-AN0/config/* /opt/an0/config/
   cp -a /path/to/old-AN0/data/* /opt/an0/data/
   cp -n /opt/an0/config_template/channels.yaml /opt/an0/config/channels.yaml
   chmod 600 /opt/an0/config/*.yaml
   chmod 700 /opt/an0/logs /opt/an0/data/mobile_client_db
   ```
4. **按需配置 `channels.yaml` / `plugins/` 与 `models_config.yaml` 向量双模**（全新安装与 Nginx/Cloudflare 详解请参阅 [docs/deployment.md](../docs/deployment.md)）：
   - `config/models_config.yaml` 中确认 `vector_memory.embedding.provider` 为 `local_onnx` 或 `remote_api`；
   - 按需启用外部渠道插件（详见 [docs/channel-plugins.md](../docs/channel-plugins.md)）：
     - **托管本地插件（推荐）**：将 `plugins/qq-napcat/config.yaml` 或 `plugins/qq-official/config.yaml` 中的 `enabled` 设为 `true`，`an0-server` 会自动启动内部网关并托管插件子进程；
     - **外部双向适配器（如 `AN0-Yunzai-Adapter`）**：在 `config/channels.yaml` 中将 `gateway.enabled` 设为 `true` 并配置 `auth_token`。
5. **安装并启动 systemd 单元**：
   ```bash
   sudo cp deploy/systemd/an0-server.service /etc/systemd/system/
   sudo cp deploy/systemd/an0-plugin-napcat.service /etc/systemd/system/      # 可选
   sudo cp deploy/systemd/an0-plugin-qq-official.service /etc/systemd/system/ # 可选
   sudo cp deploy/systemd/an0.env.example /etc/an0/an0.env && sudo chmod 600 /etc/an0/an0.env
   sudo systemctl daemon-reload
   sudo systemctl enable --now an0-server.service
   # 如需独立 QQ 守护进程：
   # sudo systemctl enable --now an0-plugin-napcat.service
   ```

---

## 5. 上线验收检查清单

```bash
# 1. 服务状态与健康探针
systemctl status an0-server.service --no-pager
curl -fsS http://127.0.0.1:8700/healthz
curl -fsS http://127.0.0.1:8700/readyz

# 2. 查看结构化脱敏日志
/opt/an0/bin/an0-server log --tail 50
/opt/an0/bin/an0-server log --source mobile_client --level warn --tail 30
```

- [ ] `AN0-APP v0.8.14` 无需重登直接恢复原会话，历史同步哈希零重拉；
- [ ] 普通对话、多图上传、仅绘图与预设、管理员交互审批正常；
- [ ] （如启用）NapCat 反向 WS 已连接，`#an0帮助` 与跨端记忆共享正常；
- [ ] 连续观察 24 小时无异常后，正式停用并卸载旧 `redis` / `vector_server.py` / TRSS-Yunzai。

---

## 6. 一键回滚预案

如遇意外需立即切回旧版云崽：

```bash
sudo systemctl stop an0-plugin-napcat.service an0-plugin-qq-official.service an0-server.service 2>/dev/null || true
# 核对备份目录 /opt/an0/backups/<TS> 后重启原 TRSS-Yunzai
```
