pub mod access;
pub mod commands;
pub mod compat;
pub mod delivery;
pub mod fast_chat;
pub mod gateway;
pub mod pipeline;
pub mod plugin;
pub mod remote_tool;
pub mod supervisor;

pub use access::{
    AccessCheckInput, AccessDecision, apply_access_list_change, bot_mute_cache_key,
    evaluate_access, is_bot_muted_cached, is_explicitly_blacklisted, update_bot_mute_cache,
};
pub use commands::{
    ChatCommandMode, CommandContext, CommandHandler, CommandOutcome, MobileControlBridge,
    is_sensitive_identity_command, resolve_memory_user_id,
};
pub use compat::{
    CHANNEL_NO_URL_PROMPT, QQ_OFFICIAL_NO_URL_PROMPT, build_platform_id_match_keys,
    format_official_id_for_storage, is_supported_platform_id, matches_platform_id_list,
    normalize_platform_id, normalize_platform_id_for_storage, normalize_reply_quote,
    remove_platform_id_entries, sanitize_qq_official_urls, strip_official_bot_self_prefix,
    strip_qq_official_attachment_tags,
};
pub use delivery::{
    ChannelDeliveryService, DEFAULT_REPLY_MAX_BYTES, DEFAULT_REPLY_MAX_CHARS, DeliveryKeyParams,
    DeliveryOutcome, DeliveryStatus, SendReplyRequest, build_delivery_key, classify_send_failure,
    extract_message_send_error, fits_single_reply, has_meaningful_error_value,
    rewrite_rejected_reply, should_use_forward_reply, split_reply_text,
};
pub use fast_chat::{
    CapturedAlias, FastChatTriggerResult, GroupCooldownTracker, PURE_IMAGE_REPLY_POLICY,
    alias_target_cache_key, capture_and_persist_group_aliases, extract_group_member_alias_records,
    extract_mentioned_non_bot_ids, format_group_alias_records, is_referential_bot_keyword_mention,
    matches_fast_chat_keyword, normalize_segments_with_mentions, remember_group_alias_target,
    resolve_fast_chat_image_delivery, resolve_fast_chat_trigger, sanitize_fast_chat_trigger_text,
};
pub use gateway::{
    ChannelGatewayClient, ChannelPluginGateway, HostRpcClient, HostRpcSlot, RemoteChannelPlugin,
};
pub use pipeline::{ChannelRouter, ChannelRouterDeps};
pub use plugin::{ChannelError, ChannelPlugin, ChannelPluginRegistry, ChannelSendResult};
pub use remote_tool::RemotePluginToolAdapter;
pub use supervisor::{
    DiscoveredPlugin, PluginManifest, PluginSupervisor, PluginSupervisorOptions, discover_plugins,
    load_plugin_skills,
};
