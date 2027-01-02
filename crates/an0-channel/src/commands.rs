use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use an0_config::{ConfigStore, DrawPreset, ModelGroup};
use an0_protocol::{ChannelCapabilities, PlatformSource};
use an0_storage::{AccountRecord, AccountStore, An0Db, StateStore};
use an0_vector::VectorMemoryEngine;
use chrono::Utc;
use chrono_tz::Asia::Shanghai;
use dashmap::DashMap;
use regex::Regex;
use tracing::{info, warn};

use crate::access::apply_access_list_change;
use crate::compat::{
    is_official_open_id_like, is_supported_platform_id, normalize_platform_id_for_storage,
    strip_official_bot_self_prefix,
};

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

static MOBILE_SELF_BIND_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#(?:an0绑定|an0移动端绑定)(?:\s|$)"));
static MOBILE_SELF_BIND_CMD_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^#(?:an0绑定|an0移动端绑定)\s+([a-z0-9_.-]{3,32})\s+([A-Za-z0-9]{4}-?[A-Za-z0-9]{4})\s*$")
});
static OFFICIAL_CONTROL_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0官方(?:申请绑定|绑定申请|批准绑定|拒绝绑定|绑定码|绑定|解绑)"));
static OFFICIAL_ISSUE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^#an0官方绑定码$"));
static OFFICIAL_APPLY_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0官方申请绑定\s*(\d{5,12})$"));
static OFFICIAL_LIST_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0官方绑定申请列表(?:\s+([1-9]\d{0,2}))?$"));
static OFFICIAL_APPROVE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0官方批准绑定\s+([a-f0-9]{12})\s+(\d{5,12})$"));
static OFFICIAL_REJECT_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0官方拒绝绑定\s+([a-f0-9]{12})$"));
static OFFICIAL_BIND_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0官方绑定\s+([A-Za-z0-9_-]{32})$"));
static OFFICIAL_UNBIND_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^#an0官方解绑$"));
static OFFICIAL_ADMIN_UNBIND_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0官方解绑QQ\s+(\d{5,12})$"));

static ACCESS_MODIFY_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^#an0权限(添加|删除)\s*(白名单|黑名单)\s*(群聊?|用户)(?:\s+([\s\S]+?))?\s*$")
});
static TRUSTED_GROUP_MODIFY_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0信任群(添加|删除)(?:\s+([\s\S]+?))?\s*$"));
static MOBILE_ADMIN_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^#an0移动端"));
static MOBILE_ADMIN_RESET_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0移动端找回码\s+([a-z0-9_.-]{3,32})$"));
static MOBILE_ADMIN_ROTATE_ALL_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^#an0移动端重置接入码\s+(?:全部|all)$"));
static MOBILE_ADMIN_MAIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^#an0移动端(?:(绑定码|绑定状态|解绑)\s+(\d{5,12})|(重置接入码|状态|管理员列表)|(管理员移除)\s+([0-9a-f-]{36}))$")
});
static CHAT_CMD_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?is)^#(c|d|pro|ultra|flash)(?:(?:\s+([\s\S]*))|([^\x00-\x7F][\s\S]*))?$")
});

const SELF_BIND_RATE_WINDOW: Duration = Duration::from_secs(5 * 60);
const SELF_BIND_RATE_LIMIT: usize = 5;

/// Optional bridge to `MobileWsServer` so `#an0绑定` / `#an0移动端*` notify active mobile clients live!
pub trait MobileControlBridge: Send + Sync {
    fn notify_account_bound(&self, account: &AccountRecord);
    fn invalidate_account_sessions(&self, account_id: &str);
    fn status_summary(&self) -> Option<String>;
    fn admin_account_ids(&self) -> Option<Vec<String>>;
    fn remove_admin_account(&self, account_id: &str) -> Result<bool, String>;
    fn write_console_secret(&self, label: &str, secret: &str);
}

pub fn is_sensitive_identity_command(raw_text: &str) -> bool {
    let t = raw_text.trim();
    MOBILE_SELF_BIND_PREFIX_RE.is_match(t) || OFFICIAL_CONTROL_RE.is_match(t)
}

/// Unified identity resolver across ALL commands (`#an0记忆*`, `#导出记忆`, chat, tools).
/// Fixes the legacy JS bug where `apps/memory.js` used raw `user_id` instead of bound QQ!
/// Redline #15: Binding master QQ shares personal memory ONLY, NEVER grants `is_master`!
pub async fn resolve_memory_user_id(
    account_store: &AccountStore,
    platform: PlatformSource,
    bot_id: &str,
    user_id: &str,
) -> String {
    let trimmed = user_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Defense-in-depth: resolve official 32-hex / prefixed OpenIDs even if an external adapter
    // misreported `platform`, while leaving standard numeric QQ IDs untouched on non-official channels.
    let open_id_like = is_official_open_id_like(trimmed);
    if platform != PlatformSource::QqOfficialBot && !open_id_like {
        return trimmed.to_string();
    }
    let norm = normalize_platform_id_for_storage(trimmed);
    let eff_platform = if open_id_like {
        PlatformSource::QqOfficialBot
    } else {
        platform
    };
    let lookup_id =
        strip_official_bot_self_prefix(&norm, eff_platform, &[bot_id]).unwrap_or(norm);
    match account_store
        .resolve_official_identity_qq(bot_id, &lookup_id)
        .await
    {
        Ok(Some(qq)) if !qq.is_empty() => qq,
        Ok(_) => {
            // Also check full stored form in case legacy stored prefixed open_id
            account_store
                .resolve_official_identity_qq(bot_id, trimmed)
                .await
                .ok()
                .flatten()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| trimmed.to_string())
        }
        Err(err) => {
            warn!(bot_id, error = %err, "failed to resolve official identity QQ; falling back to OpenID");
            trimmed.to_string()
        }
    }
}

