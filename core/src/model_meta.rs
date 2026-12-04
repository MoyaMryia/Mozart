//! 模型展示元数据与主键校验单一事实来源（SPEC-13）。
//! `daemon`、`ctl`、`web-adapter` 共用本模块的常量、枚举、规范化与校验逻辑。

use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

/// 模型主键最大长度（`^[a-z0-9][a-z0-9-]{0,63}$`）。
pub const MODEL_ID_MAX_LEN: usize = 64;
/// `meta/info.json` 固定契约版本号。
pub const MODEL_META_VERSION: u32 = 1;
/// 展示名最大字符数（按 Unicode 标量值计数，支持中文）。
pub const MODEL_DISPLAY_NAME_MAX_CHARS: usize = 64;
/// 标签最多保留项数（去空去重后）。
pub const MODEL_TAGS_MAX_COUNT: usize = 8;
/// 单条标签最大字符数。
pub const MODEL_TAG_MAX_CHARS: usize = 24;
/// 备注最大字符数。
pub const MODEL_NOTE_MAX_CHARS: usize = 200;
/// 来源标注最大字符数。
pub const MODEL_SOURCE_MAX_CHARS: usize = 120;
/// 头像单张字节上限（2 MiB）。
pub const MODEL_AVATAR_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 允许的头像 MIME 类型（单一定义源，供 `daemon` 与 `web-adapter` 共用）。
pub const MODEL_AVATAR_MIME_PNG: &str = "image/png";
pub const MODEL_AVATAR_MIME_JPEG: &str = "image/jpeg";
pub const MODEL_AVATAR_MIME_WEBP: &str = "image/webp";
pub const MODEL_AVATAR_ALLOWED_MIMES: &[&str] = &[
    MODEL_AVATAR_MIME_PNG,
    MODEL_AVATAR_MIME_JPEG,
    MODEL_AVATAR_MIME_WEBP,
];
/// SHA-256 十六进制摘要长度（字节/字符）。
pub const MODEL_AVATAR_SHA256_HEX_LEN: usize = 64;

/// 严格校验模型主键是否符合 `^[a-z0-9][a-z0-9-]{0,63}$`。
/// 只允许纯 ASCII 小写字母、数字与连字符，首字符必须是字母或数字。
pub fn validate_model_id(id: &str) -> Result<(), &'static str> {
    let bytes = id.as_bytes();
    if bytes.is_empty() {
        return Err("model_id must not be empty");
    }
    if bytes.len() > MODEL_ID_MAX_LEN {
        return Err("model_id must be at most 64 characters");
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err("model_id must start with a lowercase ASCII letter or digit");
    }
    if !bytes[1..]
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err("model_id may only contain lowercase ASCII letters, digits, and '-'");
    }
    Ok(())
}

/// 注册表 `model_id` 安全校验：非空、非 `"."`、不含路径分隔符 / `".."` / ASCII 控制字符；
/// 兼容历史手写 `[[models]]` 条目，同时拦截路径穿越与控制字符注入（与 C++ `rvc` 同口径）。
pub fn is_valid_registry_model_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && !id.contains("..")
        && !id.contains('/')
        && !id.contains('\\')
        && !id.bytes().any(|b| b < 0x20 || b == 0x7f)
}

/// 音域或声线提示枚举（SPEC-13：`female` / `male` / `child` / `neutral`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceHint {
    Female,
    Male,
    Child,
    Neutral,
}

impl VoiceHint {
    pub const ALL: &'static [Self] = &[Self::Female, Self::Male, Self::Child, Self::Neutral];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Female => "female",
            Self::Male => "male",
            Self::Child => "child",
            Self::Neutral => "neutral",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "female" => Ok(Self::Female),
            "male" => Ok(Self::Male),
            "child" => Ok(Self::Child),
            "neutral" => Ok(Self::Neutral),
            other => Err(format!(
                "invalid voice_hint '{other}' (expected female, male, child, or neutral)"
            )),
        }
    }
}

impl fmt::Display for VoiceHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VoiceHint {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// 头像元数据（`meta/info.json` 的 `avatar` 字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelAvatarMeta {
    pub file: String,
    pub mime: String,
    pub sha256: String,
}

