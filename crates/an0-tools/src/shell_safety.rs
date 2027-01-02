use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use an0_config::RuntimePaths;
use regex::Regex;
use serde_json::Value;

use crate::file_access::normalize_lexically;
use crate::protocol::ToolRisk;

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

#[derive(Debug, Clone)]
pub struct RuntimeRootHints {
    pub bot_root: PathBuf,
    pub plugins_root: PathBuf,
    pub plugin_root: PathBuf,
}

impl RuntimeRootHints {
    pub fn from_paths(paths: &RuntimePaths) -> Self {
        let plugin_root = normalize_lexically(&paths.root_dir);
        let parent = plugin_root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| plugin_root.clone());
        let parent_is_plugins = parent
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("plugins"));
        let (plugins_root, bot_root) = if parent_is_plugins {
            let bot = parent
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| parent.clone());
            (parent, bot)
        } else {
            (plugin_root.join("plugins"), plugin_root.clone())
        };
        Self {
            bot_root: normalize_lexically(&bot_root),
            plugins_root: normalize_lexically(&plugins_root),
            plugin_root,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExpectedDirectory {
    pub expected_directory: Option<PathBuf>,
    pub reason: String,
    pub allow_inside: bool,
    pub roots: RuntimeRootHints,
}

static EXPLICIT_PLUGIN_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)\ban0\b"),
        re(r"(?i)plugins/an0"),
        re(r"(?i)ai-plugin"),
        re(r"(?i)plugins/ai-plugin"),
        re(r"(?i)(?:当前|这个|本|ai).{0,8}插件"),
    ]
});
static ALL_PLUGINS_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)机器人根目录.{0,8}(?:插件目录|plugins)"),
        re(r"(?i)(?:所有|全部|全体).{0,8}(?:插件|plugins)"),
        re(r"(?i)(?:云崽|yunzai).{0,8}(?:plugins|插件目录)"),
        re(r"(?i)/plugins(?:\s|$|/)"),
    ]
});
static BOT_ROOT_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)(?:机器人|云崽|yunzai).{0,8}(?:根目录|主目录|目录|root)"),
        re(r"(?i)/root/yunzai(?:\s|$|/)"),
    ]
});
static GENERIC_PLUGIN_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)插件(?:根目录|目录|仓库)"),
        re(r"(?i)(?:更新|拉取|pull).{0,12}插件"),
        re(r"(?i)插件.{0,12}(?:更新|拉取|pull)"),
    ]
});

pub fn infer_expected_directory(user_message: &str, paths: &RuntimePaths) -> ExpectedDirectory {
    let roots = RuntimeRootHints::from_paths(paths);
    let lower = user_message.to_lowercase();

    if EXPLICIT_PLUGIN_RES.iter().any(|r| r.is_match(&lower)) {
        return ExpectedDirectory {
            expected_directory: Some(roots.plugin_root.clone()),
            reason: "用户指向当前 AN0 插件根目录。".into(),
            allow_inside: true,
            roots,
        };
    }
    if ALL_PLUGINS_RES.iter().any(|r| r.is_match(&lower)) {
        return ExpectedDirectory {
            expected_directory: Some(roots.plugins_root.clone()),
            reason: "用户指向机器人根目录的插件目录/所有插件目录。".into(),
            allow_inside: false,
            roots,
        };
    }
    if BOT_ROOT_RES.iter().any(|r| r.is_match(&lower)) {
        return ExpectedDirectory {
            expected_directory: Some(roots.bot_root.clone()),
            reason: "用户指向机器人根目录。".into(),
            allow_inside: false,
            roots,
        };
    }
    if GENERIC_PLUGIN_RES.iter().any(|r| r.is_match(&lower)) {
        return ExpectedDirectory {
            expected_directory: Some(roots.plugin_root.clone()),
            reason: "用户指向当前 AN0 插件根目录。".into(),
            allow_inside: true,
            roots,
        };
    }
    ExpectedDirectory {
        expected_directory: None,
        reason: String::new(),
        allow_inside: false,
        roots,
    }
}