#[derive(Debug, Clone)]
pub enum CommandOutcome {
    /// Not a built-in command; fall through to chat or FastChat.
    NotMatched,
    /// Built-in command fully handled; reply with `text` (`sensitive` suppresses history/outbound log capture).
    Replied { text: String, sensitive: bool },
    /// Chat command (`#c`, `#d`, `#flash`, `#pro`, `#ultra`, `#<preset>`).
    ChatTrigger {
        mode: ChatCommandMode,
        prompt: String,
        model_group: Option<ModelGroup>,
        preset: Option<DrawPreset>,
    },
    /// Exact high-risk pending action confirmation (`确认执行` or `取消`).
    PendingActionDecision {
        confirm: bool,
        pending_id: String,
        action_type: String,
        payload_json: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatCommandMode {
    Direct,
    DrawOnly,
}

#[derive(Debug, Clone)]
pub struct CommandContext<'a> {
    pub bot_id: &'a str,
    pub platform: PlatformSource,
    pub capabilities: ChannelCapabilities,
    pub group_id: Option<&'a str>,
    pub user_id: &'a str,
    pub is_master: bool,
    pub text: &'a str,
    pub mentioned_user_ids: &'a [String],
}

pub struct CommandHandler {
    config_store: Arc<ConfigStore>,
    db: Arc<An0Db>,
    state: Arc<StateStore>,
    account_store: Arc<AccountStore>,
    _vector: Option<Arc<VectorMemoryEngine>>,
    mobile_bridge: Option<Arc<dyn MobileControlBridge>>,
    rate_buckets: DashMap<String, (usize, Instant)>,
}

impl CommandHandler {
    pub fn new(
        config_store: Arc<ConfigStore>,
        db: Arc<An0Db>,
        state: Arc<StateStore>,
        account_store: Arc<AccountStore>,
        vector: Option<Arc<VectorMemoryEngine>>,
        mobile_bridge: Option<Arc<dyn MobileControlBridge>>,
    ) -> Self {
        Self {
            config_store,
            db,
            state,
            account_store,
            _vector: vector,
            mobile_bridge,
            rate_buckets: DashMap::new(),
        }
    }

    fn allow_rate(&self, key: &str, limit: usize, window: Duration) -> bool {
        let now = Instant::now();
        let mut entry = self
            .rate_buckets
            .entry(key.to_string())
            .or_insert((0, now + window));
        if entry.1 <= now {
            *entry = (1, now + window);
            return true;
        }
        if entry.0 >= limit {
            return false;
        }
        entry.0 += 1;
        true
    }

