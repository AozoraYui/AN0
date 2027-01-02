#!/usr/bin/env sh
# AN0 cross-distro installer / upgrader (POSIX sh)
# Installs `an0` CLI and compiled binaries into BIN_DIR (default /usr/local/bin),
# adapts automatically to SELinux (Fedora/RHEL) and systemd (Debian/Ubuntu/Arch/Fedora),
# and safely rolls back the previous binary if a systemd restart fails healthcheck.
set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)"
DEFAULT_ROOT="$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd -P)"

AN0_ROOT="${AN0_ROOT:-$DEFAULT_ROOT}"
BIN_DIR="/usr/local/bin"
DO_BUILD=0
BINS_MODE="server"
INSTALL_SYSTEMD=0
FORCE_SYSTEMD=0
SYSTEMD_PLUGINS=""
DO_RESTART="auto"
SERVICE_NAME="${AN0_SERVICE:-an0-server.service}"
SERVICE_USER=""
SERVICE_GROUP=""

log_info() {
    printf '[an0-install] %s\n' "$*"
}

log_warn() {
    printf '[an0-install] WARN: %s\n' "$*" >&2
}

log_err() {
    printf '[an0-install] ERROR: %s\n' "$*" >&2
}

print_usage() {
    cat <<'EOF'
AN0 跨发行版安装与升级脚本

用法:
  sh deploy/install.sh [选项]

选项:
  --root <dir>         指定 AN0 仓库/运行根目录（默认自动定位当前仓库根）
  --bin-dir <dir>      二进制与 an0 命令安装目录（默认 /usr/local/bin）
  --build              安装前执行 cargo build --release
  --bins <server|all>  server=仅 an0-server（默认）；all=含 NapCat/QQ官方插件二进制
  --systemd            若系统使用 systemd 且尚未安装 unit，则生成并启用 an0-server.service
  --systemd-plugin <p> 为独立 QQ 插件生成 systemd unit（napcat | qq-official，可重复指定）
  --force-systemd      配合 --systemd / --systemd-plugin 使用，强制覆盖已有 unit 文件
  --user <name>        生成 systemd unit 时指定运行用户（默认当前用户）
  --group <name>       生成 systemd unit 时指定运行用户组（默认当前用户主组）
  --restart            安装后重启 an0-server.service 并探活 /healthz（失败自动回滚）
  --no-restart         安装后不重启 systemd 服务
  -h, --help           显示本帮助
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --root)
            [ "$#" -ge 2 ] || { log_err "--root 缺少参数"; exit 1; }
            AN0_ROOT="$2"
            shift
            ;;
        --bin-dir)
            [ "$#" -ge 2 ] || { log_err "--bin-dir 缺少参数"; exit 1; }
            BIN_DIR="$2"
            shift
            ;;
        --build) DO_BUILD=1 ;;
        --bins)
            [ "$#" -ge 2 ] || { log_err "--bins 缺少参数"; exit 1; }
            BINS_MODE="$2"
            shift
            ;;
        --systemd) INSTALL_SYSTEMD=1 ;;
        --systemd-plugin)
            [ "$#" -ge 2 ] || { log_err "--systemd-plugin 缺少参数"; exit 1; }
            case "$2" in
                napcat|qq-official) SYSTEMD_PLUGINS="$SYSTEMD_PLUGINS $2" ;;
                *) log_err "--systemd-plugin 仅支持 napcat 或 qq-official，收到: $2"; exit 1 ;;
            esac
            shift
            ;;
        --force-systemd)
            INSTALL_SYSTEMD=1
            FORCE_SYSTEMD=1
            ;;
        --user)
            [ "$#" -ge 2 ] || { log_err "--user 缺少参数"; exit 1; }
            SERVICE_USER="$2"
            shift
            ;;
        --group)
            [ "$#" -ge 2 ] || { log_err "--group 缺少参数"; exit 1; }
            SERVICE_GROUP="$2"
            shift
            ;;
        --restart) DO_RESTART="yes" ;;
        --no-restart) DO_RESTART="no" ;;
        -h|--help)
            print_usage
            exit 0
            ;;
        *)
            log_err "未知参数: $1"
            print_usage >&2
            exit 1
            ;;
    esac
    shift
