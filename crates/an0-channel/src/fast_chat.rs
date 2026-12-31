use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use an0_protocol::MessageSegment;
use an0_storage::{An0Db, GroupMemberAliasRow, StateStore};
use dashmap::DashMap;
use regex::Regex;
use tracing::info;

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

pub const ALIAS_MAX_LENGTH: usize = 24;

static FORWARD_RECORD_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?:^|\n)\s*(?:【长消息分段\s*\d+/\d+】\s*\n)?\[(?:群聊的)?聊天记录\]")
});
static FORWARD_EXPANDED_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?:^|\n)\s*\[合并转发\]\s*(?:\n|$)"));
static FORWARD_MESSAGE_BLOCK_START_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^\s*(?:【长消息分段\s*\d+/\d+】\s*\n)?===\s*消息\s*1\s*==="));
static ATTACHMENT_META_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?m)^[ \t]*\[附件\d+\][^\n]*"));
static FENCED_CODE_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"```[\s\S]*?(?:```|$)"));
static URL_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)(?:https?://|www\.)[^\s<>"'`\)\]}]+"#));
static EMAIL_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}"));
static AT_PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\[@[^\]]+\]"));
static WHITESPACE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));

static JOKE_ALIAS_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(杂鱼|笨蛋|傻|蠢|菜|屑|废物|坏东西|小东西|憨|呆|笨|逊|菜鸡|弱鸡)")
});
static BAD_ALIAS_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(禁言|解禁|踢|移出|拉黑|通过|拒绝|申请|入群|加群|群管|群管理|精华|名片|头衔|谁|什么|为什么|怎么|吗|呢|是否|有没有|能不能|可不可以|帮我|你觉得|看看|查一下|查询|搜索)")
});
static ALIAS_MENTION_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\[@\d+\]"));
static ALIAS_LEAD_TRIM_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"^[：:，,。.\s"'“”‘’【】()\[\]]+"#));
static ALIAS_TRAIL_TRIM_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"[：:，,。.!！?？、；;~～\s"'“”‘’【】()\[\]]+$"#));
static ALIAS_LEAD_MEASURE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?:一个|一位|一只|一枚|这个|那个|这位|那位|个|只|位|名)\s*"));
static ALIAS_TRAIL_PARTICLE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?:吧|啦|喵|哦|呀|啊|哈|嘛|呐|噢|欸|诶|了)+$"));
static FOLLOWUP_ALIAS_RES: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        re(r"(?i)(?:我们|大家|群里|这边)?\s*(?:一般|平时|通常|都|会)?\s*(?:管|叫|喊|称呼)\s*(?:他|她|ta|这人|这个人|那人|那个人|这位|那位|对方)\s*(?:叫|叫做|称作|称为|为|作|做|成)?\s*([^，。！？!?、；;\n]{1,30})"),
        re(r"(?i)(?:他|她|ta|这人|这个人|那人|那个人|这位|那位|对方)\s*(?:一般|平时|通常)?\s*(?:叫|叫做|称作|称为|被叫|被称为)\s*([^，。！？!?、；;\n]{1,30})"),
    ]
});

pub const PURE_IMAGE_REPLY_POLICY: &str = "- 本轮当前消息只有图片，并且另有 @机器人等正常回复触发条件。把图片当作一句自然的群聊表达，默认只用 1 至 2 句简短回应；表情包优先回应它传达的情绪、梗或反应，不要逐项复述画面。\n- 用户没有提出问题时，不要称呼发送者昵称，不要猜测发送动机、现实状态或接下来要做什么，不要主动提及当前时间、作息、健康、学习或工作，更不要劝睡、说教或套用旧记忆。\n- 后台会另行生成图片记忆摘要，因此自然回复不承担归档职责；不要为了记录图片而输出客观长描述。看不懂时简短说不确定，或自然问一句即可。";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastChatTriggerResult {
    pub triggered: bool,
    pub reason: &'static str,
    pub matched_keyword: Option<String>,
    pub force_read_current_images: bool,
}