    pub async fn try_handle(&self, ctx: &CommandContext<'_>) -> CommandOutcome {
        let raw = ctx.text.trim();
        if raw.is_empty() {
            return CommandOutcome::NotMatched;
        }

        // 1. Exact pending-action confirmation (`确认执行` / `取消`) — NEVER fuzzy natural language!
        if matches!(raw, "确认执行" | "确认" | "取消" | "取消执行") {
            let now_ms = Utc::now().timestamp_millis();
            let mem_uid = resolve_memory_user_id(
                &self.account_store,
                ctx.platform,
                ctx.bot_id,
                ctx.user_id,
            )
            .await;
            if let Ok(Some(pending)) = self.db.get_latest_pending_action(&mem_uid, now_ms).await {
                // Verify scene consistency (group_id must match!)
                let same_scene = pending.group_id.as_deref().unwrap_or("")
                    == ctx.group_id.unwrap_or("");
                if same_scene {
                    // High-risk actions require exact "确认执行" or "取消" (NEVER bare "确认")
                    if pending.risk_level.eq_ignore_ascii_case("high") && raw == "确认" {
                        return CommandOutcome::Replied {
                            text: "该操作为高风险敏感动作，请明确回复「确认执行」或「取消」。".into(),
                            sensitive: false,
                        };
                    }
                    let is_confirm = matches!(raw, "确认执行" | "确认");
                    if is_confirm {
                        let claimed = self
                            .state
                            .claim_pending_action(&pending.pending_id, now_ms, 15 * 60 * 1000)
                            .await
                            .unwrap_or(false);
                        if !claimed {
                            return CommandOutcome::Replied {
                                text: "该待确认操作正在执行或已失效，请勿重复确认。".into(),
                                sensitive: false,
                            };
                        }
                        return CommandOutcome::PendingActionDecision {
                            confirm: true,
                            pending_id: pending.pending_id,
                            action_type: pending.action_type,
                            payload_json: pending.payload_json,
                        };
                    } else {
                        let _ = self.state.clear_pending_action(&pending.pending_id).await;
                        return CommandOutcome::Replied {
                            text: "已取消待执行操作。".into(),
                            sensitive: false,
                        };
                    }
                }
            }
        }

        // 2. `#an0绑定` / `#an0移动端绑定` (allows normal QQ group & private; rejects QQ Official Bot!)
        if MOBILE_SELF_BIND_PREFIX_RE.is_match(raw) {
            return self.handle_mobile_self_bind(ctx, raw).await;
        }

        // 3. `#an0官方*` (private-only identity commands; always sensitive!)
        if OFFICIAL_CONTROL_RE.is_match(raw) {
            return self.handle_qq_official_identity(ctx, raw).await;
        }

        // 4. `#an0移动端*` (master-only)
        if MOBILE_ADMIN_PREFIX_RE.is_match(raw)
            && ctx.is_master
            && let Some(outcome) = self.handle_mobile_admin_command(raw).await
        {
            return outcome;
        }

        // 5. `#an0权限添加/删除` & `#an0信任群添加/删除` (master-only)
        if let Some(caps) = ACCESS_MODIFY_RE.captures(raw) {
            if !ctx.is_master {
                return CommandOutcome::Replied {
                    text: "只有主人可以修改访问权限配置。".into(),
                    sensitive: false,
                };
            }
            return self.handle_access_modify(ctx, &caps);
        }
        if let Some(caps) = TRUSTED_GROUP_MODIFY_RE.captures(raw) {
            if !ctx.is_master {
                return CommandOutcome::Replied {
                    text: "只有主人可以修改信任群配置。".into(),
                    sensitive: false,
                };
            }
            return self.handle_trusted_group_modify(ctx, &caps);
        }

        // 6. Memory commands — ALL go through unified `resolve_memory_user_id`!
        if raw.eq_ignore_ascii_case("#an0记忆状态")
            || raw.eq_ignore_ascii_case("#记忆状态")
            || raw.eq_ignore_ascii_case("#导出记忆")
        {
            let mem_uid = resolve_memory_user_id(
                &self.account_store,
                ctx.platform,
                ctx.bot_id,
                ctx.user_id,
            )
            .await;
            let count = self.db.get_user_message_count(&mem_uid).await.unwrap_or(0);
            let profile = self
                .db
                .get_user_profile(&mem_uid)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            let checkpoint = self
                .db
                .get_latest_checkpoint(&mem_uid, None)
                .await
                .ok()
                .flatten();
            if raw.eq_ignore_ascii_case("#导出记忆") {
                let mut sections = vec![format!("记忆用户 ID：{mem_uid}\n有效对话条数：{count}")];
                if !profile.is_empty() {
                    sections.push(format!("【个人档案】\n{profile}"));
                }
                if let Some((date, cp)) = checkpoint {
                    sections.push(format!("【最新核心锚点（{date}）】\n{cp}"));
                }
                return CommandOutcome::Replied {
                    text: sections.join("\n\n"),
                    sensitive: false,
                };
            }
            let cp_desc = checkpoint
                .map(|(d, _)| d)
                .unwrap_or_else(|| "无".to_string());
            return CommandOutcome::Replied {
                text: format!(
                    "记忆状态（ID: {mem_uid}）：\n• 有效对话条数：{count}\n• 个人档案长度：{} 字\n• 最新锚点日期：{cp_desc}",
                    profile.chars().count()
                ),
                sensitive: false,
            };
        }

        // 7. System/help commands
        if raw.eq_ignore_ascii_case("#an0状态") && ctx.is_master {
            let cfg = self.config_store.get();
            let acl_mode = match cfg.access_control.mode {
                an0_config::AccessControlMode::Whitelist => "白名单模式",
                an0_config::AccessControlMode::Blacklist => "黑名单模式",
            };
            let mobile_status = self
                .mobile_bridge
                .as_ref()
                .and_then(|b| b.status_summary())
                .unwrap_or_else(|| "未启动".to_string());
            return CommandOutcome::Replied {
                text: format!(
                    "{}（AN0 Rust 独立后端）运行状态：\n\
                     • 权限模式：{acl_mode}（白名单群 {} / 用户 {}，黑名单群 {} / 用户 {}）\n\
                     • 信任群数：{}\n\
                     • 默认模型组：{} · 已配置模型 {} 个（禁用 {} 个）\n\
                     • 作图预设：{} 个 · 畅聊：{} · 内容审核：{}\n\
                     • 移动端服务：{mobile_status}",
                    cfg.ai_name,
                    cfg.access_control.whitelist_groups.len(),
                    cfg.access_control.whitelist_users.len(),
                    cfg.access_control.blacklist_groups.len(),
                    cfg.access_control.blacklist_users.len(),
                    cfg.trusted_groups.groups.len(),
                    cfg.models.features.default_model_group.as_str(),
                    cfg.models.models.len(),
                    cfg.disabled_models.len(),
                    cfg.draw_presets.len(),
                    if cfg.models.features.enable_fast_chat {
                        "开"
                    } else {
                        "关"
                    },
                    if cfg.models.features.enable_content_safety {
                        "开"
                    } else {
                        "关"
                    },
                ),
                sensitive: false,
            };
        }

        if raw.eq_ignore_ascii_case("#an0重载") && ctx.is_master {
            return match self.config_store.reload() {
                Ok(_) => CommandOutcome::Replied {
                    text: "已重新加载全部 AN0 配置文件。".into(),
                    sensitive: false,
                },
                Err(err) => CommandOutcome::Replied {
                    text: format!("配置重载失败：{err}"),
                    sensitive: false,
                },
            };
        }

        if raw.eq_ignore_ascii_case("#an0帮助") {
            let cfg = self.config_store.get();
            return CommandOutcome::Replied {
                text: format!(
                    "{}（AN0 Rust 独立后端）常用指令：\n\
                     • #c <内容>：普通对话（继承个人记忆；也可用 #flash / #pro / #ultra 指定模型组）\n\
                     • #d <描述>：直通绘图（也可直接用 #<预设名>）\n\
                     • #an0记忆状态 / #导出记忆\n\
                     • #an0绑定 <用户名> <验证码>：绑定移动端共享记忆（仅普通 QQ）\n\
                     • #an0官方申请绑定 <QQ号> / #an0官方绑定 <码>：QQ 官 Bot 记忆绑定（私聊）",
                    cfg.ai_name
                ),
                sensitive: false,
            };
        }

        // 8. Chat triggers: `#c`, `#d`, `#flash`, `#pro`, `#ultra`, and draw presets (`#<preset>`)
        if let Some(caps) = CHAT_CMD_RE.captures(raw) {
            let cmd = caps
                .get(1)
                .map_or("", |m| m.as_str())
                .to_ascii_lowercase();
            let prompt = caps
                .get(2)
                .or_else(|| caps.get(3))
                .map_or("", |m| m.as_str())
                .trim()
                .to_string();
            return match cmd.as_str() {
                "c" => CommandOutcome::ChatTrigger {
                    mode: ChatCommandMode::Direct,
                    prompt,
                    model_group: None,
                    preset: None,
                },
                "d" => CommandOutcome::ChatTrigger {
                    mode: ChatCommandMode::DrawOnly,
                    prompt,
                    model_group: None,
                    preset: None,
                },
                "flash" => CommandOutcome::ChatTrigger {
                    mode: ChatCommandMode::Direct,
                    prompt,
                    model_group: Some(ModelGroup::Flash),
                    preset: None,
                },
                "pro" => CommandOutcome::ChatTrigger {
                    mode: ChatCommandMode::Direct,
                    prompt,
                    model_group: Some(ModelGroup::Pro),
                    preset: None,
                },
                "ultra" => CommandOutcome::ChatTrigger {
                    mode: ChatCommandMode::Direct,
                    prompt,
                    model_group: Some(ModelGroup::Ultra),
                    preset: None,
                },
                _ => CommandOutcome::NotMatched,
            };
        }

        // Dynamic draw presets (`#<preset_command> [prompt]`)
        if let Some(stripped) = raw.strip_prefix('#') {
            let mut split = stripped.splitn(2, char::is_whitespace);
            let token = split.next().unwrap_or("").trim();
            let rest = split.next().unwrap_or("").trim();
            if !token.is_empty() {
                let cfg = self.config_store.get();
                if let Some(preset) = cfg.draw_presets.iter().find(|p| {
                    p.command.eq_ignore_ascii_case(token)
                        || p.aliases.iter().any(|a| a.eq_ignore_ascii_case(token))
                }) {
                    return CommandOutcome::ChatTrigger {
                        mode: ChatCommandMode::DrawOnly,
                        prompt: rest.to_string(),
                        model_group: None,
                        preset: Some(preset.clone()),
                    };
                }
            }
        }

        CommandOutcome::NotMatched
    }

