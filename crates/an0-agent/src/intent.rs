use std::collections::HashSet;
use std::sync::LazyLock;

use an0_config::AppConfig;
use an0_tools::{
    MOBILE_ADMIN_DELEGATED_TOOLS, ToolPermission, ToolRegistry,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub name: String,
    pub args: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockedToolDetail {
    pub name: String,
    pub args: Value,
    pub status: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct IntentFilterOptions {
    pub has_images: bool,
    pub has_recent_images: bool,
    pub candidate_urls: Vec<String>,
    pub allow_continuation: bool,
    pub allow_task_context_continuation: bool,
    pub continuation_tools: HashSet<String>,
    pub allow_model_planned_low_risk: bool,
    pub allow_semantic_side_effects: bool,
    pub semantic_tools: HashSet<String>,
    pub semantic_confidence: f64,
    pub allow_autonomous_profile_sync: bool,
    pub explicit_draw_authorized: bool,
    pub enforce_tool_scope: bool,
    pub authorized_tool_names: HashSet<String>,
}

#[derive(Debug, Clone, Default)]
pub struct IntentFilterOutcome {
    pub tools: Vec<ToolCall>,
    pub blocked: Vec<ToolCall>,
    pub blocked_details: Vec<BlockedToolDetail>,
}

const MODEL_PLANNED_READ_ONLY_TOOLS: &[&str] = &[
    "web_fetch",
    "web_search",
    "weather",
    "system_info",
    "system_events_query",
    "shell_session",
    "workspace_list",
    "workspace_survey",
    "workspace_search",
    "workspace_read",
    "workspace_verify",
    "code_intel",
    "memory_search",
    "config_manage",
    "skill_read",
    "todo_write",
    "job_list",
    "job_output",
    "present_file",
];

const SIDE_EFFECT_TOOLS: &[&str] = &[
    "user_profile_update",
    "workspace_patch",
    "workspace_write",
    "apply_patch",
    "workspace_undo",
    "draw_image",
];

const SEMANTIC_VALIDATION_TOOLS: &[&str] = &[
    "draw_image",
    "user_profile_update",
    "shell_exec",
    "shell_session",
    "config_manage",
    "workspace_patch",
    "workspace_write",
    "apply_patch",
    "workspace_undo",
];

const SHELL_TOOLS: &[&str] = &["shell_exec", "shell_session"];

static QUOTE_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\n===\s*引用"));
static CMD_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)^\s*#(?:uc|c|pc|sc)\b\s*"));
static BOT_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^\s*(?:诺亚|noa|喏亚|诺娅)[,，。!！~～\s]+"));

static URL_RE: LazyLock<Regex> = LazyLock::new(|| re(r#"(?i)https?://[^\s<>'"，。！？、]+"#));
static TRAILING_URL_PUNCT_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"[)\]}）)】》」』”’.,，。!?！？;；:：]+$"#));
static TRAILING_URL_CLAUSE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?:怎么样|如何|好不好|行不行|对不对|是不是|有没有|能不能|可以吗|是什么|是啥|说了什么|写了什么|讲了什么|有什么|的内容|的页面|的文档|的源码|的说明|的链接|里面|里边|吗|呢|吧|啊|呀)$")
});
static TRAILING_URL_ACTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?:打开(?:一下|下)?|访问(?:一下|下)?|查看(?:一下|下)?|看看|看下|看一下|看一眼|查(?:一下|下)?|读(?:一下|下)?|读取(?:一下|下)?|分析(?:一下|下)?|总结(?:一下|下)?|概括(?:一下|下)?|解释(?:一下|下)?|确认一下|核实一下|一下|下)$")
});

