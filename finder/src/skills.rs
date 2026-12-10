//! 单文件声明式数据源 Skill 扫描器与不可变 `DomainPolicy` 编译器（SPEC-14）。
//!
//! 仅解析受管目录（只读内置目录 + 用户扩展目录）下的 `<source_id>/SKILL.md`
//! YAML 策略头与 Markdown 指南（正文 <= 6 KB），严格拒绝任何脚本或可执行文件。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Skill Markdown 正文字节上限（单一定义源，SPEC-14）。
pub const MAX_SKILL_MARKDOWN_BYTES: usize = 6 * 1024;
/// Skill 显示名称最大 Unicode 字符数。
pub const MAX_DISPLAY_NAME_CHARS: usize = 48;
/// 默认单源每分钟请求上限。
pub const DEFAULT_RATE_LIMIT_RPM: u32 = 30;
/// 默认数据源优先级（数值越小优先级越高）。
pub const DEFAULT_SKILL_PRIORITY: u32 = 50;
/// 唯一允许解析的声明文件名。
pub const SKILL_FILE_NAME: &str = "SKILL.md";
/// 声明 `user_agent: browser` 的数据源使用的标准桌面浏览器 User-Agent。
pub const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 严禁出现在 Skill 目录中的脚本与可执行文件扩展名。
const FORBIDDEN_SCRIPT_EXTENSIONS: &[&str] = &[
    "py", "pyc", "pyo", "sh", "bash", "zsh", "fish", "js", "mjs", "cjs", "ts", "mts", "cts",
    "wasm", "rb", "pl", "php", "ps1", "bat", "cmd", "exe", "so", "dylib", "bin",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssetKind {
    Rvc,
    Avatar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkillOrigin {
    Builtin,
    User,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSkillFrontmatter {
    name: String,
    display_name: String,
    asset_kinds: Vec<AssetKind>,
    #[serde(default)]
    api_hosts: Vec<String>,
    #[serde(default)]
    download_hosts: Vec<String>,
    #[serde(default)]
    token_slot: Option<String>,
    #[serde(default)]
    rate_limit_rpm: Option<u32>,
    #[serde(default)]
    priority: Option<u32>,
    #[serde(default)]
    default_enabled: Option<bool>,
    #[serde(default)]
    region: Option<String>,
    #[serde(default)]
    user_agent: Option<String>,
}

/// 经 schema 校验后的单文件数据源 Skill。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    pub name: String,
    pub display_name: String,
    pub asset_kinds: Vec<AssetKind>,
    pub api_hosts: Vec<String>,
    pub download_hosts: Vec<String>,
    pub token_slot: Option<String>,
    pub rate_limit_rpm: u32,
    pub priority: u32,
    pub default_enabled: bool,
    pub region: Option<String>,
    pub user_agent: Option<String>,
    pub markdown: String,
    pub origin: SkillOrigin,
    pub enabled: bool,
}

impl LoadedSkill {
    pub fn uses_browser_user_agent(&self) -> bool {
        self.user_agent.as_deref() == Some("browser")
    }
}

/// 面向前端与管理接口的 Skill 摘要（不含本机路径与密钥）。
#[derive(Debug, Clone, Serialize)]
pub struct SkillSummary {
    pub name: String,
    pub display_name: String,
    pub asset_kinds: Vec<AssetKind>,
    pub api_hosts: Vec<String>,
    pub download_hosts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_slot: Option<String>,
    pub token_configured: bool,
    pub rate_limit_rpm: u32,
    pub priority: u32,
    pub default_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    pub origin: SkillOrigin,
    pub builtin: bool,
    pub enabled: bool,
}

/// 被拒绝加载的 Skill 目录诊断记录（不含敏感本机路径）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RejectedSkill {
    pub dir_name: String,
    pub origin: SkillOrigin,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiHostPolicy {
    pub source_id: String,
    pub display_name: String,
    pub token_slot: Option<String>,
    pub rate_limit_rpm: u32,
    pub asset_kinds: Vec<AssetKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostRule {
    Exact(String),
    /// 前缀通配符（如 `*.hf.co` 存为 `.hf.co`，仅匹配子域名如 `cdn.hf.co`）。
    WildcardSuffix(String),
}

impl HostRule {
    fn from_pattern(pattern: &str) -> Self {
        if let Some(rest) = pattern.strip_prefix("*.") {
            Self::WildcardSuffix(format!(".{rest}"))
        } else {
            Self::Exact(pattern.to_string())
        }
    }

    pub fn matches(&self, host_lower: &str) -> bool {
        match self {
            Self::Exact(exact) => host_lower == exact,
            Self::WildcardSuffix(suffix) => {
                host_lower.len() > suffix.len() && host_lower.ends_with(suffix.as_str())
            }
        }
    }
}

/// 宿主从已启用 Skill 策略头编译出的不可变域名白名单与凭据槽位映射表。
#[derive(Debug, Clone, Default)]
pub struct DomainPolicy {
    api_hosts: BTreeMap<String, ApiHostPolicy>,
    download_rules: Vec<HostRule>,
    browser_ua_rules: Vec<HostRule>,
}

impl DomainPolicy {
    pub fn compile(skills: &[LoadedSkill]) -> Self {
        let mut api_hosts = BTreeMap::new();
        let mut download_rules = Vec::new();
        let mut browser_ua_rules = Vec::new();
        let mut seen_download = HashSet::new();
        let mut seen_browser_ua = HashSet::new();

        for skill in skills.iter().filter(|s| s.enabled) {
            let browser_ua = skill.uses_browser_user_agent();
            for host in &skill.api_hosts {
                api_hosts
                    .entry(host.clone())
                    .or_insert_with(|| ApiHostPolicy {
                        source_id: skill.name.clone(),
                        display_name: skill.display_name.clone(),
                        token_slot: skill.token_slot.clone(),
                        rate_limit_rpm: skill.rate_limit_rpm,
                        asset_kinds: skill.asset_kinds.clone(),
                    });
                if browser_ua && seen_browser_ua.insert(host.clone()) {
                    browser_ua_rules.push(HostRule::Exact(host.clone()));
                }
            }
            for pattern in &skill.download_hosts {
                if seen_download.insert(pattern.clone()) {
                    download_rules.push(HostRule::from_pattern(pattern));
                }
                if browser_ua && seen_browser_ua.insert(pattern.clone()) {
                    browser_ua_rules.push(HostRule::from_pattern(pattern));
                }
            }
        }

        Self {
            api_hosts,
            download_rules,
            browser_ua_rules,
        }
    }

    pub fn match_api_host(&self, host: &str) -> Option<&ApiHostPolicy> {
        let normalized = normalize_runtime_host(host)?;
        self.api_hosts.get(&normalized)
    }

    pub fn is_download_host_allowed(&self, host: &str) -> bool {
        let Some(normalized) = normalize_runtime_host(host) else {
            return false;
        };
        self.download_rules
            .iter()
            .any(|rule| rule.matches(&normalized))
    }

    /// 仅对已启用 Skill 的精确 `api_hosts` 返回凭据槽位（绝不向通配符 CDN 域名注头）。
    pub fn token_slot_for_host(&self, host: &str) -> Option<&str> {
        self.match_api_host(host)
            .and_then(|p| p.token_slot.as_deref())
    }

    /// 当已启用 Skill 为目标主机声明 `user_agent: browser` 时，返回标准桌面浏览器 User-Agent。
    pub fn user_agent_for_host(&self, host: &str) -> Option<&str> {
        let normalized = normalize_runtime_host(host)?;
        self.browser_ua_rules
            .iter()
            .any(|rule| rule.matches(&normalized))
            .then_some(BROWSER_USER_AGENT)
    }

    pub fn is_avatar_api_host(&self, host: &str) -> bool {
        self.match_api_host(host).is_some_and(|p| {
            p.asset_kinds.contains(&AssetKind::Avatar) && !p.asset_kinds.contains(&AssetKind::Rvc)
        })
    }
}

/// 扫描结果：所有已加载 Skill、不可变 `DomainPolicy` 与被拒绝目录清单。
#[derive(Debug, Clone)]
pub struct SkillRegistry {
    pub skills: Vec<LoadedSkill>,
    pub rejected: Vec<RejectedSkill>,
    pub policy: DomainPolicy,
}

impl SkillRegistry {
    pub fn load(
        builtin_dir: &Path,
        user_dir: &Path,
        enabled_sources: Option<&[String]>,
    ) -> Self {
        let mut by_name: BTreeMap<String, LoadedSkill> = BTreeMap::new();
        let mut rejected = Vec::new();

        scan_skills_dir(builtin_dir, SkillOrigin::Builtin, &mut by_name, &mut rejected);
        scan_skills_dir(user_dir, SkillOrigin::User, &mut by_name, &mut rejected);

        let enabled_set: Option<HashSet<&str>> = enabled_sources
            .filter(|list| !list.is_empty())
            .map(|list| list.iter().map(String::as_str).collect());

        let mut skills: Vec<LoadedSkill> = by_name
            .into_values()
            .map(|mut skill| {
                skill.enabled = match &enabled_set {
                    None => skill.default_enabled,
                    Some(set) => set.contains(skill.name.as_str()),
                };
                skill
            })
            .collect();
        skills.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.name.cmp(&b.name)));

        let policy = DomainPolicy::compile(&skills);
        Self {
            skills,
            rejected,
            policy,
        }
    }

    pub fn enabled_skills(&self) -> impl Iterator<Item = &LoadedSkill> {
        self.skills.iter().filter(|s| s.enabled)
    }

    pub fn enabled_skills_for_kind(&self, kind: AssetKind) -> Vec<&LoadedSkill> {
        self.enabled_skills()
            .filter(|s| s.asset_kinds.contains(&kind))
            .collect()
    }

    /// 按优先级渲染已启用站点的分组策略指南（音色权重源与头像图源分离），供系统提示词注入。
    pub fn render_prompt_sections(&self) -> String {
        let mut out = String::new();
        let rvc_skills = self.enabled_skills_for_kind(AssetKind::Rvc);
        let avatar_skills = self.enabled_skills_for_kind(AssetKind::Avatar);

        if !rvc_skills.is_empty() {
            let order = rvc_skills
                .iter()
                .map(|s| format!("{} (`{}`)", s.display_name, s.name))
                .collect::<Vec<_>>()
                .join(" -> ");
            out.push_str("\n## Voice Model Sources（已启用的开源音色权重源，按优先级从高到低）\n");
            out.push_str(&format!("推荐检索顺序：{order}\n"));
            out.push_str(
                "回退规则：优先检索高优先级源；若返回空结果、限流或 `SourceUnavailable`，立即切换到下一个已启用源，不要对不可达主机反复重试。\n",
            );
            append_skill_guides(&mut out, &rvc_skills);
        }

        if !avatar_skills.is_empty() {
            let order = avatar_skills
                .iter()
                .map(|s| format!("{} (`{}`)", s.display_name, s.name))
                .collect::<Vec<_>>()
                .join(" -> ");
            let enabled_names: HashSet<&str> =
                avatar_skills.iter().map(|s| s.name.as_str()).collect();
            let profile_guidance = render_enabled_profile_guidance(&enabled_names);
            let avatar_guidance = render_enabled_avatar_guidance(&enabled_names);
            out.push_str(
                "\n## Character Profile & Avatar Image Sources（已启用的公开人物情报与头像源，按配置优先级）\n",
            );
            out.push_str(&format!("已启用源（按配置优先级）：{order}\n"));
            out.push_str(&format!(
                "双用途规则（仅限调用上方已启用源）：\n\
                 1. 人物情报快查：{profile_guidance}\n\
                 2. 头像匹配与兜底（整理入库与安装前必查，远端候选卡片不强求慢等）：优先复用权重仓库或压缩包内自带栅格预览图（PNG/JPG/WEBP，禁 SVG）；若无自带预览图，{avatar_guidance}若图源不可达或无图立即切换，未匹配则优雅留空。\n"
            ));
            append_skill_guides(&mut out, &avatar_skills);
        }

        out
    }

    pub fn summaries(&self, has_token: impl Fn(&str) -> bool) -> Vec<SkillSummary> {
        self.skills
            .iter()
            .map(|s| SkillSummary {
                name: s.name.clone(),
                display_name: s.display_name.clone(),
                asset_kinds: s.asset_kinds.clone(),
                api_hosts: s.api_hosts.clone(),
                download_hosts: s.download_hosts.clone(),
                token_configured: s.token_slot.as_deref().is_some_and(&has_token),
                token_slot: s.token_slot.clone(),
                rate_limit_rpm: s.rate_limit_rpm,
                priority: s.priority,
                default_enabled: s.default_enabled,
                region: s.region.clone(),
                origin: s.origin,
                builtin: s.origin == SkillOrigin::Builtin,
                enabled: s.enabled,
            })
            .collect()
    }
}

fn render_enabled_profile_guidance(enabled: &HashSet<&str>) -> String {
    let mut parts = Vec::new();
    if enabled.contains("baike") {
        parts.push("中文人物（含真人与热门二游/动漫角色）优先用 `baike` 一次拿到中文名、外文/罗马音、别名、性别、配音、登场作品与简介");
    }
    if enabled.contains("moegirl") {
        parts.push("二次元/游戏/虚拟主播可结合 `moegirl` 获取作品与性格标签");
    }
    if enabled.contains("anilist") {
        parts.push("英文/罗马音角色可用 `anilist` 补齐原名、别名与作品名");
    }
    if enabled.contains("bangumi") {
        parts.push("二次元中文/日文条目可查 `bangumi` 的 `gender`、`infobox` 别名与简介");
    }
    if enabled.contains("wikimedia") {
        parts.push("通用或国际词条可查 `wikimedia` 摘要与身份说明");
    }
    if parts.is_empty() {
        "按上方已启用源顺序快查人物标准名、外文/罗马音、别名、所属作品与声线特征。".to_string()
    } else {
        format!("{}。", parts.join("；"))
    }
}

fn render_enabled_avatar_guidance(enabled: &HashSet<&str>) -> String {
    let mut parts = Vec::new();
    if enabled.contains("moegirl") {
        parts.push("二次元/游戏/虚拟主播优先 `moegirl` 方图");
    }
    if enabled.contains("baike") {
        parts.push("真人/影视/历史/通用词条优先 `baike`");
    }
    if enabled.contains("anilist") {
        parts.push("英文/罗马音角色可用 `anilist` 兜底");
    }
    if enabled.contains("bangumi") {
        parts.push("二次元方图可用 `bangumi` 的 `images.grid`");
    }
    if enabled.contains("wikimedia") {
        parts.push("通用人物可用 `wikimedia` 位图缩略图");
    }
    if parts.is_empty() {
        "按上方已启用源顺序匹配合适头像；".to_string()
    } else {
        format!("{}；", parts.join("，"))
    }
}

fn append_skill_guides(out: &mut String, skills: &[&LoadedSkill]) {
    for (idx, skill) in skills.iter().enumerate() {
        let region_label = match skill.region.as_deref() {
            Some("domestic") => "，国内优先",
            Some("global") => "，国际源",
            _ => "",
        };
        let ua_note = if skill.uses_browser_user_agent() {
            " | User-Agent: browser (auto)"
        } else {
            ""
        };
        out.push_str(&format!(
            "\n### {}. {} (`{}`) [优先级 {}{}]\nAPI Hosts: {}{}\nDownload Hosts: {}\n\n{}\n",
            idx + 1,
            skill.display_name,
            skill.name,
            skill.priority,
            region_label,
            skill.api_hosts.join(", "),
            ua_note,
            skill.download_hosts.join(", "),
            skill.markdown
        ));
    }
}

fn scan_skills_dir(
    root: &Path,
    origin: SkillOrigin,
    out: &mut BTreeMap<String, LoadedSkill>,
    rejected: &mut Vec<RejectedSkill>,
) {
    let Ok(read_dir) = fs::read_dir(root) else {
        return;
    };

    let mut entries: Vec<PathBuf> = read_dir
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();

    for entry_path in entries {
        let Some(dir_name) = entry_path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if dir_name.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&entry_path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            rejected.push(RejectedSkill {
                dir_name: dir_name.to_string(),
                origin,
                reason: "skill directory must not be a symlink".to_string(),
            });
            continue;
        }
        if !meta.is_dir() {
            continue;
        }

        match load_single_skill(&entry_path, dir_name, origin) {
            Ok(skill) => {
                out.insert(skill.name.clone(), skill);
            }
            Err(reason) => {
                rejected.push(RejectedSkill {
                    dir_name: dir_name.to_string(),
                    origin,
                    reason,
                });
            }
        }
    }
}