pub fn sanitize_fast_chat_trigger_text(instruction_text: &str) -> String {
    let mut text = instruction_text.trim().to_string();
    if text.is_empty() {
        return String::new();
    }

    for pat in [
        &*FORWARD_RECORD_HEADER_RE,
        &*FORWARD_EXPANDED_HEADER_RE,
        &*FORWARD_MESSAGE_BLOCK_START_RE,
    ] {
        if let Some(m) = pat.find(&text) {
            let tail = &text[m.start()..];
            let is_record = tail.contains("=== 消息")
                || tail.contains("[消息内容]")
                || tail.contains("[合并转发]")
                || tail.contains("--- 第");
            if is_record || pat.as_str().contains("合并转发") {
                text = text[..m.start()].trim().to_string();
                if text.is_empty() {
                    return String::new();
                }
            }
        }
    }

    let s = ATTACHMENT_META_LINE_RE.replace_all(&text, " ");
    let s = FENCED_CODE_BLOCK_RE.replace_all(&s, " ");
    let s = URL_TOKEN_RE.replace_all(&s, " ");
    let s = EMAIL_TOKEN_RE.replace_all(&s, " ");
    let s = AT_PLACEHOLDER_RE.replace_all(&s, " ");
    WHITESPACE_RE.replace_all(&s, " ").trim().to_string()
}

fn is_ascii_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

pub fn matches_fast_chat_keyword(text: &str, keyword: &str) -> bool {
    let kw = keyword.trim();
    if text.is_empty() || kw.is_empty() {
        return false;
    }
    let lower_text = text.to_ascii_lowercase();
    let lower_kw = kw.to_ascii_lowercase();
    let starts_ascii = lower_kw.chars().next().is_some_and(is_ascii_word_char);
    let ends_ascii = lower_kw.chars().last().is_some_and(is_ascii_word_char);
    if !starts_ascii && !ends_ascii {
        return lower_text.contains(&lower_kw);
    }

    let mut search_from = 0usize;
    while let Some(rel) = lower_text[search_from..].find(&lower_kw) {
        let start = search_from + rel;
        let end = start + lower_kw.len();
        let left_ok = !starts_ascii
            || lower_text[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !is_ascii_word_char(c));
        let right_ok = !ends_ascii
            || lower_text[end..]
                .chars()
                .next()
                .is_none_or(|c| !is_ascii_word_char(c));
        if left_ok && right_ok {
            return true;
        }
        search_from = start + lower_kw.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Suppresses third-party referential mentions like "照着诺亚刚才说的做" / "诺亚的建议不错".
pub fn is_referential_bot_keyword_mention(instruction_text: &str, keyword: &str) -> bool {
    let val = instruction_text.trim();
    let kw = keyword.trim();
    if val.is_empty() || kw.is_empty() {
        return false;
    }
    let escaped = regex::escape(kw);
    let pat = format!(
        "(?i)(?:照着|按照|根据|依照|按|听|参考).{{0,10}}{escaped}.{{0,10}}(?:说的|讲的|提的|建议|说过|讲过|提过)|{escaped}.{{0,10}}(?:(?:刚才|之前|前面|上次)?(?:说的|讲的|提的|建议的|说过的|讲过的|提过的)|说得|讲得|认为|建议(?:我|他|她|大家|我们|应该|可以|要)|的(?:建议|说法|观点|方案))"
    );
    Regex::new(&pat).is_ok_and(|r| r.is_match(val))
}

pub fn resolve_fast_chat_trigger(
    instruction_text: &str,
    mentioned_bot: bool,
    keywords: &[String],
    current_image_count: usize,
    trigger_on_image: bool,
) -> FastChatTriggerResult {
    let force_read = trigger_on_image && current_image_count > 0;
    if mentioned_bot {
        return FastChatTriggerResult {
            triggered: true,
            reason: "mentioned_bot",
            matched_keyword: None,
            force_read_current_images: force_read,
        };
    }

    let sanitized = sanitize_fast_chat_trigger_text(instruction_text);
    if sanitized.is_empty() {
        return FastChatTriggerResult {
            triggered: false,
            reason: "none",
            matched_keyword: None,
            force_read_current_images: force_read,
        };
    }

    let mut seen = HashSet::new();
    for raw_kw in keywords {
        let kw = raw_kw.trim().to_ascii_lowercase();
        if kw.is_empty() || !seen.insert(kw.clone()) {
            continue;
        }
        if matches_fast_chat_keyword(&sanitized, &kw) {
            if is_referential_bot_keyword_mention(&sanitized, &kw) {
                return FastChatTriggerResult {
                    triggered: false,
                    reason: "keyword_reference",
                    matched_keyword: Some(kw),
                    force_read_current_images: force_read,
                };
            }
            return FastChatTriggerResult {
                triggered: true,
                reason: "keyword",
                matched_keyword: Some(kw),
                force_read_current_images: force_read,
            };
        }
    }

    FastChatTriggerResult {
        triggered: false,
        reason: "none",
        matched_keyword: None,
        force_read_current_images: force_read,
    }
}

pub fn resolve_fast_chat_image_delivery(image_count: usize, direct_limit: usize) -> &'static str {
    if image_count == 0 {
        "none"
    } else if image_count <= direct_limit.max(1) {
        "direct"
    } else {
        "batch"
    }
}

/// Per-group cooldown tracker for FastChat ambient replies.
#[derive(Default)]
pub struct GroupCooldownTracker {
    last_reply: DashMap<String, Instant>,
}

impl GroupCooldownTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn allow_and_record(&self, group_id: &str, cooldown: Duration) -> bool {
        if cooldown.is_zero() {
            return true;
        }
        let now = Instant::now();
        if let Some(prev) = self.last_reply.get(group_id)
            && now.duration_since(*prev) < cooldown
        {
            return false;
        }
        self.last_reply.insert(group_id.to_string(), now);
        true
    }
}