static SHELL_LITERAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r#"(?i)(?:^|[\s"'“‘「『【（(：:,，。；;!?！？])(?:sudo\s+)?(?:rm|cp|mv|mkdir|touch|ln|chmod|chown|dd|kill|pkill|reboot|shutdown|mount|umount|apt(?:-get)?|dpkg|pacman|dnf|yum|zypper|snap|flatpak|git|npm|pnpm|yarn|bun|node|python3?|pip3?|cargo|rustc|go|make|bash|sh|zsh|systemctl|service|journalctl|docker|podman|pm2|grep|rg|find|ls|cat|tail|head|less|more|nmap|ip|ss|netstat|ufw|iptables|tmux|sqlite3?|curl|wget|jq|sed|awk|tar|gzip|xz|zip|unzip|rsync|ssh|scp|df|du|ps|top|free|whoami|pwd|env|xargs|tee|sort|uniq|cut|tr|wc|file|stat|smartctl|lsblk|nvme|sensors|blkid|hdparm|lscpu|lspci|lsusb|dmesg)\b|`[^`\n]+`"#)
});
static DIRECT_SHELL_EXEC_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:^|[，,。；;：:\s])(?:帮我|替我|代我|请|麻烦你?|现在|直接|继续|再|重新)?\s*(?:执行|运行|调用|输入|敲|跑(?:一下)?|试(?:一下)?)(?:一下|下)?\s*(?:命令|shell|终端|命令行|脚本)?\s*(?:`[^`\n]+`|(?:sudo\s+)?(?:rm|cp|mv|mkdir|git|npm|pnpm|cargo|node|python3?|bash|sh|systemctl|docker|grep|rg|find|ls|cat|tail|head|nmap|ip|ss|tmux|curl|wget|smartctl|lsblk|nvme|sensors)\b)")
});
static SHELL_DISCUSSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:命令|指令|脚本|shell|终端).{0,36}(?:有防护|没有防护|没(?:有)?防护|风险|危险|含义|意思|解释|分析|示例|比如|假设|正确|错误|问题|注意|安全|会不会|能不能|是否|执行后|运行后|执行会|运行会)|(?:这个|这条|上述|上面|前面|该).{0,12}(?:命令|指令|脚本).{0,24}(?:是|有|没有|怎么|为什么|能不能|会不会)|(?:危险操作|命令是否正确|路径是否有问题|不要执行|别执行|不要运行|别运行|仅作示例|举例说明|补充说明|安全提醒)")
});

static ONEBOT_CURL_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:\b(?:curl|wget)\b[\s\S]{0,400}/(?:upload_(?:group|private)_file|send_(?:group|private)_msg)\b|\b(?:upload_(?:group|private)_file|send_(?:group|private)_msg)\b|\bOneBot\b[\s\S]{0,120}(?:API|接口|上传|发送))")
});
static ONEBOT_PROBE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:\b(?:ps|pgrep|ss|netstat|lsof|docker)\b[\s\S]{0,400}\b(?:napcat|lagrange|go-?cqhttp|gocq|llonebot|onebot)\b|\b(?:napcat|lagrange|go-?cqhttp|gocq|llonebot|onebot)\b[\s\S]{0,400}\b(?:ps|pgrep|ss|netstat|lsof|docker)\b)")
});
static EXPLICIT_ONEBOT_USER_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:curl|wget|OneBot|NapCat|Lagrange|go-?cqhttp|gocq|llonebot|HTTP\s*API|接口|upload_(?:group|private)_file|send_(?:group|private)_msg|127\.0\.0\.1:\d+)")
});

static DRAW_NEGATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:不是|并不是|不是要|不是让你|别|不要|不用|无需|别给我|别再|别急着|先别)(?:再|给我|帮我|乱|自己|擅自|瞎|去|把.{0,12})?(?:画图|画画|生图|作图|做图|绘图|修图|p图|生成图|生成图片|创作图片|绘制图片|重绘|真人化|真人版|写实化|二次元转真人|动漫转真人)|(?:不是让你|不是要你|不是让你去|别给我|不要给我|不用|无需|先别|别再|别|不要)(?:帮我|给我|去)?(?:画|绘制)(?:了|啦|吧|啊|呀|哦|呗|哈|这张|那张|这图|它|这个|那个)?(?:$|[，,。；;！？!?\s])")
});
static DRAW_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:画|绘制|生成|创作|重绘|修图|改图|手办化|真人化|去水印|去二维码).{0,40}(?:图|图片|插画|头像|壁纸|表情包|立绘|你自己|你本人|自画像|诺亚|noa)?|(?:帮我|给我|请|麻烦).{0,12}(?:画|绘制|生成图片|生图|做一张图)")
});
static WEB_SEARCH_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:搜索|搜一下|查一下|查询|检索|联网|上网|最新|新闻|价格|汇率|版本|政策|公告|发布|赛程|航班|列车|节假日|放假)")
});
static IMAGE_SEARCH_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:搜图|图片搜索|(?:搜|找)(?:一下|下)?(?:一张|两张|三张|几张|[1-3]张).{1,40}(?:图|图片|照片)?|(?:有|带|附|配|发|给我看).{0,12}(?:一张|两张|三张|几张|张)?(?:相关)?(?:图|图片|照片|配图))")
});
static WEB_FETCH_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:\bfetch\b|抓一下|爬一下|打开|访问|连接|连通|读取|读一下|总结|分析|解释|看看|看下|看一下|查一下)")
});
static WEATHER_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:天气|气温|温度|降雨|下雨|下雪|台风|空气质量|带伞|预报)")
});
static SYSTEM_INFO_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:系统(?:信息|状态)|服务器(?:信息|状态)|主机(?:信息|状态)|运行状态|磁盘|硬盘|内存|CPU|负载|进程|服务状态|传感器|硬件(?:信息|状态)|温度)")
});
static LOCAL_FILE_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:/(?:root|home|etc|var|opt|usr|data|srv|tmp|mnt)\b|\.\.?/|[\w@+.-]+\.(?:rs|js|mjs|cjs|ts|tsx|jsx|json|ya?ml|toml|md|txt|log|py|sh|sql)\b|源码|代码|脚本|配置文件|目录结构|项目结构|仓库)")
});
static LOCAL_MUTATION_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:写入|写到|添加|加入|追加|修改|修复|修正|调整|改成|设置成|设为|替换|删除|删掉|移除|更新配置)")
});
static SHELL_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:执行|运行|调用|命令|shell|终端|tmux|ai-shell|git\s+(?:pull|status|diff|log|show)|cargo\s+|npm\s+|pnpm\s+|docker\s+|systemctl\s+|smartctl|lsblk|nvme|sensors|nmap|更新插件|拉取最新代码|端口|监听|占用)")
});
static MEMORY_SEARCH_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:以前说过|之前提过|历史里找|查一下历史|搜一下记忆|相关记忆|还记得|历史记忆|语义检索|之前聊过|记忆里)")
});
static PROFILE_UPDATE_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:记到|写进|写入|更新|修改|修正|纠正|提炼|同步到?).{0,16}(?:个人档案|用户档案|用户画像|个人画像|档案|画像)")
});
static AUTONOMOUS_PROFILE_FACT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:^|[，,。；;\s])(?:我(?:的)?(?:生日|出生日期|职业|工作|学校|专业|所在地|常住地|系统|设备|主力机|常用|偏好|习惯|技术栈|名字|昵称|称呼).{0,24}(?:是|为|改成|换成了|用|喜欢|习惯)|请叫我|以后叫我|叫我.{1,10}就行)")
});
static CONTINUATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^\s*(?:咳咳|嗯+|呃+|那个|那|现在|这次|刚才|前面|上面|之前|好了|可以了|行了|ok)?[,，。!！\s]*(?:现在)?(?:能不能|能|可以|可不可以)?(?:帮我|给我|麻烦你?)?(?:继续|接着|往下做|下一步|看看|看一下|帮我看看|给我看看|刷新|回读|处理|执行|查一下|读一下)(?:了吗|了没|吗|嘛|么|吧|一下|下)?[?？!！。,.，\s]*$")
});
static HARDWARE_HOWTO_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:怎么|如何|怎样).{0,14}(?:查(?:看|询)?|看|读(?:取)?|检测|检查|诊断|获取).{0,24}(?:硬盘|磁盘|smart|nvme|传感器|硬件|温度|服务器|系统)|(?:smartctl|lsblk|nvme|sensors).{0,16}(?:是什么|什么意思|怎么用|用法|教程)")
});
static SHELL_SESSION_READ_CUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:输出|回显|结果|窗口|画面|终端内容|tmux|shell|看看|看一下|读取|查看|刷新|现在)")
});
static WORKSPACE_VERIFY_CUE_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:检查|校验|验证|语法检查|diff|变更|测试)"));
static SYSTEM_EVENTS_INTENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:系统事件|运维动态|谁登录过?|登录记录|登录审计|异常登录|安全事件|安全拦截|模型冷却|模型故障|哪个模型(?:挂了|失败|报错|冷却)|容灾|熔断|服务报错|后台报错|最近.*(?:报错|错误|告警|异常|事件)|定时总结.*(?:失败|状态|记录)|events?\.db|system_events)")
});

/// Extract the primary user instruction strictly before `\n=== 引用` and strip chat command prefixes.
pub fn get_primary_user_instruction(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let before_quote = match QUOTE_SPLIT_RE.find(trimmed) {
        Some(m) => &trimmed[..m.start()],
        None => trimmed,
    };
    let s1 = CMD_PREFIX_RE.replace(before_quote, "");
    let s2 = BOT_PREFIX_RE.replace(&s1, "");
    s2.trim().to_string()
}

fn clean_extracted_url(candidate: &str) -> String {
    let mut val = TRAILING_URL_PUNCT_RE.replace(candidate, "").into_owned();
    for _ in 0..4 {
        if let Some(m) = TRAILING_URL_CLAUSE_RE.find(&val) {
            let prev = &val[..m.start()];
            if prev
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphanumeric() || "_#?=&%~/-".contains(c))
            {
                val = prev.to_string();
                continue;
            }
        }
        if let Some(m) = TRAILING_URL_ACTION_RE.find(&val) {
            let prev = &val[..m.start()];
            if prev
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphanumeric() || "_#?=&%~/-".contains(c))
            {
                val = prev.to_string();
                continue;
            }
        }
        break;
    }
    val
}

pub fn extract_urls_from_text(text: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for m in URL_RE.find_iter(text) {
        if out.len() >= limit {
            break;
        }
        let cleaned = clean_extracted_url(m.as_str());
        if cleaned.is_empty() || seen.contains(&cleaned) {
            continue;
        }
        if let Ok(parsed) = Url::parse(&cleaned)
            && matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some()
        {
            seen.insert(cleaned.clone());
            out.push(cleaned);
        }
    }
    out
}

fn normalize_comparable_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(mut parsed) = Url::parse(trimmed) {
        parsed.set_fragment(None);
        let p = parsed.path().to_string();
        if p.len() > 1 && p.ends_with('/') {
            parsed.set_path(p.trim_end_matches('/'));
        }
        parsed.to_string()
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}

pub fn is_explicit_web_fetch_url(target_url: &str, user_message: &str) -> bool {
    let target = normalize_comparable_url(target_url);
    !target.is_empty()
        && extract_urls_from_text(user_message, 10)
            .iter()
            .any(|u| normalize_comparable_url(u) == target)
}

pub fn is_explicit_web_fetch_origin(target_url: &str, user_message: &str) -> bool {
    let Ok(parsed) = Url::parse(target_url.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let origin = parsed.origin().ascii_serialization();
    extract_urls_from_text(user_message, 10).iter().any(|u| {
        Url::parse(u)
            .map(|p| p.origin().ascii_serialization() == origin)
            .unwrap_or(false)
    })
}

pub fn has_negated_draw_intent(text: &str) -> bool {
    DRAW_NEGATION_RE.is_match(text)
}

pub fn is_shell_command_discussion(text: &str) -> bool {
    let value = get_primary_user_instruction(text);
    if value.is_empty() || !SHELL_LITERAL_RE.is_match(&value) {
        return false;
    }
    if DIRECT_SHELL_EXEC_RE.is_match(&value) {
        return false;
    }
    SHELL_DISCUSSION_RE.is_match(&value)
}

pub fn is_unrequested_messaging_api_shell_call(text: &str, args: &Value) -> bool {
    let cmd = args
        .get("command")
        .or_else(|| args.get("input"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if cmd.is_empty() {
        return false;
    }
    if !ONEBOT_CURL_RE.is_match(cmd) && !ONEBOT_PROBE_RE.is_match(cmd) {
        return false;
    }
    let primary = get_primary_user_instruction(text);
    !EXPLICIT_ONEBOT_USER_RE.is_match(&primary)
}

pub fn has_explicit_image_search_intent(text: &str) -> bool {
    let val = get_primary_user_instruction(text);
    !val.is_empty() && IMAGE_SEARCH_INTENT_RE.is_match(&val)
}

pub fn is_continuation_tool_instruction(text: &str) -> bool {
    let val = get_primary_user_instruction(text);
    !val.is_empty() && CONTINUATION_RE.is_match(&val)
}

pub fn infer_autonomous_user_profile_update(text: &str) -> Option<String> {
    let val = get_primary_user_instruction(text);
    if val.is_empty() || val.contains('?') || val.contains('？') || val.chars().count() > 240 {
        return None;
    }
    if ["密码", "token", "密钥", "身份证", "银行卡", "手机号", "住址"]
        .iter()
        .any(|k| val.to_ascii_lowercase().contains(k))
    {
        return None;
    }
    if AUTONOMOUS_PROFILE_FACT_RE.is_match(&val) {
        Some(val)
    } else {
        None
    }
}

pub fn is_semantic_validation_tool(name: &str) -> bool {
    SEMANTIC_VALIDATION_TOOLS.contains(&name.trim())
}

pub fn should_semantically_validate_candidates(tools: &[String], has_images: bool) -> bool {
    tools.iter().any(|t| is_semantic_validation_tool(t))
        || (has_images && tools.iter().any(|t| t == "draw_image"))
}

/// Layer 1 + Layer 2: Resolve enabled tools for a mobile turn (fail-closed feature flags + role whitelist).
pub fn enabled_tools_for_mobile(
    cfg: &AppConfig,
    registry: &ToolRegistry,
    is_admin: bool,
    allow_draw: bool,
) -> Vec<String> {
    let feat = &cfg.models.features;
    let mut out = Vec::new();
    let mut push_if = |name: &str, cond: bool| {
        if cond && registry.has(name) {
            if let Some(t) = registry.get(name)
                && t.permission() == ToolPermission::Master
                && (!is_admin
                    || (!MOBILE_ADMIN_DELEGATED_TOOLS.contains(&name)
                        && !name.starts_with("mcp__")))
            {
                return;
            }
            if !out.iter().any(|s: &String| s == name) {
                out.push(name.to_string());
            }
        }
    };

    push_if("web_search", feat.enable_web_search);
    push_if("weather", feat.weather_api_key.is_some() || feat.openweathermap_api_key.is_some());
    // Always available: runs Hybrid Vector+FTS5 when vector memory is enabled, or FTS5-only fallback.
    push_if("memory_search", true);
    push_if("user_profile_update", true);
    push_if("draw_image", allow_draw && feat.enable_ai_draw);
    push_if("skill_read", true);
    push_if("todo_write", true);

    if is_admin {
        push_if("web_fetch", feat.enable_web_fetch || feat.enable_web_search);
        push_if("system_info", true);
        push_if("system_events_query", true);
        push_if("config_manage", true);
        push_if("workspace_list", true);
        push_if("workspace_survey", true);
        push_if("workspace_search", true);
        push_if("workspace_read", true);
        push_if("workspace_patch", true);
        push_if("workspace_write", true);
        push_if("apply_patch", true);
        push_if("workspace_undo", true);
        push_if("workspace_verify", true);
        push_if("code_intel", true);
        push_if("present_file", true);
        push_if("enter_worktree", true);
        push_if("exit_worktree", true);
        push_if("shell_exec", feat.enable_shell_exec);
        push_if("shell_session", feat.enable_shell_session);
        push_if("job_list", feat.enable_shell_exec);
        push_if("job_output", feat.enable_shell_exec);
        push_if("job_kill", feat.enable_shell_exec);
        push_if("subagent_explore", feat.agent_subagent_enabled);
        push_if("schedule_create", feat.agent_schedule_enabled);
        push_if("schedule_list", feat.agent_schedule_enabled);
        push_if("schedule_edit", feat.agent_schedule_enabled);
        push_if("schedule_delete", feat.agent_schedule_enabled);
        push_if("goal_create", true);
        push_if("goal_list", true);
        push_if("goal_resume", true);
        push_if("goal_cancel", true);
        push_if("lesson_propose", true);
        push_if("lesson_list", true);
        push_if("lesson_review", true);

        if feat.agent_mcp_enabled {
            let mcp_names: Vec<String> = registry
                .tool_names()
                .into_iter()
                .filter(|n| n.starts_with("mcp__"))
                .collect();
            for mcp_name in mcp_names {
                push_if(&mcp_name, true);
            }
        }
    }
    out
}

pub fn select_tool_candidates(
    enabled_tools: &[String],
    text: &str,
    urls: &[String],
    has_images: bool,
    allow_continuation: bool,
    continuation_tools: &[String],
) -> Vec<String> {
    let enabled: HashSet<&str> = enabled_tools.iter().map(String::as_str).collect();
    let primary = get_primary_user_instruction(text);
    let shell_discussion = is_shell_command_discussion(&primary);
    let mut selected: Vec<String> = Vec::new();
    let mut add = |names: &[&str]| {
        for &n in names {
            if !enabled.contains(n) {
                continue;
            }
            if shell_discussion && SHELL_TOOLS.contains(&n) {
                continue;
            }
            if !selected.iter().any(|s| s == n) {
                selected.push(n.to_string());
            }
        }
    };

    if allow_continuation && is_continuation_tool_instruction(&primary) {
        let refs: Vec<&str> = continuation_tools.iter().map(String::as_str).collect();
        add(&refs);
    }
    if WEATHER_INTENT_RE.is_match(&primary) {
        add(&["weather"]);
    }
    if WEB_SEARCH_INTENT_RE.is_match(&primary) || IMAGE_SEARCH_INTENT_RE.is_match(&primary) {
        add(&["web_search", "web_fetch"]);
    }
    if !urls.is_empty() && WEB_FETCH_INTENT_RE.is_match(&primary) {
        add(&["web_fetch"]);
    }
    if !HARDWARE_HOWTO_RE.is_match(&primary) && SYSTEM_INFO_INTENT_RE.is_match(&primary) {
        add(&["system_info", "system_events_query", "shell_exec", "shell_session"]);
    }
    if SYSTEM_EVENTS_INTENT_RE.is_match(&primary) {
        add(&["system_events_query", "system_info"]);
    }
    if LOCAL_FILE_INTENT_RE.is_match(&primary) {
        add(&[
            "workspace_survey",
            "workspace_list",
            "workspace_search",
            "workspace_read",
            "shell_exec",
        ]);
    }
    if LOCAL_MUTATION_INTENT_RE.is_match(&primary) && LOCAL_FILE_INTENT_RE.is_match(&primary) {
        add(&[
            "workspace_read",
            "workspace_patch",
            "workspace_write",
            "apply_patch",
            "workspace_verify",
            "config_manage",
            "shell_exec",
        ]);
    }
    if !shell_discussion && !HARDWARE_HOWTO_RE.is_match(&primary) && SHELL_INTENT_RE.is_match(&primary) {
        add(&["shell_exec", "shell_session"]);
    }
    if !has_negated_draw_intent(&primary) && (DRAW_INTENT_RE.is_match(&primary) || (has_images && primary.contains("重绘"))) {
        add(&["draw_image"]);
    }
    if MEMORY_SEARCH_INTENT_RE.is_match(&primary) {
        add(&["memory_search"]);
    }
    if PROFILE_UPDATE_INTENT_RE.is_match(&primary) || infer_autonomous_user_profile_update(&primary).is_some() {
        add(&["user_profile_update"]);
    }
    selected
}

fn has_model_planned_low_risk_evidence(
    call: &ToolCall,
    instruction: &str,
    opts: &IntentFilterOptions,
) -> bool {
    if !opts.allow_model_planned_low_risk {
        return false;
    }
    if !MODEL_PLANNED_READ_ONLY_TOOLS.contains(&call.name.as_str()) {
        return false;
    }
    match call.name.as_str() {
        "web_search" => {
            let img_cnt = call
                .args
                .get("image_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            img_cnt == 0 || has_explicit_image_search_intent(instruction)
        }
        "config_manage" => {
            !call
                .args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("update")
        }
        "workspace_verify" => {
            opts.allow_continuation
                || LOCAL_MUTATION_INTENT_RE.is_match(instruction)
                || WORKSPACE_VERIFY_CUE_RE.is_match(instruction)
        }
        "shell_session" => {
            let action = call
                .args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            matches!(action.as_str(), "read" | "status")
                && SHELL_SESSION_READ_CUE_RE.is_match(instruction)
        }
        "web_fetch" => {
            let mut urls = extract_urls_from_text(instruction, 10);
            urls.extend(opts.candidate_urls.iter().cloned());
            if urls.is_empty() {
                return false;
            }
            let req_url = call
                .args
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if req_url.is_empty() {
                return true;
            }
            let norm_req = normalize_comparable_url(req_url);
            urls.iter().any(|u| normalize_comparable_url(u) == norm_req)
        }
        _ => true,
    }
}

pub fn is_explicit_tool_intent(
    tool_name: &str,
    instruction: &str,
    args: &Value,
    opts: &IntentFilterOptions,
) -> bool {
    match tool_name {
        "draw_image" => !has_negated_draw_intent(instruction) && DRAW_INTENT_RE.is_match(instruction),
        "shell_exec" | "shell_session" => {
            !is_unrequested_messaging_api_shell_call(instruction, args)
                && !is_shell_command_discussion(instruction)
                && !HARDWARE_HOWTO_RE.is_match(instruction)
                && (SHELL_INTENT_RE.is_match(instruction)
                    || LOCAL_FILE_INTENT_RE.is_match(instruction)
                    || SYSTEM_INFO_INTENT_RE.is_match(instruction))
        }
        "config_manage" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("");
            if action == "update" {
                LOCAL_MUTATION_INTENT_RE.is_match(instruction)
            } else {
                LOCAL_FILE_INTENT_RE.is_match(instruction)
                    || LOCAL_MUTATION_INTENT_RE.is_match(instruction)
            }
        }
        "workspace_list" | "workspace_survey" | "workspace_search" | "workspace_read" => {
            LOCAL_FILE_INTENT_RE.is_match(instruction)
        }
        "workspace_patch" | "workspace_write" | "apply_patch" => {
            LOCAL_MUTATION_INTENT_RE.is_match(instruction)
        }
        "skill_read" | "todo_write" => true,
        "workspace_verify" => {
            opts.allow_continuation && LOCAL_MUTATION_INTENT_RE.is_match(instruction)
        }
        "web_fetch" => {
            let has_url = !extract_urls_from_text(instruction, 10).is_empty()
                || !opts.candidate_urls.is_empty();
            has_url && WEB_FETCH_INTENT_RE.is_match(instruction)
        }
        "web_search" => {
            let img_cnt = args.get("image_count").and_then(Value::as_u64).unwrap_or(0);
            (WEB_SEARCH_INTENT_RE.is_match(instruction)
                || IMAGE_SEARCH_INTENT_RE.is_match(instruction))
                && (img_cnt == 0 || has_explicit_image_search_intent(instruction))
        }
        "weather" => WEATHER_INTENT_RE.is_match(instruction),
        "system_info" => {
            !HARDWARE_HOWTO_RE.is_match(instruction) && SYSTEM_INFO_INTENT_RE.is_match(instruction)
        }
        "system_events_query" => {
            SYSTEM_EVENTS_INTENT_RE.is_match(instruction)
                || (!HARDWARE_HOWTO_RE.is_match(instruction)
                    && SYSTEM_INFO_INTENT_RE.is_match(instruction))
        }
        "memory_search" => MEMORY_SEARCH_INTENT_RE.is_match(instruction),
        "user_profile_update" => {
            PROFILE_UPDATE_INTENT_RE.is_match(instruction)
                || (opts.allow_autonomous_profile_sync
                    && infer_autonomous_user_profile_update(instruction).is_some())
        }
        _ => true,
    }
}

/// Layer 3 + Layer 4: Filter planned tool calls against scope, negation, discussion, and explicit intent.
pub fn filter_tool_calls_by_intent(
    calls: &[ToolCall],
    text: &str,
    opts: &IntentFilterOptions,
) -> IntentFilterOutcome {
    let mut out = IntentFilterOutcome::default();
    let instruction = get_primary_user_instruction(text);
    let allow_cont = opts.allow_continuation
        && (is_continuation_tool_instruction(&instruction) || opts.allow_task_context_continuation);
    let shell_discussion = is_shell_command_discussion(&instruction);
    let semantic_auth = opts.allow_semantic_side_effects && opts.semantic_confidence >= 0.72;

    let mut block = |call: &ToolCall, reason: &str| {
        out.blocked.push(call.clone());
        out.blocked_details.push(BlockedToolDetail {
            name: call.name.clone(),
            args: call.args.clone(),
            status: "blocked".into(),
            reason: reason.into(),
        });
    };

    for call in calls {
        if call.name.trim().is_empty() {
            continue;
        }
        // Layer 3 (Redline #1): Scope check
        if opts.enforce_tool_scope && !opts.authorized_tool_names.contains(&call.name) {
            block(call, "out_of_scope");
            continue;
        }
        // Shell command discussion hard-block
        if shell_discussion && SHELL_TOOLS.contains(&call.name.as_str()) {
            block(call, "command_discussion");
            continue;
        }
        // Anti-OneBot curl bypass hard-block
        if SHELL_TOOLS.contains(&call.name.as_str())
            && is_unrequested_messaging_api_shell_call(&instruction, &call.args)
        {
            block(call, "unrequested_messaging_api");
            continue;
        }
        // Draw negation hard-block (overrides explicit_draw_authorized!)
        if call.name == "draw_image" && has_negated_draw_intent(&instruction) {
            block(call, "intent_not_authorized");
            continue;
        }
        if call.name == "draw_image" && opts.explicit_draw_authorized {
            out.tools.push(call.clone());
            continue;
        }
        if semantic_auth
            && opts.semantic_tools.contains(&call.name)
            && is_semantic_validation_tool(&call.name)
        {
            out.tools.push(call.clone());
            continue;
        }
        if !is_explicit_tool_intent(&call.name, &instruction, &call.args, opts) {
            if allow_cont
                && opts.continuation_tools.contains(&call.name)
                && !SIDE_EFFECT_TOOLS.contains(&call.name.as_str())
                && !SHELL_TOOLS.contains(&call.name.as_str())
            {
                out.tools.push(call.clone());
                continue;
            }
            if has_model_planned_low_risk_evidence(call, &instruction, opts) {
                out.tools.push(call.clone());
                continue;
            }
            block(call, "intent_not_authorized");
            continue;
        }
        out.tools.push(call.clone());
    }
    out
}
