use an0_config::{AccessControlConfig, AccessControlMode};
use an0_protocol::PlatformSource;
use an0_storage::StateStore;

use crate::compat::{
    matches_platform_id_list, normalize_platform_id_for_storage, remove_platform_id_entries,
};

#[derive(Debug, Clone)]
pub struct AccessCheckInput<'a> {
    pub bot_id: &'a str,
    pub platform: PlatformSource,
    pub group_id: Option<&'a str>,
    pub user_id: &'a str,
    pub is_master: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessDecision {
    Allowed,
    BotMuted,
    DeniedSilent,
    DeniedWithReply(String),
}

impl AccessDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }
}

pub fn bot_mute_cache_key(bot_id: &str, group_id: &str) -> String {
    format!("{bot_id}:{group_id}")
}

/// Checks if the bot is muted in a group (3s TTL cache in `StateStore`; immediately invalidated on `GroupBan`).
pub async fn is_bot_muted_cached(
    state: &StateStore,
    bot_id: &str,
    group_id: &str,
) -> Option<bool> {
    state.get_bot_mute(&bot_mute_cache_key(bot_id, group_id)).await
}

pub async fn update_bot_mute_cache(
    state: &StateStore,
    bot_id: &str,
    group_id: &str,
    muted: bool,
) {
    state
        .set_bot_mute(bot_mute_cache_key(bot_id, group_id), muted)
        .await;
}

/// Exact legacy ACL priority:
/// `BotMuted -> isMaster > blacklist_users > whitelist_users (group exempts group blacklist) > blacklist_groups > whitelist_groups / private whitelist`.
/// Enforces Redline #15 cross-bot OpenID prefix isolation via `known_self_ids = &[bot_id]`.
pub fn evaluate_access(
    acl: &AccessControlConfig,
    ai_name: &str,
    input: &AccessCheckInput<'_>,
    bot_is_muted: bool,
) -> AccessDecision {
    if input.group_id.is_some() && bot_is_muted {
        return AccessDecision::BotMuted;
    }
    if input.is_master {
        return AccessDecision::Allowed;
    }

    let self_ids = [input.bot_id];
    let uid = input.user_id.trim();

    // User blacklist always overrides everything (except isMaster)
    if matches_platform_id_list(&acl.blacklist_users, uid, input.platform, &self_ids) {
        return AccessDecision::DeniedSilent;
    }

    if let Some(gid) = input.group_id.map(str::trim).filter(|g| !g.is_empty()) {
        // Whitelisted user is exempt from group blacklist & group whitelist check
        if matches_platform_id_list(&acl.whitelist_users, uid, input.platform, &self_ids) {
            return AccessDecision::Allowed;
        }
        if matches_platform_id_list(&acl.blacklist_groups, gid, input.platform, &self_ids) {
            return AccessDecision::DeniedSilent;
        }
        if acl.mode == AccessControlMode::Whitelist
            && !matches_platform_id_list(&acl.whitelist_groups, gid, input.platform, &self_ids)
        {
            return AccessDecision::DeniedSilent;
        }
        AccessDecision::Allowed
    } else {
        if acl.mode == AccessControlMode::Whitelist
            && !matches_platform_id_list(&acl.whitelist_users, uid, input.platform, &self_ids)
        {
            return AccessDecision::DeniedWithReply(format!(
                "抱歉哦，{ai_name}暂时还不能在这里或为你提供这项服务呢~ (´-ω-`)"
            ));
        }
        AccessDecision::Allowed
    }
}

/// Checks whether a group/user is explicitly blacklisted (used by FastChat ambient recorder:
/// even non-whitelisted groups record ambient logs unless explicitly blacklisted!).
pub fn is_explicitly_blacklisted(
    acl: &AccessControlConfig,
    input: &AccessCheckInput<'_>,
) -> bool {
    if input.is_master {
        return false;
    }
    let self_ids = [input.bot_id];
    if matches_platform_id_list(&acl.blacklist_users, input.user_id, input.platform, &self_ids) {
        return true;
    }
    if let Some(gid) = input.group_id.map(str::trim).filter(|g| !g.is_empty())
        && !matches_platform_id_list(&acl.whitelist_users, input.user_id, input.platform, &self_ids)
        && matches_platform_id_list(&acl.blacklist_groups, gid, input.platform, &self_ids)
    {
        return true;
    }
    false
}

/// Applies add/remove mutations to an ACL list while preserving cross-bot OpenID prefix matching.
pub fn apply_access_list_change(
    list: &[String],
    add: bool,
    targets: &[String],
    platform: PlatformSource,
    known_self_ids: &[&str],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut next: Vec<String> = list
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut changed = Vec::new();
    let mut unchanged = Vec::new();

    for raw in targets {
        let target_id = normalize_platform_id_for_storage(raw);
        if target_id.is_empty() {
            continue;
        }
        if add {
            if !matches_platform_id_list(&next, &target_id, platform, known_self_ids) {
                next.push(target_id.clone());
                changed.push(target_id);
            } else {
                unchanged.push(target_id);
            }
        } else {
            let (filtered, removed) =
                remove_platform_id_entries(&next, &target_id, platform, known_self_ids);
            if !removed.is_empty() {
                next = filtered;
                changed.push(target_id);
            } else {
                unchanged.push(target_id);
            }
        }
    }
    (next, changed, unchanged)
}