/// 磁盘 `meta/info.json` 与元数据 API 共用结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMetaInfo {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_voice_hint"
    )]
    pub voice_hint: Option<VoiceHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<ModelAvatarMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

impl Default for ModelMetaInfo {
    fn default() -> Self {
        Self::new_empty()
    }
}

impl ModelMetaInfo {
    pub fn new_empty() -> Self {
        Self {
            version: MODEL_META_VERSION,
            display_name: None,
            tags: Vec::new(),
            note: None,
            voice_hint: None,
            source: None,
            avatar: None,
            updated_at: None,
        }
    }

    /// 校验版本号与字段上限并就地规范化（去首尾空白、`tags` 去空去重）；
    /// 任一字段超限或版本不匹配时返回明确错误且不修改原结构。
    pub fn validate_and_normalize(&mut self) -> Result<(), String> {
        if self.version != MODEL_META_VERSION {
            return Err(format!(
                "unsupported model meta version {} (expected {MODEL_META_VERSION})",
                self.version
            ));
        }
        let display_name = match &self.display_name {
            Some(raw) => normalize_display_name(raw)?,
            None => None,
        };
        let tags = normalize_tags(&self.tags)?;
        let note = match &self.note {
            Some(raw) => normalize_note(raw)?,
            None => None,
        };
        let source = match &self.source {
            Some(raw) => normalize_source(raw)?,
            None => None,
        };
        if let Some(avatar) = &self.avatar {
            validate_avatar_meta(avatar)?;
        }
        self.display_name = display_name;
        self.tags = tags;
        self.note = note;
        self.source = source;
        Ok(())
    }

    /// 生成 `DAEMON_MODEL_LIST` 附带的展示摘要；缺失展示名时回退 `model_id`。
    pub fn to_summary(&self, model_id: &str) -> ModelMetaSummary {
        let display_name = self
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(model_id)
            .to_string();
        ModelMetaSummary {
            display_name,
            tags: self.tags.clone(),
            note: self.note.clone(),
            voice_hint: self.voice_hint,
            source: self.source.clone(),
            avatar_version: self.avatar.as_ref().map(|a| a.sha256.clone()),
        }
    }
}

/// `DAEMON_MODEL_LIST` 中每项附带的展示元数据摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMetaSummary {
    pub display_name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_voice_hint"
    )]
    pub voice_hint: Option<VoiceHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_version: Option<String>,
}

impl ModelMetaSummary {
    /// 老模型缺少 `meta/info.json` 时的回退视图。
    pub fn fallback(model_id: &str) -> Self {
        Self {
            display_name: model_id.to_string(),
            tags: Vec::new(),
            note: None,
            voice_hint: None,
            source: None,
            avatar_version: None,
        }
    }
}

/// `DAEMON_MODEL_LIST` 中每项附带的模型能力摘要。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilitiesSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub has_realtime: bool,
    #[serde(default)]
    pub has_file: bool,
    #[serde(default)]
    pub has_sculptor: bool,
}

/// 元数据局部更新输入（复用于 `ModelMetaSetRequest` 与 `ModelImportSubmitRequest`）。
///
/// 清除语义：
/// - 字段省略 → `None`（保持原值不变）；
/// - `display_name` / `note` / `source`：JSON `null`、`""` 或纯空白均反序列化为可清除的空串，应用后置为 `None`；
/// - `tags`：JSON `null` 或 `[]` 反序列化为 `Some(vec![])`，应用后清空全部标签；
/// - `voice_hint`：JSON `null`、`""` 或纯空白反序列化为 `Some(None)`，应用后置为 `None`；有效枚举值反序列化为 `Some(Some(hint))`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelMetaInput {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_string_patch"
    )]
    pub display_name: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_tags_patch"
    )]
    pub tags: Option<Vec<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_string_patch"
    )]
    pub note: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_voice_hint_patch"
    )]
    pub voice_hint: Option<Option<VoiceHint>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_string_patch"
    )]
    pub source: Option<String>,
}

impl ModelMetaInput {
    pub fn is_empty(&self) -> bool {
        self.display_name.is_none()
            && self.tags.is_none()
            && self.note.is_none()
            && self.voice_hint.is_none()
            && self.source.is_none()
    }

