use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use an0_config::RuntimePaths;
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

use crate::protocol::ToolContext;

#[allow(clippy::expect_used)]
fn re(pat: &str) -> Regex {
    Regex::new(pat).expect("valid static regex")
}

const SENSITIVE_DIR_SEGMENTS: &[&str] = &[".ssh", ".gnupg", ".aws", ".kube", ".docker"];
const SENSITIVE_FILENAMES: &[&str] = &[
    ".npmrc",
    ".netrc",
    ".pypirc",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "authorized_keys",
    "known_hosts",
];
const SAFE_ENV_TEMPLATE_NAMES: &[&str] = &[
    ".env.example",
    ".env.sample",
    ".env.template",
    ".env.dist",
];
const SENSITIVE_EXTENSIONS: &[&str] = &[
    "pem", "key", "p12", "pfx", "jks", "keystore", "kdbx",
];
const SENSITIVE_SYSTEM_PREFIXES: &[&str] = &[
    "/etc/shadow",
    "/etc/gshadow",
    "/etc/sudoers",
    "/etc/sudoers.d",
    "/proc",
    "/sys",
];
const SENSITIVE_PLUGIN_DATA_DIRS: &[&str] = &[
    "mobile_client",
    "mobile_client_db",
    "database",
    "exports",
    "chroma_db",
];

static SENSITIVE_PLUGIN_CONFIG_RES: LazyLock<[Regex; 4]> = LazyLock::new(|| {
    [
        re(r"(?i)^models_config\.(?:ya?ml|json)(?:\..+)?$"),
        re(r"(?i)^mobile_ws(?:_config)?\.ya?ml(?:\..+)?$"),
        re(r"(?i)^access_control\.ya?ml(?:\..+)?$"),
        re(r"(?i)^channels\.ya?ml(?:\..+)?$"),
    ]
});

static SENSITIVE_CHROMA_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)^\.?chroma_db(?:\.corrupt\..+|\.lock)?$"));