fn load_single_skill(
    dir: &Path,
    dir_name: &str,
    origin: SkillOrigin,
) -> Result<LoadedSkill, String> {
    reject_scripts_recursive(dir)?;

    let skill_path = dir.join(SKILL_FILE_NAME);
    let meta = fs::symlink_metadata(&skill_path)
        .map_err(|_| format!("missing {SKILL_FILE_NAME}"))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("{SKILL_FILE_NAME} must be a regular file"));
    }
    if meta.len() > (MAX_SKILL_MARKDOWN_BYTES as u64) + 4096 {
        return Err(format!("{SKILL_FILE_NAME} exceeds maximum allowed size"));
    }

    let raw = fs::read_to_string(&skill_path)
        .map_err(|e| format!("failed to read {SKILL_FILE_NAME}: {e}"))?;
    parse_skill_document(&raw, dir_name, origin)
}

fn reject_scripts_recursive(dir: &Path) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("failed to inspect skill directory: {e}"))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read directory entry: {e}"))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("failed to stat entry in skill directory: {e}"))?;
        if meta.file_type().is_symlink() {
            return Err("skill directory must not contain symlinks".to_string());
        }
        if meta.is_dir() {
            reject_scripts_recursive(&path)?;
            continue;
        }
        if !meta.is_file() {
            return Err("skill directory contains unsupported non-file entry".to_string());
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let ext_lower = ext.to_ascii_lowercase();
            if FORBIDDEN_SCRIPT_EXTENSIONS.contains(&ext_lower.as_str()) {
                return Err(format!(
                    "executable or script file '{file_name}' is forbidden in declarative skill"
                ));
            }
        }
        let mode = meta.permissions().mode();
        if (mode & 0o111) != 0 {
            return Err(format!(
                "file '{file_name}' has executable permission bits; scripts are forbidden"
            ));
        }
    }
    Ok(())
}