// =========================================================================
// Group Member Alias Capture (explicit `@target` + 10m followup pronoun)
// =========================================================================

#[derive(Debug, Clone, PartialEq)]
pub struct CapturedAlias {
    pub group_id: String,
    pub target_user_id: String,
    pub alias: String,
    pub source_user_id: String,
    pub source_nickname: String,
    pub note: String,
    pub is_joke: bool,
    pub confidence: f64,
}

fn normalize_alias_text(raw: &str) -> String {
    let s = ALIAS_MENTION_RE.replace_all(raw.trim(), "");
    let s = ALIAS_LEAD_TRIM_RE.replace(&s, "");
    let s = ALIAS_TRAIL_TRIM_RE.replace(&s, "");
    let s = ALIAS_LEAD_MEASURE_RE.replace(&s, "");
    let s = ALIAS_TRAIL_PARTICLE_RE.replace(&s, "");
    let mut alias = s.trim().to_string();
    if let Some(idx) = alias.find(['，', '。', '！', '？', ',', '.', '!', '?', '、', '；', ';']) {
        alias = alias[..idx].trim().to_string();
    }
    alias
}

fn is_alias_safe(alias: &str) -> bool {
    let count = alias.chars().count();
    if count == 0 || count > ALIAS_MAX_LENGTH {
        return false;
    }
    if alias.contains("  ") || alias.contains('\n') || alias.contains('\r') {
        return false;
    }
    let lower = alias.to_ascii_lowercase();
    if lower.contains("http://") || lower.contains("https://") {
        return false;
    }
    if alias.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    !BAD_ALIAS_RE.is_match(alias)
}