static FUZZY_NOISE_RE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?:有没有|是否|名字|名称|接近|相近|类似|相关|找一下|找找|看一下|看下|看看|查一下|查找|搜索|搜一下|一个|这个|那个|刚才|上面|前面|名为|名字叫|叫做|叫|插件|源码|源文件|脚本|文件|目录|的)+")
});
static FUZZY_EXT_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)\.(?:tar\.gz|[a-z0-9]{1,8})$"));
static FUZZY_PUNCT_RE: LazyLock<Regex> =
    LazyLock::new(|| re(r#"[\s_.\-–—()（）\[\]【】'"“”‘’]+"#));

fn is_sensitive_plugin_data_dir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_PLUGIN_DATA_DIRS.contains(&lower.as_str()) || SENSITIVE_CHROMA_RE.is_match(&lower)
}

pub fn normalize_lexically(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

pub fn is_path_within_root(target: &Path, root: &Path) -> bool {
    target == root || target.starts_with(root)
}

fn parse_extra_workspace_roots(raw: &str) -> Vec<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let sep = if trimmed.contains(':') && !trimmed.contains(',') {
        ':'
    } else {
        ','
    };
    trimmed
        .split(sep)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect()
}

pub fn get_allowed_workspace_roots(paths: &RuntimePaths, custom_roots: &[PathBuf]) -> Vec<PathBuf> {
    let candidates: Vec<PathBuf> = if !custom_roots.is_empty() {
        custom_roots.to_vec()
    } else {
        let mut list = vec![paths.workspace_dir.clone(), paths.root_dir.clone()];
        if let Ok(extra) = env::var("AI_PLUGIN_WORKSPACE_ALLOWED_ROOTS") {
            list.extend(parse_extra_workspace_roots(&extra));
        }
        list
    };
    let mut resolved = Vec::new();
    for cand in candidates {
        if let Ok(real) = fs::canonicalize(&cand)
            && !resolved.contains(&real)
        {
            resolved.push(real);
        }
    }
    resolved
}

pub fn is_sensitive_workspace_path(file_path: &Path) -> bool {
    let normalized = normalize_lexically(file_path);
    let raw = normalized.to_string_lossy().replace('\\', "/");
    let lower = raw.to_ascii_lowercase();

    for prefix in SENSITIVE_SYSTEM_PREFIXES {
        if lower == *prefix || lower.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }

    let segments: Vec<&str> = lower.split('/').filter(|s| !s.is_empty()).collect();
    if segments
        .iter()
        .any(|seg| SENSITIVE_DIR_SEGMENTS.contains(seg))
    {
        return true;
    }

    let base_name = segments.last().copied().unwrap_or("");
    if SENSITIVE_FILENAMES.contains(&base_name) {
        return true;
    }
    if (base_name == ".env" || base_name.starts_with(".env."))
        && !SAFE_ENV_TEMPLATE_NAMES.contains(&base_name)
    {
        return true;
    }
    if let Some(ext) = Path::new(base_name).extension().and_then(|s| s.to_str())
        && SENSITIVE_EXTENSIONS.contains(&ext)
    {
        return true;
    }

    let parent_name = if segments.len() >= 2 {
        segments[segments.len() - 2]
    } else {
        ""
    };
    if parent_name == "config"
        && SENSITIVE_PLUGIN_CONFIG_RES
            .iter()
            .any(|pattern| pattern.is_match(base_name))
    {
        return true;
    }

    for idx in 0..segments.len().saturating_sub(1) {
        if segments[idx] == "data" && is_sensitive_plugin_data_dir(segments[idx + 1]) {
            return true;
        }
    }
    if parent_name == "data" && is_sensitive_plugin_data_dir(base_name) {
        return true;
    }

    false
}

#[derive(Debug, Clone)]
pub struct PathCheckOptions {
    pub enforce_workspace_roots: bool,
    pub block_sensitive: bool,
    pub allowed_roots: Vec<PathBuf>,
    /// Read-only roots (e.g. session SpillStore directory). Never honored by `check_path_allowed_for_write`.
    pub allowed_read_only_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct PathCheckResult {
    pub allowed: bool,
    pub real_path: PathBuf,
    pub real_root: Option<PathBuf>,
    pub reason: Option<String>,
    pub path_policy: &'static str,
}

pub fn check_path_allowed(
    file_path: &Path,
    paths: &RuntimePaths,
    opts: &PathCheckOptions,
) -> PathCheckResult {
    let real_path = match fs::canonicalize(file_path) {
        Ok(p) => p,
        Err(err) => {
            return PathCheckResult {
                allowed: false,
                real_path: file_path.to_path_buf(),
                real_root: None,
                reason: Some(format!("无法解析真实路径: {err}")),
                path_policy: "真实路径校验",
            };
        }
    };

    if opts.enforce_workspace_roots {
        if !opts.allowed_read_only_roots.is_empty() {
            let mut ro_roots = Vec::new();
            for cand in &opts.allowed_read_only_roots {
                if let Ok(real) = fs::canonicalize(cand)
                    && !ro_roots.contains(&real)
                {
                    ro_roots.push(real);
                }
            }
            if ro_roots
                .iter()
                .any(|root| is_path_within_root(&real_path, root))
            {
                return PathCheckResult {
                    allowed: true,
                    real_path,
                    real_root: None,
                    reason: None,
                    path_policy: "会话只读 Spill 目录校验",
                };
            }
        }
        let allowed_roots = get_allowed_workspace_roots(paths, &opts.allowed_roots);
        if !allowed_roots
            .iter()
            .any(|root| is_path_within_root(&real_path, root))
        {
            return PathCheckResult {
                allowed: false,
                real_path,
                real_root: None,
                reason: Some("为保护系统安全，目标路径超出允许的工作区目录范围".into()),
                path_policy: "工作区边界与敏感路径校验",
            };
        }
    }
    if opts.block_sensitive && is_sensitive_workspace_path(&real_path) {
        return PathCheckResult {
            allowed: false,
            real_path,
            real_root: None,
            reason: Some("为保护凭据与用户隐私，禁止访问敏感配置文件、密钥或用户数据目录".into()),
            path_policy: "工作区边界与敏感路径校验",
        };
    }

    PathCheckResult {
        allowed: true,
        real_path,
        real_root: None,
        reason: None,
        path_policy: if opts.enforce_workspace_roots {
            "工作区边界与敏感路径校验"
        } else {
            "主人权限与真实路径校验"
        },
    }
}

/// Redline #2: Resolve a write target by walking up from leaf to ancestors and expanding up to
/// `max_symlink_hops` symlinks (including **dangling symlinks**), then re-joining any remaining tail.
pub fn resolve_real_target_for_write(
    initial_target: &Path,
    max_symlink_hops: usize,
) -> Result<(PathBuf, PathBuf), String> {
    let mut target = normalize_lexically(initial_target);
    for _hop in 0..max_symlink_hops.max(1) {
        if let Ok(real_path) = fs::canonicalize(&target) {
            let real_root = if fs::metadata(&real_path).is_ok_and(|m| m.is_dir()) {
                real_path.clone()
            } else {
                real_path.parent().unwrap_or(&real_path).to_path_buf()
            };
            return Ok((real_path, real_root));
        }
        let mut probe = target.clone();
        loop {
            match fs::symlink_metadata(&probe) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        let link_target = fs::read_link(&probe)
                            .map_err(|e| format!("无法读取软链接: {e}"))?;
                        let link_parent = probe.parent().unwrap_or_else(|| Path::new("/"));
                        let resolved_link = normalize_lexically(&link_parent.join(link_target));
                        let tail = target.strip_prefix(&probe).unwrap_or_else(|_| Path::new(""));
                        target = if tail.as_os_str().is_empty() {
                            resolved_link
                        } else {
                            normalize_lexically(&resolved_link.join(tail))
                        };
                        break;
                    }
                    let real_parent = fs::canonicalize(&probe)
                        .map_err(|e| format!("无法解析真实父目录: {e}"))?;
                    let tail = target.strip_prefix(&probe).unwrap_or_else(|_| Path::new(""));
                    let real_path = if tail.as_os_str().is_empty() {
                        real_parent.clone()
                    } else {
                        normalize_lexically(&real_parent.join(tail))
                    };
                    return Ok((real_path, real_parent));
                }
                Err(_) => {
                    let Some(parent) = probe.parent() else {
                        return Err("无法定位已存在的父目录".into());
                    };
                    if parent == probe {
                        return Err("无法定位已存在的父目录".into());
                    }
                    probe = parent.to_path_buf();
                }
            }
        }
    }
    Err("软链接层数过多".into())
}