static MUTATING_COMMAND_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)\bgit\s+(?:pull|reset|checkout|clean|merge|rebase|commit|push|stash|submodule\s+update)\b"),
        re(r"(?i)\b(?:npm|pnpm|yarn|bun|cargo)\s+(?:install|i|add|remove|update|upgrade|run|start|dev|build|deploy)\b"),
        re(r"(?i)\b(?:pip|pip3|python\s+-m\s+pip)\s+install\b"),
        re(r"(?i)\b(?:apt|apt-get|dnf|yum|pacman|apk)\s+(?:install|remove|upgrade|update)\b"),
        re(r"(?i)\b(?:rm|mv|cp|chmod|chown|ln|mkdir|touch|truncate)\b"),
        re(r"(?i)\b(?:sed\s+-i|perl\s+-pi|tee\s+-a?)\b"),
        re(r"(?:^|[^<])>{1,2}\s*[^&\s]"),
        re(r"(?i)\b(?:docker|docker-compose|podman|systemctl|service|pm2)\s+"),
    ]
});

pub fn command_needs_directory_guard(command: &str) -> bool {
    let trimmed = command.trim();
    !trimmed.is_empty() && MUTATING_COMMAND_RES.iter().any(|r| r.is_match(trimmed))
}

static GIT_C_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)\bgit\s+-C\s+((?:"[^"]+")|(?:'[^']+')|[^\s;&|]+)\s+"#));
static LEADING_CD_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?i)^\s*cd\s+((?:"[^"]+")|(?:'[^']+')|[^\s;&|]+)\s*(?:&&|;|\n)"#));
static EXPLICIT_CD_OR_GIT_C_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\b(?:cd\s+|git\s+-C\s+)"));

fn strip_quotes(raw: &str) -> &str {
    raw.trim().trim_matches(|c| c == '\'' || c == '"')
}

fn resolve_command_dir(raw_dir: &str, base: &Path) -> PathBuf {
    let clean = strip_quotes(raw_dir);
    let p = Path::new(clean);
    if p.is_absolute() {
        normalize_lexically(p)
    } else {
        normalize_lexically(&base.join(p))
    }
}

pub fn infer_command_effective_directory(command: &str, current_directory: &Path) -> PathBuf {
    let base = normalize_lexically(current_directory);
    if let Some(cap) = GIT_C_RE.captures(command)
        && let Some(m) = cap.get(1)
    {
        return resolve_command_dir(m.as_str(), &base);
    }
    if let Some(cap) = LEADING_CD_RE.captures(command)
        && let Some(m) = cap.get(1)
    {
        return resolve_command_dir(m.as_str(), &base);
    }
    base
}

fn matches_expected_directory(actual: &Path, expected: &Path, allow_inside: bool) -> bool {
    let a = normalize_lexically(actual);
    let e = normalize_lexically(expected);
    a == e || (allow_inside && a.starts_with(&e))
}

#[derive(Debug, Clone)]
pub struct ResolvedWorkingDirectory {
    pub directory: PathBuf,
    pub current_directory: PathBuf,
    pub effective_directory: PathBuf,
    pub expected_directory: Option<PathBuf>,
    pub expected_reason: String,
    pub allow_inside: bool,
    pub auto_selected: bool,
    pub auto_selection_reason: String,
}

pub fn resolve_shell_working_directory(
    cwd: Option<&str>,
    current_directory: &Path,
    paths: &RuntimePaths,
    command: &str,
    user_message: &str,
) -> ResolvedWorkingDirectory {
    let requested = cwd.map(str::trim).unwrap_or("");
    let current = normalize_lexically(current_directory);
    let directory = if requested.is_empty() {
        current
    } else {
        resolve_command_dir(requested, &current)
    };
    let expected = infer_expected_directory(user_message, paths);
    let effective = infer_command_effective_directory(command, &directory);
    let has_explicit_cmd_dir = effective != directory || EXPLICIT_CD_OR_GIT_C_RE.is_match(command);
    let auto_selected = requested.is_empty()
        && !has_explicit_cmd_dir
        && expected.expected_directory.as_ref().is_some_and(|exp| {
            exp.exists() && !matches_expected_directory(&directory, exp, expected.allow_inside)
        });
    let chosen_dir = if auto_selected {
        expected
            .expected_directory
            .clone()
            .unwrap_or_else(|| directory.clone())
    } else {
        directory.clone()
    };
    let auto_selection_reason = if auto_selected {
        format!("已根据用户目标自动选择工作目录：{}", chosen_dir.display())
    } else {
        String::new()
    };
    ResolvedWorkingDirectory {
        effective_directory: if auto_selected {
            chosen_dir.clone()
        } else {
            effective
        },
        directory: chosen_dir,
        current_directory: directory,
        expected_directory: expected.expected_directory,
        expected_reason: expected.reason,
        allow_inside: expected.allow_inside,
        auto_selected,
        auto_selection_reason,
    }
}

#[derive(Debug, Clone)]
pub struct DirectorySafetyReport {
    pub ok: bool,
    pub checked: bool,
    pub safety_blocked: bool,
    pub current_directory: PathBuf,
    pub effective_directory: PathBuf,
    pub expected_directory: Option<PathBuf>,
    pub expected_reason: String,
    pub allow_inside: bool,
    pub reason: String,
    pub auto_selected: bool,
    pub auto_selected_directory: Option<PathBuf>,
    pub auto_selection_reason: String,
}

pub fn validate_shell_directory_safety(
    command: &str,
    cwd: &Path,
    user_message: &str,
    paths: &RuntimePaths,
    tool_name: &str,
) -> DirectorySafetyReport {
    let current_directory = normalize_lexically(cwd);
    let effective_directory = infer_command_effective_directory(command, &current_directory);
    let expected = infer_expected_directory(user_message, paths);
    let needs_guard = command_needs_directory_guard(command);

    let Some(exp_dir) = expected.expected_directory.clone() else {
        return DirectorySafetyReport {
            ok: true,
            checked: needs_guard,
            safety_blocked: false,
            current_directory,
            effective_directory,
            expected_directory: None,
            expected_reason: expected.reason,
            allow_inside: expected.allow_inside,
            reason: String::new(),
            auto_selected: false,
            auto_selected_directory: None,
            auto_selection_reason: String::new(),
        };
    };

    if !needs_guard {
        return DirectorySafetyReport {
            ok: true,
            checked: false,
            safety_blocked: false,
            current_directory,
            effective_directory,
            expected_directory: Some(exp_dir),
            expected_reason: expected.reason,
            allow_inside: expected.allow_inside,
            reason: String::new(),
            auto_selected: false,
            auto_selected_directory: None,
            auto_selection_reason: String::new(),
        };
    }

    if !exp_dir.exists() {
        return DirectorySafetyReport {
            ok: false,
            checked: true,
            safety_blocked: true,
            current_directory,
            effective_directory,
            expected_directory: Some(exp_dir.clone()),
            expected_reason: expected.reason,
            allow_inside: expected.allow_inside,
            reason: format!("目录安全检查未通过：期望目录不存在（{}）。", exp_dir.display()),
            auto_selected: false,
            auto_selected_directory: None,
            auto_selection_reason: String::new(),
        };
    }

    if !matches_expected_directory(&effective_directory, &exp_dir, expected.allow_inside) {
        return DirectorySafetyReport {
            ok: false,
            checked: true,
            safety_blocked: true,
            current_directory,
            effective_directory,
            expected_directory: Some(exp_dir),
            expected_reason: expected.reason,
            allow_inside: expected.allow_inside,
            reason: format!(
                "目录安全检查未通过：{tool_name} 准备执行会改动状态的命令，但当前/生效目录不在期望目录内。"
            ),
            auto_selected: false,
            auto_selected_directory: None,
            auto_selection_reason: String::new(),
        };
    }

    DirectorySafetyReport {
        ok: true,
        checked: true,
        safety_blocked: false,
        current_directory,
        effective_directory,
        expected_directory: Some(exp_dir),
        expected_reason: expected.reason,
        allow_inside: expected.allow_inside,
        reason: String::new(),
        auto_selected: false,
        auto_selected_directory: None,
        auto_selection_reason: String::new(),
    }
}

// =========================================================================
// Risk Classification & Read-Only Hardware Diagnostic Tokenizer
// =========================================================================

const SMARTCTL_NO_ARG_LONG: &[&str] = &[
    "--scan",
    "--scan-open",
    "--info",
    "--health",
    "--capabilities",
    "--attributes",
    "--all",
    "--xall",
    "--json",
    "--version",
    "--help",
    "--identify",
    "--devstat",
];
const SMARTCTL_VALUE_LONG: &[&str] = &[
    "--log",
    "--device",
    "--nocheck",
    "--format",
    "--quietmode",
    "--vendorattribute",
    "--get",
    "--json",
    "--tolerance",
];
const SMARTCTL_READ_LONG: &[&str] = &[
    "--scan",
    "--scan-open",
    "--info",
    "--health",
    "--capabilities",
    "--attributes",
    "--all",
    "--xall",
    "--version",
    "--help",
    "--identify",
    "--devstat",
    "--log",
    "--get",
];
const SMARTCTL_NO_ARG_SHORT: &[char] = &['a', 'A', 'c', 'H', 'i', 'I', 'j', 'V', 'x', 'h'];
const SMARTCTL_VALUE_SHORT: &[char] = &['d', 'l', 'n', 'f', 'q', 'v', 'g', 'T'];
const SMARTCTL_READ_SHORT: &[char] = &['a', 'A', 'c', 'H', 'i', 'I', 'V', 'x', 'h', 'l', 'g'];
const NVME_READ_SUBCOMMANDS: &[&str] = &[
    "list",
    "list-subsys",
    "id-ctrl",
    "id-ns",
    "smart-log",
    "smart-log-add",
    "error-log",
    "fw-log",
    "show-regs",
    "version",
];
const SENSORS_NO_ARG_FLAGS: &[&str] = &[
    "-f",
    "--fahrenheit",
    "-A",
    "--no-adapter",
    "-u",
    "-j",
    "-v",
    "--version",
    "-h",
    "--help",
    "--bus-list",
];

static SAFE_ENV_ASSIGN_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(?:LC_ALL|LANG|TZ)=[A-Za-z0-9._/@:+-]+$"));
static SAFE_DEV_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^/dev/[A-Za-z0-9._/-]+$"));
static SAFE_SENSOR_CHIP_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[A-Za-z0-9_.*-]+$"));
static SAFE_SMART_VAL_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[A-Za-z0-9_,.:+-]+$"));
static SAFE_NVME_NUM_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^(?:0x[0-9a-f]+|\d+)$"));
static SAFE_NVME_EQ_NUM_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^--(?:namespace-id|log-entries)=(?:0x[0-9a-f]+|\d+)$"));

fn tokenize_simple_shell_segment(segment: &str) -> Option<Vec<String>> {
    let text = segment.trim();
    if text.is_empty()
        || text
            .chars()
            .any(|c| matches!(c, '\r' | '\n' | '\0' | '`' | '$' | '<' | '>' | '&' | '|' | ';'))
    {
        return None;
    }
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in text.chars() {
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                return None;
            }
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '\\' {
            return None;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            continue;
        }
        if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            continue;
        }
        current.push(ch);
    }
    if quote.is_some() {
        return None;
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens)
    }
}