pub fn parse_skill_document(
    raw: &str,
    expected_dir_name: &str,
    origin: SkillOrigin,
) -> Result<LoadedSkill, String> {
    let normalized = raw.replace("\r\n", "\n");
    let rest = normalized
        .strip_prefix("---\n")
        .ok_or_else(|| "SKILL.md must begin with YAML frontmatter '---'".to_string())?;

    let (yaml_block, body) = split_frontmatter(rest)?;
    if body.len() > MAX_SKILL_MARKDOWN_BYTES {
        return Err(format!(
            "SKILL.md markdown body exceeds {} bytes (got {})",
            MAX_SKILL_MARKDOWN_BYTES,
            body.len()
        ));
    }

    let fm: RawSkillFrontmatter =
        serde_yaml::from_str(yaml_block).map_err(|e| format!("invalid YAML frontmatter: {e}"))?;

    validate_skill_name(&fm.name)?;
    if fm.name != expected_dir_name {
        return Err(format!(
            "skill name '{}' does not match directory name '{}'",
            fm.name, expected_dir_name
        ));
    }

    let display_name = fm.display_name.trim().to_string();
    if display_name.is_empty() || display_name.chars().count() > MAX_DISPLAY_NAME_CHARS {
        return Err(format!(
            "display_name must be 1..={MAX_DISPLAY_NAME_CHARS} characters"
        ));
    }

    if fm.asset_kinds.is_empty() {
        return Err("asset_kinds must not be empty".to_string());
    }
    let mut asset_kinds = Vec::new();
    for kind in fm.asset_kinds {
        if !asset_kinds.contains(&kind) {
            asset_kinds.push(kind);
        }
    }

    let mut api_hosts = Vec::new();
    for host in fm.api_hosts {
        let h = validate_exact_host(&host)?;
        if !api_hosts.contains(&h) {
            api_hosts.push(h);
        }
    }

    let mut download_hosts = Vec::new();
    for host in fm.download_hosts {
        let h = validate_download_host_pattern(&host)?;
        if !download_hosts.contains(&h) {
            download_hosts.push(h);
        }
    }

    if api_hosts.is_empty() && download_hosts.is_empty() {
        return Err("skill must declare at least one api_host or download_host".to_string());
    }

    let token_slot = match fm.token_slot {
        Some(raw_slot) => {
            let slot = raw_slot.trim().to_string();
            validate_token_slot(&slot)?;
            Some(slot)
        }
        None => None,
    };

    let rate_limit_rpm = match fm.rate_limit_rpm {
        Some(0) => return Err("rate_limit_rpm must be greater than zero".to_string()),
        Some(v) => v,
        None => DEFAULT_RATE_LIMIT_RPM,
    };

    let priority = fm.priority.unwrap_or(DEFAULT_SKILL_PRIORITY);
    let default_enabled = fm.default_enabled.unwrap_or(true);
    let region = match fm.region {
        Some(raw) => Some(validate_region(&raw)?),
        None => None,
    };
    let user_agent = match fm.user_agent {
        Some(raw) => validate_user_agent(&raw)?,
        None => None,
    };

    Ok(LoadedSkill {
        name: fm.name,
        display_name,
        asset_kinds,
        api_hosts,
        download_hosts,
        token_slot,
        rate_limit_rpm,
        priority,
        default_enabled,
        region,
        user_agent,
        markdown: body.trim().to_string(),
        origin,
        enabled: default_enabled,
    })
}