    async fn handle_mobile_self_bind(&self, ctx: &CommandContext<'_>, raw: &str) -> CommandOutcome {
        if !ctx
            .capabilities
            .contains(ChannelCapabilities::NUMERIC_QQ_VERIFIED)
            || ctx.platform == PlatformSource::QqOfficialBot
        {
            return CommandOutcome::Replied {
                text: "请使用普通 QQ（私聊或机器人所在群聊）发送该验证指令；官方机器人通道无法核验真实 QQ 号。".into(),
                sensitive: true,
            };
        }
        let sender_qq = ctx.user_id.trim();
        if !(5..=12).contains(&sender_qq.len()) || !sender_qq.chars().all(|c| c.is_ascii_digit()) {
            return CommandOutcome::Replied {
                text: "当前渠道未能获取有效数字 QQ 号，请通过普通 QQ 会话发送验证指令。".into(),
                sensitive: true,
            };
        }
        let Some(caps) = MOBILE_SELF_BIND_CMD_RE.captures(raw) else {
            return CommandOutcome::Replied {
                text: "格式：#an0绑定 <移动端用户名> <验证码>\n请先在 AN0 客户端「设置 → 绑定 QQ 记忆」中填写本人 QQ 号并生成验证指令，再复制发送。".into(),
                sensitive: true,
            };
        };
        if !self.allow_rate(
            &format!("self_bind:{sender_qq}"),
            SELF_BIND_RATE_LIMIT,
            SELF_BIND_RATE_WINDOW,
        ) {
            return CommandOutcome::Replied {
                text: "绑定验证尝试过于频繁，请 5 分钟后再试。".into(),
                sensitive: true,
            };
        }
        let username = caps.get(1).map_or("", |m| m.as_str());
        let code = caps.get(2).map_or("", |m| m.as_str());
        let now_ms = Utc::now().timestamp_millis();
        match self
            .account_store
            .confirm_qq_bind_challenge(sender_qq, username, code, now_ms)
            .await
        {
            Ok(acct) => {
                if let Some(ref bridge) = self.mobile_bridge {
                    bridge.notify_account_bound(&acct);
                }
                info!(username = %acct.username, qq = sender_qq, "mobile QQ self-bind succeeded");
                CommandOutcome::Replied {
                    text: format!(
                        "✅ 验证通过！已将 QQ {sender_qq} 的个人记忆与 AN0 账号 {} 绑定同步。",
                        acct.username
                    ),
                    sensitive: true,
                }
            }
            Err(err) => CommandOutcome::Replied {
                text: format!("❌ {err}"),
                sensitive: true,
            },
        }
    }