fn is_safe_dev_path(val: &str) -> bool {
    SAFE_DEV_PATH_RE.is_match(val) && !val.contains("..")
}

pub fn is_read_only_hardware_diagnostic_segment(segment: &str) -> bool {
    let Some(tokens) = tokenize_simple_shell_segment(segment) else {
        return false;
    };
    let mut index = 0usize;
    while index < tokens.len() {
        let token = tokens[index].as_str();
        if token == "sudo" {
            index += 1;
            if tokens.get(index).map(String::as_str) == Some("-n") {
                index += 1;
            }
            if tokens.get(index).map(String::as_str) == Some("--") {
                index += 1;
            }
            continue;
        }
        if token == "env" {
            index += 1;
            while index < tokens.len() && SAFE_ENV_ASSIGN_RE.is_match(&tokens[index]) {
                index += 1;
            }
            continue;
        }
        if SAFE_ENV_ASSIGN_RE.is_match(token) {
            index += 1;
            continue;
        }
        break;
    }
    if index >= tokens.len() {
        return false;
    }
    let raw_cmd = tokens[index].as_str();
    let command = raw_cmd
        .strip_prefix("/usr/sbin/")
        .or_else(|| raw_cmd.strip_prefix("/usr/bin/"))
        .or_else(|| raw_cmd.strip_prefix("/sbin/"))
        .or_else(|| raw_cmd.strip_prefix("/bin/"))
        .unwrap_or(raw_cmd)
        .to_ascii_lowercase();
    let args = &tokens[index + 1..];

    if command == "sensors" {
        for arg in args {
            if arg == "-s" || arg == "--set" {
                return false;
            }
            if arg.starts_with('-') {
                if !SENSORS_NO_ARG_FLAGS.contains(&arg.as_str()) {
                    return false;
                }
            } else if !SAFE_SENSOR_CHIP_RE.is_match(arg) {
                return false;
            }
        }
        return true;
    }

    if command == "nvme" {
        if args.is_empty() {
            return false;
        }
        let sub = args[0].to_ascii_lowercase();
        if !NVME_READ_SUBCOMMANDS.contains(&sub.as_str()) {
            return false;
        }
        let mut i = 1usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "-b"
                || arg == "--raw-binary"
                || arg == "--output-file"
                || arg.starts_with("--output-file=")
            {
                return false;
            }
            if matches!(
                arg,
                "-H" | "--human-readable"
                    | "-v"
                    | "--verbose"
                    | "-x"
                    | "--retain-async-event"
                    | "-h"
                    | "--help"
            ) {
                i += 1;
                continue;
            }
            if arg == "-o" || arg == "--output-format" {
                i += 1;
                let Some(val) = args.get(i) else {
                    return false;
                };
                if !val.eq_ignore_ascii_case("normal") && !val.eq_ignore_ascii_case("json") {
                    return false;
                }
                i += 1;
                continue;
            }
            if let Some(val) = arg.strip_prefix("--output-format=") {
                if !val.eq_ignore_ascii_case("normal") && !val.eq_ignore_ascii_case("json") {
                    return false;
                }
                i += 1;
                continue;
            }
            if arg == "-n" || arg == "--namespace-id" || arg == "-e" || arg == "--log-entries" {
                i += 1;
                let Some(val) = args.get(i) else {
                    return false;
                };
                if !SAFE_NVME_NUM_RE.is_match(val) {
                    return false;
                }
                i += 1;
                continue;
            }
            if SAFE_NVME_EQ_NUM_RE.is_match(arg) {
                i += 1;
                continue;
            }
            if arg.starts_with('-') {
                return false;
            }
            if !is_safe_dev_path(arg) {
                return false;
            }
            i += 1;
        }
        return true;
    }

    if command == "smartctl" {
        if args.is_empty() {
            return false;
        }
        let mut has_read_flag = false;
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg.starts_with("--") {
                if let Some((flag, val)) = arg.split_once('=') {
                    if !SMARTCTL_VALUE_LONG.contains(&flag)
                        || val.is_empty()
                        || !SAFE_SMART_VAL_RE.is_match(val)
                    {
                        return false;
                    }
                    if SMARTCTL_READ_LONG.contains(&flag) {
                        has_read_flag = true;
                    }
                } else if SMARTCTL_NO_ARG_LONG.contains(&arg) {
                    if SMARTCTL_READ_LONG.contains(&arg) {
                        has_read_flag = true;
                    }
                } else if SMARTCTL_VALUE_LONG.contains(&arg) {
                    i += 1;
                    let Some(val) = args.get(i) else {
                        return false;
                    };
                    if val.is_empty() || !SAFE_SMART_VAL_RE.is_match(val) {
                        return false;
                    }
                    if SMARTCTL_READ_LONG.contains(&arg) {
                        has_read_flag = true;
                    }
                } else {
                    return false;
                }
                i += 1;
                continue;
            }
            if let Some(flags) = arg.strip_prefix('-')
                && !flags.is_empty()
            {
                let chars: Vec<char> = flags.chars().collect();
                for (j, &ch) in chars.iter().enumerate() {
                    if SMARTCTL_NO_ARG_SHORT.contains(&ch) {
                        if SMARTCTL_READ_SHORT.contains(&ch) {
                            has_read_flag = true;
                        }
                    } else if SMARTCTL_VALUE_SHORT.contains(&ch) {
                        let inline_val: String = chars[j + 1..].iter().collect();
                        let val_owned = if !inline_val.is_empty() {
                            inline_val
                        } else {
                            i += 1;
                            let Some(next) = args.get(i) else {
                                return false;
                            };
                            next.clone()
                        };
                        if val_owned.is_empty() || !SAFE_SMART_VAL_RE.is_match(&val_owned) {
                            return false;
                        }
                        if SMARTCTL_READ_SHORT.contains(&ch) {
                            has_read_flag = true;
                        }
                        break;
                    } else {
                        return false;
                    }
                }
                i += 1;
                continue;
            }
            if !is_safe_dev_path(arg) {
                return false;
            }
            i += 1;
        }
        return has_read_flag;
    }

    false
}