fn split_frontmatter(rest: &str) -> Result<(&str, &str), String> {
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches('\n');
        if trimmed == "---" {
            let yaml = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return Ok((yaml, body));
        }
        offset += line.len();
    }
    Err("SKILL.md YAML frontmatter is missing closing '---'".to_string())
}

fn validate_skill_name(name: &str) -> Result<(), String> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return Err("skill name must be 1..=32 characters".to_string());
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err("skill name must start with lowercase ASCII letter or digit".to_string());
    }
    if !bytes[1..]
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err("skill name may only contain lowercase ASCII letters, digits, and '-'".to_string());
    }
    Ok(())
}

fn validate_token_slot(slot: &str) -> Result<(), String> {
    let bytes = slot.as_bytes();
    if bytes.is_empty() || bytes.len() > 48 {
        return Err("token_slot must be 1..=48 characters".to_string());
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    {
        return Err("token_slot may only contain lowercase ASCII letters, digits, and '_'".to_string());
    }
    Ok(())
}

fn validate_region(raw: &str) -> Result<String, String> {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "domestic" | "global" => Ok(normalized),
        _ => Err(format!("region must be 'domestic' or 'global' (got '{raw}')")),
    }
}

fn validate_user_agent(raw: &str) -> Result<Option<String>, String> {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "browser" => Ok(Some(normalized)),
        "default" => Ok(None),
        _ => Err(format!(
            "user_agent must be 'browser' or 'default' (got '{raw}')"
        )),
    }
}