    async fn handle_qq_official_identity(
        &self,
        ctx: &CommandContext<'_>,
        raw: &str,
    ) -> CommandOutcome {
        let is_private = ctx.group_id.is_none_or(|g| g.trim().is_empty());
        let now_ms = Utc::now().timestamp_millis();

        // Master-only admin commands
        if let Some(caps) = OFFICIAL_LIST_RE.captures(raw) {
            if !ctx.is_master {
                return CommandOutcome::Replied {
                    text: "只有主人可以查看或处理官方机器人绑定申请。".into(),
                    sensitive: true,
                };
            }
            if !is_private {
                return CommandOutcome::Replied {
                    text: "为保护账号关联信息，请在私聊中执行此管理员命令。".into(),
                    sensitive: true,
                };
            }
            let page: usize = caps
                .get(1)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(1)
                .max(1);
            return match self
                .account_store
                .list_pending_official_identity_requests(10, (page - 1) * 10, now_ms)
                .await
            {
                Ok((reqs, has_more)) => {
                    if reqs.is_empty() {
                        return CommandOutcome::Replied {
                            text: if page == 1 {
                                "当前没有待审核的 QQ 官方机器人绑定申请。".into()
                            } else {
                                format!("第 {page} 页没有待审核申请。")
                            },
                            sensitive: true,
                        };
                    }
                    let lines: Vec<String> = reqs
                        .iter()
                        .map(|r| {
                            let tail: String = r
                                .open_id
                                .chars()
                                .rev()
                                .take(6)
                                .collect::<String>()
                                .chars()
                                .rev()
                                .collect();
                            let dt = chrono::DateTime::from_timestamp_millis(r.created_at)
                                .map(|d| {
                                    d.with_timezone(&Shanghai)
                                        .format("%Y-%m-%d %H:%M:%S")
                                        .to_string()
                                })
                                .unwrap_or_default();
                            format!(
                                "申请 {} | 自报 QQ {} | 机器人 {} | OpenID 尾号 {tail} | {dt}",
                                r.request_id, r.qq_user_id, r.bot_id
                            )
                        })
                        .collect();
                    let more = if has_more {
                        format!("\n下一页：#an0官方绑定申请列表 {}", page + 1)
                    } else {
                        String::new()
                    };
                    CommandOutcome::Replied {
                        text: format!(
                            "待审核申请（第 {page} 页；QQ 号为用户自报，非平台验证）：\n{}\n批准需发送：#an0官方批准绑定 <申请编号> <QQ号>\n拒绝需发送：#an0官方拒绝绑定 <申请编号>{more}",
                            lines.join("\n")
                        ),
                        sensitive: true,
                    }
                }
                Err(err) => CommandOutcome::Replied {
                    text: err.to_string(),
                    sensitive: true,
                },
            };
        }

        if let Some(caps) = OFFICIAL_APPROVE_RE.captures(raw) {
            if !ctx.is_master {
                return CommandOutcome::Replied {
                    text: "只有主人可以查看或处理官方机器人绑定申请。".into(),
                    sensitive: true,
                };
            }
            if !is_private {
                return CommandOutcome::Replied {
                    text: "为保护账号关联信息，请在私聊中执行此管理员命令。".into(),
                    sensitive: true,
                };
            }
            let rid = caps.get(1).map_or("", |m| m.as_str());
            let qq = caps.get(2).map_or("", |m| m.as_str());
            return match self
                .account_store
                .approve_official_identity_request(rid, qq, now_ms)
                .await
            {
                Ok((_, true)) => CommandOutcome::Replied {
                    text: "该申请已过期，请让用户重新提交。".into(),
                    sensitive: true,
                },
                Ok((req, false)) => CommandOutcome::Replied {
                    text: format!(
                        "已批准申请 {}，关联至 QQ {}。个人记忆现可互通，但不会获得主人或其他额外权限。请申请人在官方机器人私聊重新发起对话。",
                        req.request_id, req.qq_user_id
                    ),
                    sensitive: true,
                },
                Err(err) => CommandOutcome::Replied {
                    text: err.to_string(),
                    sensitive: true,
                },
            };
        }

        if let Some(caps) = OFFICIAL_REJECT_RE.captures(raw) {
            if !ctx.is_master {
                return CommandOutcome::Replied {
                    text: "只有主人可以查看或处理官方机器人绑定申请。".into(),
                    sensitive: true,
                };
            }
            if !is_private {
                return CommandOutcome::Replied {
                    text: "为保护账号关联信息，请在私聊中执行此管理员命令。".into(),
                    sensitive: true,
                };
            }
            let rid = caps.get(1).map_or("", |m| m.as_str());
            return match self
                .account_store
                .reject_official_identity_request(rid, now_ms)
                .await
            {
                Ok(true) => CommandOutcome::Replied {
                    text: format!("申请 {rid} 已过期。"),
                    sensitive: true,
                },
                Ok(false) => CommandOutcome::Replied {
                    text: format!("已拒绝申请 {rid}。"),
                    sensitive: true,
                },
                Err(err) => CommandOutcome::Replied {
                    text: err.to_string(),
                    sensitive: true,
                },
            };
        }

        if let Some(caps) = OFFICIAL_ADMIN_UNBIND_RE.captures(raw) {
            if !ctx.is_master {
                return CommandOutcome::Replied {
                    text: "只有主人可以查看或处理官方机器人绑定申请。".into(),
                    sensitive: true,
                };
            }
            if !is_private {
                return CommandOutcome::Replied {
                    text: "为保护账号关联信息，请在私聊中执行此管理员命令。".into(),
                    sensitive: true,
                };
            }
            let qq = caps.get(1).map_or("", |m| m.as_str());
            return match self.account_store.unbind_official_identity_by_qq(qq).await {
                Ok(true) => CommandOutcome::Replied {
                    text: format!("已解除 QQ {qq} 的 QQ 官方机器人身份关联。既有记忆不会删除。"),
                    sensitive: true,
                },
                Ok(false) => CommandOutcome::Replied {
                    text: format!("QQ {qq} 当前没有 QQ 官方机器人身份关联。"),
                    sensitive: true,
                },
                Err(err) => CommandOutcome::Replied {
                    text: err.to_string(),
                    sensitive: true,
                },
            };
        }

        if !is_private {
            return CommandOutcome::Replied {
                text: "为保护账号安全，请在与机器人私聊时使用此绑定命令。".into(),
                sensitive: true,
            };
        }

        let is_official = ctx.platform == PlatformSource::QqOfficialBot;
        if OFFICIAL_ISSUE_RE.is_match(raw) {
            if is_official
                || !ctx
                    .capabilities
                    .contains(ChannelCapabilities::NUMERIC_QQ_VERIFIED)
            {
                return CommandOutcome::Replied {
                    text: "请从已有普通 QQ/OneBot 私聊发送 #an0官方绑定码，再将返回的绑定码提交给官方机器人。".into(),
                    sensitive: true,
                };
            }
            let qq = ctx.user_id.trim();
            if !self.allow_rate(&format!("off_issue:{qq}"), 5, Duration::from_secs(3600)) {
                return CommandOutcome::Replied {
                    text: "绑定码申请过于频繁，请稍后再试。".into(),
                    sensitive: true,
                };
            }
            return match self.account_store.create_official_identity_token(qq, now_ms).await {
                Ok((tok, _)) => CommandOutcome::Replied {
                    text: format!(
                        "QQ {qq} 的官方机器人绑定码（5 分钟内有效、仅可使用一次）：\n{tok}\n请在你本人控制的 QQ 官方机器人私聊中发送：#an0官方绑定 {tok}"
                    ),
                    sensitive: true,
                },
                Err(err) => CommandOutcome::Replied {
                    text: err.to_string(),
                    sensitive: true,
                },
            };
        }

        if let Some(caps) = OFFICIAL_APPLY_RE.captures(raw) {
            if !is_official {
                return CommandOutcome::Replied {
                    text: "请在 QQ 官方机器人私聊中发送：#an0官方申请绑定 <你的QQ号>".into(),
                    sensitive: true,
                };
            }
            let qq = caps.get(1).map_or("", |m| m.as_str());
            let open_id = strip_official_bot_self_prefix(ctx.user_id, ctx.platform, &[ctx.bot_id])
                .unwrap_or_else(|| normalize_platform_id_for_storage(ctx.user_id));
            if !self.allow_rate(
                &format!("off_apply:{}:{open_id}", ctx.bot_id),
                3,
                Duration::from_secs(3600),
            ) {
                return CommandOutcome::Replied {
                    text: "申请过于频繁或身份无效，请稍后再试。".into(),
                    sensitive: true,
                };
            }
            return match self
                .account_store
                .create_official_identity_request(ctx.bot_id, &open_id, qq, now_ms)
                .await
            {
                Ok(req) => CommandOutcome::Replied {
                    text: format!(
                        "绑定申请已提交，编号：{}。你填写的 QQ {} 将由主人审核，申请 2 小时后过期。审核通过前不会共享记忆。注意：官方机器人无法验证你填写的 QQ 号是否属于你。",
                        req.request_id, req.qq_user_id
                    ),
                    sensitive: true,
                },
                Err(err) => CommandOutcome::Replied {
                    text: err.to_string(),
                    sensitive: true,
                },
            };
        }

        if let Some(caps) = OFFICIAL_BIND_RE.captures(raw) {
            if !is_official {
                return CommandOutcome::Replied {
                    text: "请在 QQ 官方机器人私聊中完成此操作。".into(),
                    sensitive: true,
                };
            }
            let tok = caps.get(1).map_or("", |m| m.as_str());
            let open_id = strip_official_bot_self_prefix(ctx.user_id, ctx.platform, &[ctx.bot_id])
                .unwrap_or_else(|| normalize_platform_id_for_storage(ctx.user_id));
            if !self.allow_rate(
                &format!("off_bind:{}:{open_id}", ctx.bot_id),
                10,
                Duration::from_secs(300),
            ) {
                return CommandOutcome::Replied {
                    text: "绑定请求过于频繁或用户身份无效，请稍后再试。".into(),
                    sensitive: true,
                };
            }
            return match self
                .account_store
                .bind_official_open_id(ctx.bot_id, &open_id, tok, now_ms)
                .await
            {
                Ok(qq) => CommandOutcome::Replied {
                    text: format!(
                        "绑定成功：QQ {qq} 与当前官方机器人身份已关联。之后个人记忆将互通；不会继承主人权限。"
                    ),
                    sensitive: true,
                },
                Err(err) => CommandOutcome::Replied {
                    text: err.to_string(),
                    sensitive: true,
                },
            };
        }

        if OFFICIAL_UNBIND_RE.is_match(raw) {
            if !is_official {
                return CommandOutcome::Replied {
                    text: "请在 QQ 官方机器人私聊中完成此操作。".into(),
                    sensitive: true,
                };
            }
            let open_id = strip_official_bot_self_prefix(ctx.user_id, ctx.platform, &[ctx.bot_id])
                .unwrap_or_else(|| normalize_platform_id_for_storage(ctx.user_id));
            return match self
                .account_store
                .unbind_official_open_id(ctx.bot_id, &open_id)
                .await
            {
                Ok(true) => CommandOutcome::Replied {
                    text: "已解除当前官方机器人身份与 QQ 的关联；此前记忆数据不会删除。".into(),
                    sensitive: true,
                },
                Ok(false) => CommandOutcome::Replied {
                    text: "当前官方机器人身份尚未绑定 QQ。".into(),
                    sensitive: true,
                },
                Err(err) => CommandOutcome::Replied {
                    text: err.to_string(),
                    sensitive: true,
                },
            };
        }

        CommandOutcome::NotMatched
    }