static ABS_CMD_PREFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(^|[;&|]\s*)((?:(?:sudo|command|nohup)\s+)*(?:env\s+(?:\w+=\S+\s+)*)?)(?:/[A-Za-z0-9._+-]+)+/([A-Za-z0-9._+-]+)")
});
static DYNAMIC_SHELL_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)(?:^|[;&|]\s*)(?:(?:sudo|command|nohup)\s+)*(?:env\s+(?:\w+=\S+\s+)*)?(?:bash|sh|zsh|dash|fish|ksh)\s+(?:-[^\s]*c\b|[^;&|\s]+(?:\s|$))"),
        re(r"(?i)(?:^|[;&|]\s*)(?:(?:sudo|command|nohup)\s+)*(?:env\s+(?:\w+=\S+\s+)*)?(?:python(?:\d+(?:\.\d+)*)?|node|ruby|perl|php)\s+-(?:c|e)\b"),
        re(r"(?i)(?:^|[;&|]\s*)(?:(?:sudo|env)\s+)*(?:eval|source|\.)\s+"),
        re(r"(?i)\|\s*(?:(?:sudo|env)\s+)*(?:bash|sh|zsh|dash|fish|ksh)(?:\s|$)"),
        re(r"(?i)\|\s*(?:(?:sudo|env)\s+)*(?:python(?:\d+(?:\.\d+)*)?|node|ruby|perl|php)\s+-(?:c|e)\b"),
        re(r"(?i)(?:^|[;&|]\s*)xargs\b[^;&|]*(?:bash|sh|zsh|dash|fish|ksh)\b"),
        re(r"\$\(|`|<\(|>\("),
        re(r"(?:^|[;&|]\s*)\$\{?[A-Za-z_][A-Za-z0-9_]*\}?\b"),
    ]
});
static HIGH_RISK_SHELL_RES: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        re(r"(?i)(?:^|[;&|]\s*)(?:(?:sudo|env)\s+)*(?:rm|rmdir|shred|mkfs|fdisk|parted|dd|reboot|shutdown|poweroff|halt|kill|pkill|killall)\b"),
        re(r"(?i)(?:^|\s)(?:git\s+(?:reset\s+--hard|clean\s+-|push\s+--force)|chmod\s+-R|chown\s+-R)\b"),
    ]
});
static MEDIUM_RISK_SHELL_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)(?:>>?|\b(?:mv|cp|touch|mkdir|install|tee|truncate|sed\s+-i|perl\s+-i|git\s+(?:pull|merge|rebase|checkout|switch|commit|push)|npm\s+(?:install|update)|pnpm\s+(?:install|update)|yarn\s+(?:install|upgrade)|systemctl\s+(?:start|stop|restart|enable|disable))\b)")
});
static SEGMENT_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?:&&|\|\||[;|])"));
static READONLY_SEGMENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)^(?:(?:sudo|env)\s+)*(?:(?:/usr)?/bin/)?(?:pwd|ls|find|rg|grep|cat|head|tail|less|more|stat|file|wc|du|df|free|uname|hostname|hostnamectl|whoami|id|echo|printf|which|whereis|type|realpath|readlink|date|uptime|fastfetch|neofetch|inxi|lscpu|lspci|lsusb|lsblk|blkid|loginctl|timedatectl|locale|localectl|ps|pgrep|ip|ss|netstat|lsof|jq|yq|awk|sed|git\s+(?:status|log|diff|show|branch|rev-parse|remote|ls-files|grep)|npm\s+(?:list|view)|pnpm\s+list|yarn\s+list)\b")
});
static SED_INPLACE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\bsed\b.*\s-i\b"));