    /// 校验全部传入字段后一次性应用到目标 `ModelMetaInfo`（任一字段超限则不改写目标）。
    pub fn apply_to(&self, target: &mut ModelMetaInfo) -> Result<(), String> {
        let next_display_name = match &self.display_name {
            Some(raw) => Some(normalize_display_name(raw)?),
            None => None,
        };
        let next_tags = match &self.tags {
            Some(raw) => Some(normalize_tags(raw)?),
            None => None,
        };
        let next_note = match &self.note {
            Some(raw) => Some(normalize_note(raw)?),
            None => None,
        };
        let next_source = match &self.source {
            Some(raw) => Some(normalize_source(raw)?),
            None => None,
        };

        if let Some(value) = next_display_name {
            target.display_name = value;
        }
        if let Some(value) = next_tags {
            target.tags = value;
        }
        if let Some(value) = next_note {
            target.note = value;
        }
        if let Some(value) = self.voice_hint {
            target.voice_hint = value;
        }
        if let Some(value) = next_source {
            target.source = value;
        }
        Ok(())
    }
}

fn normalize_optional_text(
    field: &str,
    raw: &str,
    max_chars: usize,
) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let count = trimmed.chars().count();
    if count > max_chars {
        return Err(format!(
            "{field} exceeds maximum length of {max_chars} characters (got {count})"
        ));
    }
    Ok(Some(trimmed.to_string()))
}

pub fn normalize_display_name(raw: &str) -> Result<Option<String>, String> {
    normalize_optional_text("display_name", raw, MODEL_DISPLAY_NAME_MAX_CHARS)
}

pub fn normalize_note(raw: &str) -> Result<Option<String>, String> {
    normalize_optional_text("note", raw, MODEL_NOTE_MAX_CHARS)
}

pub fn normalize_source(raw: &str) -> Result<Option<String>, String> {
    normalize_optional_text("source", raw, MODEL_SOURCE_MAX_CHARS)
}

/// 规范化并校验标签列表：去首尾空白、去空项、保序去重，单项或总数超限明确报错。
pub fn normalize_tags(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for tag in raw {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            continue;
        }
        let count = trimmed.chars().count();
        if count > MODEL_TAG_MAX_CHARS {
            return Err(format!(
                "tag exceeds maximum length of {MODEL_TAG_MAX_CHARS} characters (got {count})"
            ));
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
            if out.len() > MODEL_TAGS_MAX_COUNT {
                return Err(format!(
                    "tags exceed maximum count of {MODEL_TAGS_MAX_COUNT}"
                ));
            }
        }
    }
    Ok(out)
}

/// 根据允许的头像 MIME 返回规范文件扩展名（不含 `.`）；不在白名单内返回 `None`。
pub fn avatar_extension_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        MODEL_AVATAR_MIME_PNG => Some("png"),
        MODEL_AVATAR_MIME_JPEG => Some("jpg"),
        MODEL_AVATAR_MIME_WEBP => Some("webp"),
        _ => None,
    }
}

/// 根据头像文件扩展名（大小写不敏感，可含前导 `.`）返回允许的 MIME；不识别返回 `None`。
pub fn avatar_mime_for_extension(ext: &str) -> Option<&'static str> {
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    if ext.eq_ignore_ascii_case("png") {
        Some(MODEL_AVATAR_MIME_PNG)
    } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        Some(MODEL_AVATAR_MIME_JPEG)
    } else if ext.eq_ignore_ascii_case("webp") {
        Some(MODEL_AVATAR_MIME_WEBP)
    } else {
        None
    }
}

/// 校验头像 MIME 是否属于允许白名单（`image/png`、`image/jpeg`、`image/webp`）。
pub fn validate_avatar_mime(mime: &str) -> Result<(), String> {
    if avatar_extension_for_mime(mime).is_some() {
        Ok(())
    } else {
        Err(format!(
            "unsupported avatar.mime '{mime}' (allowed: {})",
            MODEL_AVATAR_ALLOWED_MIMES.join(", ")
        ))
    }
}