    async fn handle_mobile_admin_command(&self, raw: &str) -> Option<CommandOutcome> {
        let now_ms = Utc::now().timestamp_millis();
        if let Some(caps) = MOBILE_ADMIN_RESET_RE.captures(raw) {
            let username = caps.get(1).map_or("", |m| m.as_str());
            return Some(
                match self
                    .account_store
                    .create_password_reset_token(username, now_ms)
                    .await
                {
                    Ok((tok, _)) => {
                        if let Some(ref b) = self.mobile_bridge {
                            b.write_console_secret(
                                &format!("移动端账号 {username} 密码恢复码（10 分钟有效，仅限一次）："),
                                &tok,
                            );
                        }
                        CommandOutcome::Replied {
                            text: format!(
                                "账号 {username} 的一次性恢复码已输出到服务器控制台，10 分钟内有效。请勿发到群聊或日志中。"
                            ),
                            sensitive: true,
                        }
                    }
                    Err(err) => CommandOutcome::Replied {
                        text: err.to_string(),
                        sensitive: true,
                    },
                },
            );
        }

        if MOBILE_ADMIN_ROTATE_ALL_RE.is_match(raw) {
            return Some(
                match self
                    .account_store
                    .rotate_server_access_key(true, true, now_ms)
                    .await
                {
                    Ok(key) => {
                        if let (Some(b), Some(tok)) =
                            (&self.mobile_bridge, key.created_token.as_deref())
                        {
                            b.write_console_secret(
                                "移动端服务器接入码已全员重置（旧主接入码、个人凭据与未用邀请码均已失效）：",
                                tok,
                            );
                        }
                        CommandOutcome::Replied {
                            text: "新的服务器主接入码已输出到控制台，已全员吊销旧凭据与未用邀请码。".into(),
                            sensitive: true,
                        }
                    }
                    Err(err) => CommandOutcome::Replied {
                        text: err.to_string(),
                        sensitive: true,
                    },
                },
            );
        }

        let caps = MOBILE_ADMIN_MAIN_RE.captures(raw)?;
        let action = caps
            .get(1)
            .or_else(|| caps.get(3))
            .or_else(|| caps.get(4))
            .map_or("", |m| m.as_str());
        let qq = caps.get(2).map_or("", |m| m.as_str());
        let account_id = caps.get(5).map_or("", |m| m.as_str());

        let text = match action {
            "状态" => self
                .mobile_bridge
                .as_ref()
                .and_then(|b| b.status_summary())
                .unwrap_or_else(|| "移动端 WebSocket 当前未启动。".into()),
            "管理员列表" => match self
                .mobile_bridge
                .as_ref()
                .and_then(|b| b.admin_account_ids())
            {
                None => "移动端 WebSocket 服务未运行，无法读取当前管理员列表。".into(),
                Some(ids) if ids.is_empty() => "当前没有移动端管理员。普通账号保持最小权限。".into(),
                Some(ids) => format!("移动端管理员账户 ID：\n{}", ids.join("\n")),
            },
            "管理员移除" => match self.mobile_bridge.as_ref() {
                None => "移动端 WebSocket 服务未运行，无法修改管理员列表。".into(),
                Some(b) => match b.remove_admin_account(account_id) {
                    Ok(true) => format!("已移除移动端管理员 {account_id}，其在线会话已撤销。"),
                    Ok(false) => format!("账户 {account_id} 当前不在移动端管理员列表中。"),
                    Err(err) => format!("移除管理员失败：{err}"),
                },
            },
            "绑定码" => match self.account_store.create_qq_pairing_token(qq, now_ms).await {
                Ok((tok, _)) => {
                    if let Some(ref b) = self.mobile_bridge {
                        b.write_console_secret(
                            &format!("移动端 QQ {qq} 绑定码（5 分钟内有效，仅限一次）："),
                            &tok,
                        );
                    }
                    format!("QQ {qq} 的一次性绑定码已输出到服务器控制台，5 分钟内有效。")
                }
                Err(err) => err.to_string(),
            },
            "绑定状态" => match self.account_store.get_account_for_qq(qq).await {
                Ok(Some(acct)) => format!("QQ {qq} 已绑定移动账号：{}", acct.username),
                Ok(None) => format!("QQ {qq} 尚未绑定移动账号。"),
                Err(err) => err.to_string(),
            },
            "解绑" => match self.account_store.unbind_qq_by_admin(qq, now_ms).await {
                Ok(Some(acct)) => {
                    if let Some(ref b) = self.mobile_bridge {
                        b.invalidate_account_sessions(&acct.id);
                    }
                    format!("已解除 QQ {qq} 的移动端绑定，并撤销该账号的全部登录会话。QQ 记忆保留。")
                }
                Ok(None) => format!("QQ {qq} 当前没有移动端绑定，未使用的绑定码已作废。"),
                Err(err) => err.to_string(),
            },
            "重置接入码" => match self
                .account_store
                .rotate_server_access_key(false, false, now_ms)
                .await
            {
                Ok(key) => {
                    if let (Some(b), Some(tok)) =
                        (&self.mobile_bridge, key.created_token.as_deref())
                    {
                        b.write_console_secret(
                            "移动端服务器主接入码已重置（仅旧主接入码失效）：",
                            tok,
                        );
                    }
                    "新的服务器主接入码已输出到控制台。如需全员清场请发送「#an0移动端重置接入码 全部」。".into()
                }
                Err(err) => err.to_string(),
            },
            _ => return None,
        };

        Some(CommandOutcome::Replied {
            text,
            sensitive: true,
        })
    }