done

case "$BINS_MODE" in
    server|all) ;;
    *)
        log_err "--bins 仅支持 server 或 all，收到: $BINS_MODE"
        exit 1
        ;;
esac

AN0_ROOT="$(CDPATH= cd -- "$AN0_ROOT" && pwd -P)"

run_priv() {
    if [ "$(id -u)" -eq 0 ]; then
        "$@"
    elif command -v sudo >/dev/null 2>&1; then
        sudo "$@"
    else
        log_err "需要 root 权限执行: $*（请使用 root 或安装 sudo）"
        exit 1
    fi
}

dir_is_writable() {
    _check="$1"
    while [ -n "$_check" ] && [ "$_check" != "/" ] && [ ! -e "$_check" ]; do
        _check="$(dirname -- "$_check")"
    done
    [ -w "${_check:-/}" ]
}

run_for_dir() {
    _target_dir="$1"
    shift
    if [ "$(id -u)" -eq 0 ] || dir_is_writable "$_target_dir"; then
        "$@"
    else
        run_priv "$@"
    fi
}

maybe_restorecon() {
    _path="$1"
    if command -v restorecon >/dev/null 2>&1; then
        if command -v selinuxenabled >/dev/null 2>&1; then
            if selinuxenabled 2>/dev/null; then
                run_for_dir "$(dirname -- "$_path")" restorecon -v "$_path" >/dev/null 2>&1 || true
            fi
        else
            run_for_dir "$(dirname -- "$_path")" restorecon -v "$_path" >/dev/null 2>&1 || true
        fi
    fi
}

atomic_install_exec() {
    _src="$1"
    _dest="$2"
    _dest_dir="$(dirname -- "$_dest")"
    _stage="${_dest}.new.$$"
    run_for_dir "$_dest_dir" cp "$_src" "$_stage"
    run_for_dir "$_dest_dir" chmod 0755 "$_stage"
    run_for_dir "$_dest_dir" mv -f "$_stage" "$_dest"
    maybe_restorecon "$_dest"
}

has_systemd_runtime() {
    [ -d /run/systemd/system ] && command -v systemctl >/dev/null 2>&1
}

has_systemd_service() {
    has_systemd_runtime && systemctl cat "$SERVICE_NAME" >/dev/null 2>&1
}