/// 校验头像 SHA-256 摘要：必须为 64 位小写 ASCII 十六进制串（拒绝空白、控制字符或非 hex）。
pub fn validate_avatar_sha256(sha256: &str) -> Result<(), &'static str> {
    let bytes = sha256.as_bytes();
    if bytes.len() != MODEL_AVATAR_SHA256_HEX_LEN
        || !bytes.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("avatar.sha256 must be a 64-character lowercase hex string");
    }
    Ok(())
}

/// 校验头像文件名：必须为纯文件名，不含路径分隔符、NUL 或 `..`。
pub fn validate_avatar_file_name(file: &str) -> Result<(), &'static str> {
    if file.is_empty()
        || file == "."
        || file.contains("..")
        || file.contains('/')
        || file.contains('\\')
        || file.contains('\0')
    {
        return Err("avatar.file must be a plain file name without path separators or '..'");
    }
    Ok(())
}

pub fn validate_avatar_meta(avatar: &ModelAvatarMeta) -> Result<(), String> {
    validate_avatar_file_name(&avatar.file).map_err(str::to_string)?;
    validate_avatar_mime(&avatar.mime)?;
    validate_avatar_sha256(&avatar.sha256).map_err(str::to_string)?;
    Ok(())
}

/// JSON 补丁字符串反序列化：省略字段走 `#[serde(default)]` 得 `None`，
/// 显式 `null` 转为 `Some("")` 以便与 `""` 共用同一清除语义。
pub(crate) fn deserialize_string_patch<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(Some(opt.unwrap_or_default()))
}

/// JSON 补丁标签数组反序列化：省略字段得 `None`，显式 `null` 或 `[]` 均转为 `Some(vec![])`。
pub(crate) fn deserialize_tags_patch<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<Vec<String>>::deserialize(deserializer)?;
    Ok(Some(opt.unwrap_or_default()))
}

/// JSON 补丁音域反序列化：省略字段得 `None`；`null` / `""` / 空白得 `Some(None)`（显式清除）；
/// 合法枚举串得 `Some(Some(VoiceHint))`。
pub(crate) fn deserialize_voice_hint_patch<'de, D>(
    deserializer: D,
) -> Result<Option<Option<VoiceHint>>, D::Error>
where
    D: Deserializer<'de>,
{
    deserialize_optional_voice_hint(deserializer).map(Some)
}