    fn handle_access_modify(
        &self,
        ctx: &CommandContext<'_>,
        caps: &regex::Captures<'_>,
    ) -> CommandOutcome {
        let add = caps.get(1).map_or("", |m| m.as_str()) == "添加";
        let list_kind = caps.get(2).map_or("", |m| m.as_str());
        let target_kind = caps.get(3).map_or("", |m| m.as_str());
        let raw_arg = caps.get(4).map_or("", |m| m.as_str()).trim();
        let is_group_target = target_kind.starts_with('群');

        let targets: Vec<String> = if !raw_arg.is_empty() {
            let tokens: Vec<String> = raw_arg
                .split(|c: char| c.is_whitespace() || c == ',' || c == '，')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            if tokens.iter().any(|t| !is_supported_platform_id(t)) {
                return CommandOutcome::Replied {
                    text: format!("❌ 目标 ID 格式无效：{raw_arg}"),
                    sensitive: false,
                };
            }
            tokens
        } else if is_group_target {
            match ctx.group_id.map(str::trim).filter(|g| !g.is_empty()) {
                Some(g) => vec![g.to_string()],
                None => {
                    return CommandOutcome::Replied {
                        text: "❌ 请在目标群聊中执行，或手动指定群号 / 群 OpenID。".into(),
                        sensitive: false,
                    };
                }
            }
        } else if !ctx.mentioned_user_ids.is_empty() {
            ctx.mentioned_user_ids.to_vec()
        } else {
            return CommandOutcome::Replied {
                text: "❌ 请 @目标用户，或直接指定用户 QQ 号 / OpenID。".into(),
                sensitive: false,
            };
        };

        let mut acl = self.config_store.get().access_control.clone();
        let self_ids = [ctx.bot_id];
        let slot = match (list_kind, is_group_target) {
            ("白名单", true) => &mut acl.whitelist_groups,
            ("白名单", false) => &mut acl.whitelist_users,
            ("黑名单", true) => &mut acl.blacklist_groups,
            _ => &mut acl.blacklist_users,
        };
        let (next, changed, unchanged) =
            apply_access_list_change(slot, add, &targets, ctx.platform, &self_ids);
        *slot = next;
        if let Err(err) = self.config_store.save_access_control(&acl) {
            return CommandOutcome::Replied {
                text: format!("❌ 保存权限配置失败：{err}"),
                sensitive: false,
            };
        }
        let op = if add { "添加" } else { "删除" };
        CommandOutcome::Replied {
            text: format!(
                "✅ 已{op}{list_kind}{}：变更 {} 项（{}），未变化 {} 项。",
                if is_group_target { "群" } else { "用户" },
                changed.len(),
                if changed.is_empty() {
                    "无".to_string()
                } else {
                    changed.join(", ")
                },
                unchanged.len()
            ),
            sensitive: false,
        }
    }