pub fn classify_shell_command_risk(command: &str) -> ToolRisk {
    let value = command.trim();
    if value.is_empty() {
        return ToolRisk::High;
    }
    let risk_value = ABS_CMD_PREFIX_RE.replace_all(value, "$1$2$3");
    if DYNAMIC_SHELL_RES.iter().any(|r| r.is_match(&risk_value)) {
        return ToolRisk::High;
    }
    if HIGH_RISK_SHELL_RES.iter().any(|r| r.is_match(&risk_value)) {
        return ToolRisk::High;
    }
    if MEDIUM_RISK_SHELL_RE.is_match(&risk_value) {
        return ToolRisk::Medium;
    }
    let segments: Vec<&str> = SEGMENT_SPLIT_RE
        .split(&risk_value)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !segments.is_empty()
        && segments.iter().all(|seg| {
            (READONLY_SEGMENT_RE.is_match(seg) && !SED_INPLACE_RE.is_match(seg))
                || is_read_only_hardware_diagnostic_segment(seg)
        })
    {
        ToolRisk::Low
    } else {
        ToolRisk::Medium
    }
}

pub fn classify_tool_call_risk(tool_name: &str, args: &Value) -> ToolRisk {
    match tool_name {
        "shell_exec" => classify_shell_command_risk(
            args.get("command").and_then(Value::as_str).unwrap_or(""),
        ),
        "shell_session" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let enter = args.get("enter").and_then(Value::as_bool).unwrap_or(true);
            if action == "send" && enter {
                return classify_shell_command_risk(
                    args.get("input").and_then(Value::as_str).unwrap_or(""),
                );
            }
            if matches!(action.as_str(), "restart" | "close" | "interrupt") {
                ToolRisk::Medium
            } else {
                ToolRisk::Low
            }
        }
        "config_manage" => {
            if args.get("action").and_then(Value::as_str) == Some("update") {
                ToolRisk::Medium
            } else {
                ToolRisk::Low
            }
        }
        "workspace_patch" | "workspace_write" => ToolRisk::Medium,
        "apply_patch" => {
            if args.get("dry_run").and_then(Value::as_bool) == Some(true) {
                ToolRisk::Low
            } else {
                ToolRisk::Medium
            }
        }
        "workspace_undo" => {
            let read_only = args.get("list_only").and_then(Value::as_bool) == Some(true)
                || args.get("dry_run").and_then(Value::as_bool) == Some(true);
            if read_only {
                ToolRisk::Low
            } else {
                ToolRisk::Medium
            }
        }
        "schedule_create" | "schedule_edit" => {
            if args.get("read_only").and_then(Value::as_bool) == Some(false) {
                ToolRisk::High
            } else {
                ToolRisk::Medium
            }
        }
        "job_kill"
        | "enter_worktree"
        | "schedule_delete"
        | "goal_cancel"
        | "lesson_review" => ToolRisk::Medium,
        "exit_worktree" => {
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let del = args
                .get("delete_branch")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if force || del {
                ToolRisk::High
            } else {
                ToolRisk::Medium
            }
        }
        "workspace_list"
        | "workspace_survey"
        | "workspace_search"
        | "workspace_read"
        | "workspace_verify"
        | "code_intel"
        | "skill_read"
        | "todo_write"
        | "job_list"
        | "job_output"
        | "present_file"
        | "subagent_explore"
        | "schedule_list"
        | "goal_create"
        | "goal_list"
        | "goal_resume"
        | "lesson_propose"
        | "lesson_list"
        | "web_search"
        | "web_fetch"
        | "weather"
        | "system_info"
        | "system_events_query"
        | "memory_search"
        | "draw_image"
        | "vision_relay" => ToolRisk::Low,
        "user_profile_update" => ToolRisk::Medium,
        // External MCP and channel plugin tools default to Medium fail-closed unless overridden via Tool::default_risk().
        _ => ToolRisk::Medium,
    }
}

pub fn classify_agent_risk(calls: &[(String, Value)]) -> ToolRisk {
    calls
        .iter()
        .map(|(name, args)| classify_tool_call_risk(name, args))
        .max()
        .unwrap_or(ToolRisk::Low)
}