pub fn extract_mentioned_non_bot_ids(segments: &[MessageSegment], bot_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    for seg in segments {
        if let MessageSegment::At { user_id, .. } = seg {
            let uid = user_id.trim();
            if uid.is_empty() || uid.eq_ignore_ascii_case("all") || uid == bot_id.trim() {
                continue;
            }
            if !out.iter().any(|x| x == uid) {
                out.push(uid.to_string());
            }
        }
    }
    out
}

pub fn normalize_segments_with_mentions(segments: &[MessageSegment], fallback: &str) -> String {
    let mut parts = Vec::new();
    for seg in segments {
        match seg {
            MessageSegment::Text { text } if !text.is_empty() => parts.push(text.clone()),
            MessageSegment::At { user_id, .. }
                if !user_id.trim().is_empty() && !user_id.eq_ignore_ascii_case("all") =>
            {
                parts.push(format!("[@{}]", user_id.trim()));
            }
            _ => {}
        }
    }
    let joined = parts.join("");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        fallback.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn extract_group_member_alias_records(
    group_id: &str,
    segments: &[MessageSegment],
    fallback_text: &str,
    source_user_id: &str,
    source_nickname: &str,
    bot_id: &str,
) -> Vec<CapturedAlias> {
    let text = normalize_segments_with_mentions(segments, fallback_text);
    if text.is_empty() {
        return Vec::new();
    }
    let targets = extract_mentioned_non_bot_ids(segments, bot_id);
    if targets.len() != 1 {
        return Vec::new();
    }
    let target = &targets[0];
    let mention = format!(r"\[@{}\]", regex::escape(target));
    let max_cap = ALIAS_MAX_LENGTH + 6;
    let specs: &[(&str, f64, String)] = &[
        (
            "explicit",
            0.85,
            format!(
                r"(?i){mention}\s*(?:的)?(?:外号|绰号|昵称|称呼|别称)\s*(?:是|叫|叫做|为|改成)?\s*([^，。！？!?、；;\n]{{1,{max_cap}}})"
            ),
        ),
        (
            "explicit",
            0.82,
            format!(
                r"(?i)(?:外号|绰号|昵称|称呼|别称)\s*(?:是|叫|叫做|为)?\s*([^，。！？!?、；;\n]{{1,{max_cap}}})\s*(?:的)?\s*{mention}"
            ),
        ),
        (
            "explicit",
            0.78,
            format!(
                r"(?i)(?:以后|之后)?\s*(?:就|都)?\s*(?:叫|喊|称呼)\s*{mention}\s*(?:为|作|做|成)?\s*([^，。！？!?、；;\n]{{1,{max_cap}}})"
            ),
        ),
        (
            "explicit",
            0.78,
            format!(
                r"(?i){mention}\s*(?:以后|之后)?\s*(?:就|都|可以)?\s*(?:叫|叫做|称作|称为|喊作)\s*([^，。！？!?、；;\n]{{1,{max_cap}}})"
            ),
        ),
        (
            "direct_is",
            0.58,
            format!(
                r"(?i)(?:这位|这个|那个|这|那|他|她|ta)?\s*{mention}\s*(?:是|就是)\s*([^，。！？!?、；;\n]{{1,{max_cap}}})"
            ),
        ),
    ];

    for (kind, conf, pat) in specs {
        let Ok(regex) = Regex::new(pat) else {
            continue;
        };
        if let Some(caps) = regex.captures(&text)
            && let Some(m) = caps.get(1)
        {
            let alias = normalize_alias_text(m.as_str());
            if !is_alias_safe(&alias) {
                continue;
            }
            let is_joke = *kind == "direct_is" || JOKE_ALIAS_RE.is_match(&alias);
            return vec![CapturedAlias {
                group_id: group_id.to_string(),
                target_user_id: target.clone(),
                alias,
                source_user_id: source_user_id.to_string(),
                source_nickname: source_nickname.to_string(),
                note: if is_joke {
                    "群内调侃称呼，不能当作事实断言".into()
                } else {
                    "群内称呼/外号记录".into()
                },
                is_joke,
                confidence: if is_joke { conf.min(0.6) } else { *conf },
            }];
        }
    }
    Vec::new()
}

fn extract_followup_alias(text: &str) -> Option<String> {
    for pat in FOLLOWUP_ALIAS_RES.iter() {
        if let Some(caps) = pat.captures(text)
            && let Some(m) = caps.get(1)
        {
            let alias = normalize_alias_text(m.as_str());
            if is_alias_safe(&alias) {
                return Some(alias);
            }
        }
    }
    None
}

pub fn alias_target_cache_key(group_id: &str, source_user_id: &str) -> String {
    format!("{group_id}:{source_user_id}")
}

pub async fn remember_group_alias_target(
    state: &StateStore,
    group_id: &str,
    source_user_id: &str,
    target_user_id: &str,
) {
    if !group_id.trim().is_empty()
        && !source_user_id.trim().is_empty()
        && !target_user_id.trim().is_empty()
    {
        state
            .set_last_alias_target(
                alias_target_cache_key(group_id, source_user_id),
                target_user_id.trim().to_string(),
            )
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn capture_and_persist_group_aliases(
    db: &An0Db,
    state: &StateStore,
    group_id: &str,
    segments: &[MessageSegment],
    plain_text: &str,
    source_user_id: &str,
    source_nickname: &str,
    bot_id: &str,
) -> Vec<CapturedAlias> {
    let mut records = extract_group_member_alias_records(
        group_id,
        segments,
        plain_text,
        source_user_id,
        source_nickname,
        bot_id,
    );

    if records.is_empty()
        && let Some(target_uid) = state
            .get_last_alias_target(&alias_target_cache_key(group_id, source_user_id))
            .await
        && let Some(alias) = extract_followup_alias(plain_text)
    {
        let is_joke = JOKE_ALIAS_RE.is_match(&alias);
        records.push(CapturedAlias {
            group_id: group_id.to_string(),
            target_user_id: target_uid,
            alias,
            source_user_id: source_user_id.to_string(),
            source_nickname: source_nickname.to_string(),
            note: if is_joke {
                "群内调侃称呼，来自上一轮称呼查询的连续指代，不能当作事实断言".into()
            } else {
                "群内称呼/外号记录，来自上一轮称呼查询的连续指代".into()
            },
            is_joke,
            confidence: if is_joke { 0.55 } else { 0.72 },
        });
    }

    for rec in &records {
        if db
            .save_group_member_alias(
                &rec.group_id,
                &rec.target_user_id,
                &rec.alias,
                &rec.source_user_id,
                &rec.source_nickname,
                &rec.note,
                rec.is_joke,
                rec.confidence,
            )
            .await
            .is_ok()
        {
            info!(
                group_id = %rec.group_id,
                target = %rec.target_user_id,
                alias = %rec.alias,
                is_joke = rec.is_joke,
                "captured group member alias"
            );
        }
    }
    records
}

pub fn format_group_alias_records(rows: &[GroupMemberAliasRow]) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push("【本群称呼记忆】".to_string());
    lines.push("以下记录来自本群公开聊天，只表示群内有人这样称呼过对方；带“调侃称呼”的记录不要当作真实身份或事实断言。".to_string());
    for (idx, r) in rows.iter().enumerate() {
        let tag = if r.is_joke { "调侃称呼" } else { "称呼/外号" };
        let src = if !r.source_nickname.is_empty() || !r.source_user_id.is_empty() {
            let name = if r.source_nickname.is_empty() {
                "用户"
            } else {
                &r.source_nickname
            };
            format!("，来源：{name}({})", r.source_user_id)
        } else {
            String::new()
        };
        let ts = if !r.updated_at.is_empty() {
            &r.updated_at
        } else {
            &r.created_at
        };
        lines.push(format!(
            "{}. QQ {} 曾被称为「{}」（{tag}{src}，更新时间：{ts}）",
            idx + 1,
            r.target_user_id,
            r.alias
        ));
    }
    lines.join("\n")
}