fn validate_exact_host(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.contains('*') {
        return Err(format!("invalid exact host '{raw}'"));
    }
    validate_hostname_labels(&trimmed, 2)?;
    Ok(trimmed)
}

fn validate_download_host_pattern(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if let Some(rest) = trimmed.strip_prefix("*.") {
        if rest.contains('*') {
            return Err(format!("invalid wildcard host '{raw}'"));
        }
        validate_hostname_labels(rest, 2)?;
        Ok(format!("*.{rest}"))
    } else {
        validate_exact_host(&trimmed)
    }
}

fn validate_hostname_labels(host: &str, min_labels: usize) -> Result<(), String> {
    if host.len() > 253 || host.parse::<IpAddr>().is_ok() {
        return Err(format!("host must be a domain name, not an IP literal: '{host}'"));
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < min_labels {
        return Err(format!("host must have at least {min_labels} labels: '{host}'"));
    }
    for label in labels {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > 63 {
            return Err(format!("invalid hostname label in '{host}'"));
        }
        if bytes[0] == b'-' || bytes[bytes.len() - 1] == b'-' {
            return Err(format!("hostname label cannot start or end with '-': '{host}'"));
        }
        if !bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        {
            return Err(format!("invalid characters in hostname '{host}'"));
        }
    }
    Ok(())
}

fn normalize_runtime_host(host: &str) -> Option<String> {
    let trimmed = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.parse::<IpAddr>().is_ok() {
        return None;
    }
    Some(trimmed)
}