pub fn check_path_allowed_for_write(
    file_path: &Path,
    paths: &RuntimePaths,
    opts: &PathCheckOptions,
) -> PathCheckResult {
    let raw_str = file_path.to_string_lossy();
    if raw_str.trim().is_empty() || raw_str.trim() == "." {
        return PathCheckResult {
            allowed: false,
            real_path: file_path.to_path_buf(),
            real_root: None,
            reason: Some("未提供有效目标路径".into()),
            path_policy: "工作区写入边界与敏感路径校验",
        };
    }

    let (real_path, real_parent) = match resolve_real_target_for_write(file_path, 12) {
        Ok(pair) => pair,
        Err(err) => {
            return PathCheckResult {
                allowed: false,
                real_path: file_path.to_path_buf(),
                real_root: None,
                reason: Some(format!("无法解析目标父目录: {err}")),
                path_policy: "工作区写入边界与敏感路径校验",
            };
        }
    };

    // Never allow writing into session spill directory or any explicitly read-only root
    let spill_root = fs::canonicalize(paths.data_dir.join("spill"))
        .unwrap_or_else(|_| normalize_lexically(&paths.data_dir.join("spill")));
    if is_path_within_root(&real_path, &spill_root) {
        return PathCheckResult {
            allowed: false,
            real_path,
            real_root: Some(real_parent),
            reason: Some("会话 Spill 缓存目录仅允许只读查阅，禁止写入或修改".into()),
            path_policy: "会话只读 Spill 目录写保护",
        };
    }
    for ro in &opts.allowed_read_only_roots {
        let ro_real = fs::canonicalize(ro).unwrap_or_else(|_| normalize_lexically(ro));
        if is_path_within_root(&real_path, &ro_real) {
            return PathCheckResult {
                allowed: false,
                real_path,
                real_root: Some(real_parent),
                reason: Some("目标位于只读根目录内，禁止写入或修改".into()),
                path_policy: "只读根目录写保护",
            };
        }
    }

    if opts.enforce_workspace_roots {
        let allowed_roots = get_allowed_workspace_roots(paths, &opts.allowed_roots);
        if !allowed_roots
            .iter()
            .any(|root| is_path_within_root(&real_path, root))
        {
            return PathCheckResult {
                allowed: false,
                real_path,
                real_root: Some(real_parent),
                reason: Some("为保护系统安全，写入目标超出允许的工作区目录范围".into()),
                path_policy: "工作区写入边界与敏感路径校验",
            };
        }
    }
    if opts.block_sensitive && is_sensitive_workspace_path(&real_path) {
        return PathCheckResult {
            allowed: false,
            real_path,
            real_root: Some(real_parent),
            reason: Some("为保护凭据与用户隐私，禁止写入敏感配置文件、密钥或用户数据目录".into()),
            path_policy: "工作区写入边界与敏感路径校验",
        };
    }

    PathCheckResult {
        allowed: true,
        real_path,
        real_root: Some(real_parent),
        reason: None,
        path_policy: if opts.enforce_workspace_roots {
            "工作区写入边界与敏感路径校验"
        } else {
            "主人权限与真实父目录校验"
        },
    }
}