    fn handle_trusted_group_modify(
        &self,
        ctx: &CommandContext<'_>,
        caps: &regex::Captures<'_>,
    ) -> CommandOutcome {
        let add = caps.get(1).map_or("", |m| m.as_str()) == "添加";
        let raw_arg = caps.get(2).map_or("", |m| m.as_str()).trim();
        let targets: Vec<String> = if !raw_arg.is_empty() {
            raw_arg
                .split(|c: char| c.is_whitespace() || c == ',' || c == '，')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        } else if let Some(g) = ctx.group_id.map(str::trim).filter(|g| !g.is_empty()) {
            vec![g.to_string()]
        } else {
            return CommandOutcome::Replied {
                text: "❌ 请在目标群聊中执行或指定群号。".into(),
                sensitive: false,
            };
        };

        let mut trusted = self.config_store.get().trusted_groups.clone();
        let (next, changed, _) = apply_access_list_change(
            &trusted.groups,
            add,
            &targets,
            ctx.platform,
            &[ctx.bot_id],
        );
        trusted.groups = next;
        if let Err(err) = self.config_store.save_trusted_groups(&trusted) {
            return CommandOutcome::Replied {
                text: format!("❌ 保存信任群配置失败：{err}"),
                sensitive: false,
            };
        }
        let op = if add { "添加" } else { "移除" };
        CommandOutcome::Replied {
            text: format!(
                "✅ 已{op}信任群：{}。",
                if changed.is_empty() {
                    "无变更".to_string()
                } else {
                    changed.join(", ")
                }
            ),
            sensitive: false,
        }
    }
}