fn deserialize_optional_voice_hint<'de, D>(deserializer: D) -> Result<Option<VoiceHint>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                VoiceHint::parse(trimmed)
                    .map(Some)
                    .map_err(serde::de::Error::custom)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_model_id_enforces_strict_ascii_slug() {
        for valid in [
            "a",
            "0",
            "frieren-40k",
            "voice-20261204-a1b2",
            "a0-b1-c2",
            &"a".repeat(MODEL_ID_MAX_LEN),
        ] {
            assert!(validate_model_id(valid).is_ok(), "应接受：{valid}");
        }

        let too_long = "a".repeat(MODEL_ID_MAX_LEN + 1);
        for invalid in [
            "",
            "-abc",
            "Abc",
            "abc_def",
            "abc/def",
            "abc\\def",
            "../evil",
            "abc def",
            "abc\ndef",
            "abc\tdef",
            "角色",
            "abc.def",
            "abc\0def",
            too_long.as_str(),
        ] {
            assert!(validate_model_id(invalid).is_err(), "应拒绝：{invalid:?}");
        }
    }

    #[test]
    fn voice_hint_round_trips_strings_and_json() {
        for (hint, text) in [
            (VoiceHint::Female, "female"),
            (VoiceHint::Male, "male"),
            (VoiceHint::Child, "child"),
            (VoiceHint::Neutral, "neutral"),
        ] {
            assert_eq!(hint.as_str(), text);
            assert_eq!(hint.to_string(), text);
            assert_eq!(VoiceHint::parse(text).unwrap(), hint);
            assert_eq!(text.parse::<VoiceHint>().unwrap(), hint);
            assert_eq!(serde_json::to_value(hint).unwrap(), serde_json::json!(text));
            assert_eq!(
                serde_json::from_value::<VoiceHint>(serde_json::json!(text)).unwrap(),
                hint
            );
        }
        for bad in ["", "Female", "robot", "男"] {
            assert!(VoiceHint::parse(bad).is_err(), "应拒绝：{bad}");
            assert!(
                serde_json::from_value::<VoiceHint>(serde_json::json!(bad)).is_err(),
                "JSON 应拒绝：{bad}"
            );
        }
    }

    #[test]
    fn normalize_fields_trims_dedups_and_rejects_overflow_without_truncation() {
        assert_eq!(normalize_display_name("  示例角色  ").unwrap().as_deref(), Some("示例角色"));
        assert_eq!(normalize_display_name("   ").unwrap(), None);
        let exact_name = "角".repeat(MODEL_DISPLAY_NAME_MAX_CHARS);
        assert_eq!(normalize_display_name(&exact_name).unwrap().as_deref(), Some(exact_name.as_str()));
        assert!(normalize_display_name(&"角".repeat(MODEL_DISPLAY_NAME_MAX_CHARS + 1)).is_err());

        let exact_note = "注".repeat(MODEL_NOTE_MAX_CHARS);
        assert!(normalize_note(&exact_note).is_ok());
        assert!(normalize_note(&"注".repeat(MODEL_NOTE_MAX_CHARS + 1)).is_err());

        let exact_source = "源".repeat(MODEL_SOURCE_MAX_CHARS);
        assert!(normalize_source(&exact_source).is_ok());
        assert!(normalize_source(&"源".repeat(MODEL_SOURCE_MAX_CHARS + 1)).is_err());

        let tags = normalize_tags(&[
            " 动漫 ".to_string(),
            "".to_string(),
            "   ".to_string(),
            "48k".to_string(),
            "动漫".to_string(),
        ])
        .unwrap();
        assert_eq!(tags, vec!["动漫", "48k"]);

        // 8 项允许（重复项不占位），9 项不同标签报错。
        let eight: Vec<String> = (0..MODEL_TAGS_MAX_COUNT).map(|i| format!("t{i}")).collect();
        let mut with_dup = eight.clone();
        with_dup.push("t0".to_string());
        assert_eq!(normalize_tags(&with_dup).unwrap(), eight);

        let nine: Vec<String> = (0..=MODEL_TAGS_MAX_COUNT).map(|i| format!("t{i}")).collect();
        assert!(normalize_tags(&nine).is_err());

        // 单标签超长报错。
        assert!(normalize_tags(&["标".repeat(MODEL_TAG_MAX_CHARS)]).is_ok());
        assert!(normalize_tags(&["标".repeat(MODEL_TAG_MAX_CHARS + 1)]).is_err());
    }

    #[test]
    fn avatar_file_name_rejects_traversal_and_separators() {
        for ok in ["avatar.webp", "avatar.png", "portrait-1.jpg"] {
            assert!(validate_avatar_file_name(ok).is_ok(), "应接受：{ok}");
        }
        for bad in [
            "",
            ".",
            "..",
            "../avatar.png",
            "sub/avatar.png",
            "sub\\avatar.png",
            "a..b.png",
            "avatar\0.png",
        ] {
            assert!(validate_avatar_file_name(bad).is_err(), "应拒绝：{bad:?}");
        }
    }

    #[test]
    fn avatar_mime_whitelist_extension_mapping_and_sha256_validation() {
        assert_eq!(avatar_extension_for_mime(MODEL_AVATAR_MIME_PNG), Some("png"));
        assert_eq!(avatar_extension_for_mime(MODEL_AVATAR_MIME_JPEG), Some("jpg"));
        assert_eq!(avatar_extension_for_mime(MODEL_AVATAR_MIME_WEBP), Some("webp"));
        assert_eq!(avatar_extension_for_mime("image/svg+xml"), None);

        for (ext, mime) in [
            ("png", MODEL_AVATAR_MIME_PNG),
            (".PNG", MODEL_AVATAR_MIME_PNG),
            ("jpg", MODEL_AVATAR_MIME_JPEG),
            (".jpeg", MODEL_AVATAR_MIME_JPEG),
            ("WEBP", MODEL_AVATAR_MIME_WEBP),
        ] {
            assert_eq!(avatar_mime_for_extension(ext), Some(mime));
        }
        for bad_ext in ["", "svg", "gif", "html", ".bmp"] {
            assert_eq!(avatar_mime_for_extension(bad_ext), None);
        }

        let valid_sha = "0123456789abcdef".repeat(4);
        for mime in MODEL_AVATAR_ALLOWED_MIMES {
            assert!(validate_avatar_mime(mime).is_ok());
            assert!(validate_avatar_meta(&ModelAvatarMeta {
                file: "avatar.webp".to_string(),
                mime: (*mime).to_string(),
                sha256: valid_sha.clone(),
            })
            .is_ok());
        }
        for bad_mime in [
            "",
            "text/html",
            "image/svg+xml",
            "image/gif",
            "IMAGE/PNG",
            "image/png ",
        ] {
            assert!(validate_avatar_mime(bad_mime).is_err(), "应拒绝 MIME：{bad_mime:?}");
            assert!(validate_avatar_meta(&ModelAvatarMeta {
                file: "avatar.png".to_string(),
                mime: bad_mime.to_string(),
                sha256: valid_sha.clone(),
            })
            .is_err());
        }

        assert!(validate_avatar_sha256(&valid_sha).is_ok());
        let short_sha = "a".repeat(MODEL_AVATAR_SHA256_HEX_LEN - 1);
        let long_sha = "a".repeat(MODEL_AVATAR_SHA256_HEX_LEN + 1);
        let upper_sha = "A".repeat(MODEL_AVATAR_SHA256_HEX_LEN);
        let non_hex_sha = format!("{}g", "a".repeat(MODEL_AVATAR_SHA256_HEX_LEN - 1));
        let space_sha = format!("{} ", "a".repeat(MODEL_AVATAR_SHA256_HEX_LEN - 1));
        let ctrl_sha = format!("{}\n", "a".repeat(MODEL_AVATAR_SHA256_HEX_LEN - 1));
        let nul_sha = format!("{}\0", "a".repeat(MODEL_AVATAR_SHA256_HEX_LEN - 1));
        for bad_sha in [
            "",
            short_sha.as_str(),
            long_sha.as_str(),
            upper_sha.as_str(),
            non_hex_sha.as_str(),
            space_sha.as_str(),
            ctrl_sha.as_str(),
            nul_sha.as_str(),
        ] {
            assert!(validate_avatar_sha256(bad_sha).is_err(), "应拒绝 sha256：{bad_sha:?}");
            assert!(validate_avatar_meta(&ModelAvatarMeta {
                file: "avatar.png".to_string(),
                mime: MODEL_AVATAR_MIME_PNG.to_string(),
                sha256: bad_sha.to_string(),
            })
            .is_err());
        }
    }

    #[test]
    fn meta_info_validates_version_normalizes_and_builds_summary() {
        let valid_sha = "0123456789abcdef".repeat(4);
        let mut info = ModelMetaInfo {
            version: MODEL_META_VERSION,
            display_name: Some("  星野  ".to_string()),
            tags: vec![" 动漫 ".to_string(), "动漫".to_string(), "".to_string()],
            note: Some("  测试备注  ".to_string()),
            voice_hint: Some(VoiceHint::Female),
            source: Some("  自备素材  ".to_string()),
            avatar: Some(ModelAvatarMeta {
                file: "avatar.webp".to_string(),
                mime: MODEL_AVATAR_MIME_WEBP.to_string(),
                sha256: valid_sha.clone(),
            }),
            updated_at: Some("2026-12-04T12:00:00Z".to_string()),
        };
        info.validate_and_normalize().unwrap();
        assert_eq!(info.display_name.as_deref(), Some("星野"));
        assert_eq!(info.tags, vec!["动漫"]);
        assert_eq!(info.note.as_deref(), Some("测试备注"));
        assert_eq!(info.source.as_deref(), Some("自备素材"));

        let summary = info.to_summary("hoshino");
        assert_eq!(summary.display_name, "星野");
        assert_eq!(summary.avatar_version.as_deref(), Some(valid_sha.as_str()));

        // 无 display_name 回退 model_id。
        let fallback = ModelMetaInfo::new_empty().to_summary("legacy-voice");
        assert_eq!(fallback, ModelMetaSummary::fallback("legacy-voice"));
        assert_eq!(fallback.display_name, "legacy-voice");

        // 不识别版本报错。
        let mut bad_ver = ModelMetaInfo::new_empty();
        bad_ver.version = 2;
        assert!(bad_ver.validate_and_normalize().is_err());

        // 坏头像文件名报错。
        let mut bad_avatar = ModelMetaInfo::new_empty();
        bad_avatar.avatar = Some(ModelAvatarMeta {
            file: "../escape.png".to_string(),
            mime: MODEL_AVATAR_MIME_PNG.to_string(),
            sha256: valid_sha,
        });
        assert!(bad_avatar.validate_and_normalize().is_err());
    }

    #[test]
    fn meta_input_patch_semantics_distinguish_omit_clear_and_set() {
        let mut info = ModelMetaInfo {
            version: MODEL_META_VERSION,
            display_name: Some("旧名".to_string()),
            tags: vec!["原标签".to_string()],
            note: Some("旧备注".to_string()),
            voice_hint: Some(VoiceHint::Male),
            source: Some("旧来源".to_string()),
            avatar: None,
            updated_at: None,
        };

        // 1. 全省略：不改动任何字段。
        let empty: ModelMetaInput = serde_json::from_str("{}").unwrap();
        assert!(empty.is_empty());
        empty.apply_to(&mut info).unwrap();
        assert_eq!(info.display_name.as_deref(), Some("旧名"));
        assert_eq!(info.tags, vec!["原标签"]);
        assert_eq!(info.note.as_deref(), Some("旧备注"));
        assert_eq!(info.voice_hint, Some(VoiceHint::Male));
        assert_eq!(info.source.as_deref(), Some("旧来源"));

        // 2. 用空串/空数组清除部分字段。
        let clear_by_empty: ModelMetaInput = serde_json::from_str(
            r#"{"display_name":"  ","tags":[],"voice_hint":""}"#,
        )
        .unwrap();
        clear_by_empty.apply_to(&mut info).unwrap();
        assert_eq!(info.display_name, None);
        assert!(info.tags.is_empty());
        assert_eq!(info.voice_hint, None);
        assert_eq!(info.note.as_deref(), Some("旧备注"));
        assert_eq!(info.source.as_deref(), Some("旧来源"));

        // 3. 重新设置后，用 JSON null 清除。
        let set_all: ModelMetaInput = serde_json::from_str(
            r#"{"display_name":"新名","tags":["a","b"],"note":"新注","voice_hint":"child","source":"新源"}"#,
        )
        .unwrap();
        set_all.apply_to(&mut info).unwrap();
        assert_eq!(info.display_name.as_deref(), Some("新名"));
        assert_eq!(info.voice_hint, Some(VoiceHint::Child));

        let clear_by_null: ModelMetaInput = serde_json::from_str(
            r#"{"display_name":null,"tags":null,"note":null,"voice_hint":null,"source":null}"#,
        )
        .unwrap();
        clear_by_null.apply_to(&mut info).unwrap();
        assert_eq!(info.display_name, None);
        assert!(info.tags.is_empty());
        assert_eq!(info.note, None);
        assert_eq!(info.voice_hint, None);
        assert_eq!(info.source, None);

        // 4. 任一字段超限时原子失败，不污染目标。
        info.display_name = Some("稳定值".to_string());
        let bad = ModelMetaInput {
            display_name: Some("改动值".to_string()),
            note: Some("长".repeat(MODEL_NOTE_MAX_CHARS + 1)),
            ..ModelMetaInput::default()
        };
        assert!(bad.apply_to(&mut info).is_err());
        assert_eq!(info.display_name.as_deref(), Some("稳定值"));
    }

    #[test]
    fn is_valid_registry_model_id_allows_legacy_ids_and_blocks_traversal_or_controls() {
        for valid in ["demo", "frieren-40k", "Legacy_Voice_01", "v2.0"] {
            assert!(is_valid_registry_model_id(valid), "应接受：{valid}");
        }
        for invalid in [
            "",
            ".",
            "..",
            "../escape",
            "a..b",
            "dir/model",
            "dir\\model",
            "bad\0id",
            "bad\nid",
            "bad\x1fid",
            "bad\x7fid",
        ] {
            assert!(!is_valid_registry_model_id(invalid), "应拒绝：{invalid:?}");
        }
    }
}