pub fn resolve_path_input(input_path: &str, ctx: &ToolContext) -> PathBuf {
    let raw = input_path.trim();
    let effective_ws = ctx.effective_workspace_dir();
    if raw.is_empty() {
        return effective_ws;
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        return normalize_lexically(p);
    }

    let actor_key = ctx.actor_key();
    let last_resolved = ctx.last_resolved_paths.get(&actor_key).map(|e| e.clone());
    if let Some(ref last) = last_resolved
        && ["上次", "刚才", "之前", "那个", "这个", "它"]
            .iter()
            .any(|k| raw.contains(k))
    {
        return last.clone();
    }

    let aliases: &[(&[&str], bool, PathBuf)] = &[
        (
            &["插件目录", "当前插件", "an0", "AN0", "ai-plugin", "AI-Plugin"],
            true,
            ctx.paths.root_dir.clone(),
        ),
        (
            &["配置", "配置文件", "config"],
            false,
            ctx.paths.config_dir.clone(),
        ),
        (
            &["模型配置", "models_config"],
            false,
            ctx.paths.config_file("models_config.yaml"),
        ),
        (&["data目录", "数据目录"], false, ctx.paths.data_dir.clone()),
        (&["日志", "log", "控制台日志"], false, ctx.paths.log_dir.clone()),
    ];
    for (keywords, mobile_safe, target) in aliases {
        if (!ctx.is_mobile() || *mobile_safe) && keywords.iter().any(|kw| raw.contains(kw)) {
            return target.clone();
        }
    }

    if let Some(ref last) = last_resolved {
        let base_dir = if last.is_dir() {
            last.as_path()
        } else {
            last.parent().unwrap_or(&effective_ws)
        };
        let from_last = normalize_lexically(&base_dir.join(raw));
        if from_last.exists() {
            return from_last;
        }
    }

    normalize_lexically(&effective_ws.join(raw))
}

pub fn remember_resolved_path(ctx: &ToolContext, path: &Path) {
    ctx.last_resolved_paths
        .insert(ctx.actor_key(), path.to_path_buf());
}

pub fn normalize_fuzzy_file_name(value: &str) -> String {
    let nfkc: String = value.nfkc().collect::<String>().to_lowercase();
    let step1 = FUZZY_NOISE_RE.replace_all(&nfkc, "");
    let step2 = FUZZY_EXT_RE.replace(&step1, "");
    FUZZY_PUNCT_RE.replace_all(&step2, "").into_owned()
}