resolve_health_url() {
    _ws_cfg="$AN0_ROOT/config/mobile_ws.yaml"
    _host="127.0.0.1"
    _port="8700"
    if [ -r "$_ws_cfg" ]; then
        _h="$(awk '
            /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
            /^host[[:space:]]*:/ {
                sub(/^host[[:space:]]*:[[:space:]]*/, "")
                sub(/[[:space:]]*#.*$/, "")
                gsub(/^["\047]|["\047]$|[[:space:]]/, "")
                if (length($0) > 0) { print $0; exit }
            }
        ' "$_ws_cfg" 2>/dev/null || true)"
        _p="$(awk '
            /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
            /^port[[:space:]]*:/ {
                sub(/^port[[:space:]]*:[[:space:]]*/, "")
                sub(/[[:space:]]*#.*$/, "")
                gsub(/^["\047]|["\047]$|[[:space:]]/, "")
                if ($0 ~ /^[0-9]+$/) { print $0; exit }
            }
        ' "$_ws_cfg" 2>/dev/null || true)"
        [ -n "$_h" ] && _host="$_h"
        [ -n "$_p" ] && _port="$_p"
    fi
    case "$_host" in
        0.0.0.0|"::"|"[::]"|"*") _host="127.0.0.1" ;;
    esac
    printf 'http://%s:%s/healthz\n' "$_host" "$_port"
}

http_probe() {
    _url="$1"
    if command -v curl >/dev/null 2>&1; then
        curl -fsS --max-time 3 "$_url" 2>/dev/null
    elif command -v wget >/dev/null 2>&1; then
        wget -qO- -T 3 "$_url" 2>/dev/null
    else
        return 127
    fi
}

wait_health() {
    _url="$1"
    _i=0
    while [ "$_i" -lt 15 ]; do
        if _out="$(http_probe "$_url")"; then
            printf '%s\n' "$_out"
            return 0
        else
            _rc=$?
            [ "$_rc" -eq 127 ] && return 127
        fi
        sleep 1
        _i=$((_i + 1))
    done
    return 1
}

if [ "$DO_BUILD" -eq 1 ]; then
    if ! command -v cargo >/dev/null 2>&1; then
        log_err "未检测到 cargo，请先安装 Rust 1.91+ 工具链"
        exit 1
    fi
    log_info "开始编译 release 版本 (mode=$BINS_MODE, root=$AN0_ROOT) ..."
    if [ "$BINS_MODE" = "all" ]; then
        (cd "$AN0_ROOT" && cargo build --release --workspace --bin an0-server --bin an0-plugin-napcat --bin an0-plugin-qq-official)
    else
        (cd "$AN0_ROOT" && cargo build --release --bin an0-server)
    fi
fi

run_for_dir "$BIN_DIR" mkdir -p "$BIN_DIR"

# Install `an0` CLI launcher.
CLI_SRC="$AN0_ROOT/deploy/bin/an0"
if [ ! -f "$CLI_SRC" ]; then
    log_err "未找到快捷命令脚本: $CLI_SRC"
    exit 1
fi
atomic_install_exec "$CLI_SRC" "$BIN_DIR/an0"
log_info "已安装快捷命令: $BIN_DIR/an0"

# Best-effort shell completion installation (never fails on minimal distros).
if [ "$(id -u)" -eq 0 ] && command -v zsh >/dev/null 2>&1; then
    _zsh_comp_dir="/usr/local/share/zsh/site-functions"
    if mkdir -p "$_zsh_comp_dir" 2>/dev/null; then
        if "$BIN_DIR/an0" completion zsh >"$_zsh_comp_dir/_an0.new.$$" 2>/dev/null; then
            chmod 0644 "$_zsh_comp_dir/_an0.new.$$"
            mv -f "$_zsh_comp_dir/_an0.new.$$" "$_zsh_comp_dir/_an0"
            maybe_restorecon "$_zsh_comp_dir/_an0"
            log_info "已安装 zsh 自动补全: $_zsh_comp_dir/_an0"
        else
            rm -f "$_zsh_comp_dir/_an0.new.$$"
        fi
    fi
fi
if [ "$(id -u)" -eq 0 ] && [ -d "/etc/bash_completion.d" ]; then
    if "$BIN_DIR/an0" completion bash >"/etc/bash_completion.d/an0.new.$$" 2>/dev/null; then
        chmod 0644 "/etc/bash_completion.d/an0.new.$$"
        mv -f "/etc/bash_completion.d/an0.new.$$" "/etc/bash_completion.d/an0"
        maybe_restorecon "/etc/bash_completion.d/an0"
        log_info "已安装 bash 自动补全: /etc/bash_completion.d/an0"
    else
        rm -f "/etc/bash_completion.d/an0.new.$$"
    fi
fi

# Install compiled Rust binaries if available.
SERVER_SRC="$AN0_ROOT/target/release/an0-server"
SERVER_BACKUP=""
SERVER_INSTALLED=0

if [ -x "$SERVER_SRC" ]; then
    if [ -x "$BIN_DIR/an0-server" ]; then
        SERVER_BACKUP="$BIN_DIR/an0-server.prev"
        run_for_dir "$BIN_DIR" cp -p "$BIN_DIR/an0-server" "$SERVER_BACKUP"
    fi
    atomic_install_exec "$SERVER_SRC" "$BIN_DIR/an0-server"
    SERVER_INSTALLED=1
    log_info "已安装服务端二进制: $BIN_DIR/an0-server"
else
    log_warn "未发现 $SERVER_SRC，跳过二进制安装（如需同时编译请加 --build）"
fi

if [ "$BINS_MODE" = "all" ]; then
    for _plugin_bin in an0-plugin-napcat an0-plugin-qq-official; do
        _src="$AN0_ROOT/target/release/$_plugin_bin"
        if [ -x "$_src" ]; then
            atomic_install_exec "$_src" "$BIN_DIR/$_plugin_bin"
            log_info "已安装插件二进制: $BIN_DIR/$_plugin_bin"
        else
            log_warn "未发现 $_src，跳过 $_plugin_bin"
        fi
    done
fi

# Optionally generate and enable systemd unit (portable across systemd distros).
if [ "$INSTALL_SYSTEMD" -eq 1 ]; then
    if ! has_systemd_runtime; then
        log_warn "当前环境未运行 systemd，跳过服务单元安装"
    else
        _unit_path="/etc/systemd/system/$SERVICE_NAME"
        if [ -f "$_unit_path" ] && [ "$FORCE_SYSTEMD" -ne 1 ]; then
            log_info "已存在 $_unit_path，保持原样（如需覆盖请加 --force-systemd）"
        else
            _u="${SERVICE_USER:-$(id -un)}"
            _g="${SERVICE_GROUP:-$(id -gn)}"
            _tmp_unit="$(mktemp)"
            cat >"$_tmp_unit" <<EOF
[Unit]
Description=AN0 Standalone Rust Backend (Mobile WS v3/v4, Agent, Vector, Channel Gateway)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$_u
Group=$_g
WorkingDirectory=$AN0_ROOT
Environment=AN0_ROOT=$AN0_ROOT
ExecStart=$BIN_DIR/an0-server
Restart=on-failure
RestartSec=3
KillSignal=SIGTERM
TimeoutStopSec=30
LimitNOFILE=65536
StandardOutput=journal
StandardError=journal
SyslogIdentifier=an0-server

[Install]
WantedBy=multi-user.target
EOF
            run_priv install -m 0644 "$_tmp_unit" "$_unit_path"
            rm -f "$_tmp_unit"
            maybe_restorecon "$_unit_path"
            run_priv systemctl daemon-reload
            run_priv systemctl enable "$SERVICE_NAME"
            log_info "已生成并启用 systemd 服务: $_unit_path (User=$_u, AN0_ROOT=$AN0_ROOT)"
        fi
    fi
fi

# Optionally generate portable systemd units for standalone QQ channel plugins.
if [ -n "$SYSTEMD_PLUGINS" ]; then
    if ! has_systemd_runtime; then
        log_warn "当前环境未运行 systemd，跳过插件单元安装"
    else
        _u="${SERVICE_USER:-$(id -un)}"
        _g="${SERVICE_GROUP:-$(id -gn)}"
        for _pname in $SYSTEMD_PLUGINS; do
            _punit="an0-plugin-${_pname}.service"
            _pbin="$BIN_DIR/an0-plugin-${_pname}"
            _punit_path="/etc/systemd/system/$_punit"
            if [ -f "$_punit_path" ] && [ "$FORCE_SYSTEMD" -ne 1 ]; then
                log_info "已存在 $_punit_path，保持原样（如需覆盖请加 --force-systemd）"
                continue
            fi
            _tmp_punit="$(mktemp)"
            if [ "$_pname" = "napcat" ]; then
                cat >"$_tmp_punit" <<EOF
[Unit]
Description=AN0 NapCat OneBot 11 Channel Plugin Daemon
After=network-online.target $SERVICE_NAME
Wants=$SERVICE_NAME

[Service]
Type=simple
User=$_u
Group=$_g
WorkingDirectory=$AN0_ROOT
Environment=AN0_ROOT=$AN0_ROOT
ExecStart=$_pbin --config $AN0_ROOT/config/channels.yaml --faces $AN0_ROOT/data/qq_face_map.json
Restart=on-failure
RestartSec=3
KillSignal=SIGTERM
TimeoutStopSec=15
StandardOutput=journal
StandardError=journal
SyslogIdentifier=an0-plugin-napcat

[Install]
WantedBy=multi-user.target
EOF
            else
                cat >"$_tmp_punit" <<EOF
[Unit]
Description=AN0 QQ Official Bot OpenAPI v2 Channel Plugin Daemon
After=network-online.target $SERVICE_NAME
Wants=$SERVICE_NAME

[Service]
Type=simple
User=$_u
Group=$_g
WorkingDirectory=$AN0_ROOT
Environment=AN0_ROOT=$AN0_ROOT
ExecStart=$_pbin --config $AN0_ROOT/config/channels.yaml
Restart=on-failure
RestartSec=3
KillSignal=SIGTERM
TimeoutStopSec=15
StandardOutput=journal
StandardError=journal
SyslogIdentifier=an0-plugin-qq-official

[Install]
WantedBy=multi-user.target
EOF
            fi
            run_priv install -m 0644 "$_tmp_punit" "$_punit_path"
            rm -f "$_tmp_punit"
            maybe_restorecon "$_punit_path"
            run_priv systemctl daemon-reload
            log_info "已生成插件 systemd 单元: $_punit_path（配置好 channels.yaml 后可用 'an0 plugin enable $_pname && an0 plugin start $_pname' 启动）"
        done
    fi
fi

# Restart systemd service if requested or auto-detected active, with automatic rollback on failure.
SHOULD_RESTART=0
if [ "$DO_RESTART" = "yes" ]; then
    if has_systemd_service; then
        SHOULD_RESTART=1
    else
        log_warn "指定了 --restart 但未检测到 systemd 服务 $SERVICE_NAME，跳过重启"
    fi
elif [ "$DO_RESTART" = "auto" ] && [ "$SERVER_INSTALLED" -eq 1 ]; then
    if has_systemd_service && systemctl is-active --quiet "$SERVICE_NAME" 2>/dev/null; then
        SHOULD_RESTART=1
    fi
fi

if [ "$SHOULD_RESTART" -eq 1 ]; then
    _health_url="$(resolve_health_url)"
    log_info "正在重启 $SERVICE_NAME 并探活 $_health_url ..."
    if run_priv systemctl restart "$SERVICE_NAME"; then
        if _hz="$(wait_health "$_health_url")"; then
            log_info "部署成功 · healthz: $_hz"
            [ -n "$SERVER_BACKUP" ] && run_for_dir "$BIN_DIR" rm -f "$SERVER_BACKUP"
        else
            _rc=$?
            if [ "$_rc" -eq 127 ] && systemctl is-active --quiet "$SERVICE_NAME" 2>/dev/null; then
                log_info "服务已重启并处于 active 状态（系统未安装 curl/wget，跳过 HTTP 探活）"
                [ -n "$SERVER_BACKUP" ] && run_for_dir "$BIN_DIR" rm -f "$SERVER_BACKUP"
            else
                log_err "新版本探活失败！"
                if [ -n "$SERVER_BACKUP" ] && [ -x "$SERVER_BACKUP" ]; then
                    log_warn "正在自动回滚至上一版本二进制..."
                    run_for_dir "$BIN_DIR" mv -f "$SERVER_BACKUP" "$BIN_DIR/an0-server"
                    maybe_restorecon "$BIN_DIR/an0-server"
                    run_priv systemctl restart "$SERVICE_NAME" || true
                fi
                exit 1
            fi
        fi
    else
        log_err "systemctl restart 失败！"
        if [ -n "$SERVER_BACKUP" ] && [ -x "$SERVER_BACKUP" ]; then
            log_warn "正在自动回滚至上一版本二进制..."
            run_for_dir "$BIN_DIR" mv -f "$SERVER_BACKUP" "$BIN_DIR/an0-server"
            maybe_restorecon "$BIN_DIR/an0-server"
            run_priv systemctl restart "$SERVICE_NAME" || true
        fi
        exit 1
    fi
elif [ -n "$SERVER_BACKUP" ] && [ -e "$SERVER_BACKUP" ]; then
    run_for_dir "$BIN_DIR" rm -f "$SERVER_BACKUP"
fi

log_info "完成！现在可以直接使用 'an0'、'an0 status'、'an0 log -f' 管理服务端。"
