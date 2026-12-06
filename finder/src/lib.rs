//! `mozart-finder` — 基于 `rig-core` 的独立按需 AI 权重检索与原料工作区子进程（SPEC-14）。

pub mod agent;
pub mod daemon_client;
pub mod error;
pub mod net;
pub mod secrets;
pub mod sessions;
pub mod skills;
pub mod workspace;
pub mod server;

use mozart_core::config::Config;
use serde_json::json;

/// 供 `--print-config` 输出的非敏感运行配置摘要（绝不包含任何密钥）。
pub fn config_description(config: &Config) -> Result<String, serde_json::Error> {
    let finder = config.effective_finder();
    let import = config.effective_model_import();
    serde_json::to_string_pretty(&json!({
        "finder": {
            "enabled": finder.enabled,
            "socket": config.finder_socket(),
            "idle_timeout_secs": finder.idle_timeout_secs,
            "builtin_skills_dir": finder.builtin_skills_dir,
            "user_skills_dir": finder.user_skills_dir,
            "staging_dir": finder.staging_dir,
            "sessions_dir": finder.sessions_dir,
            "secrets_path": finder.secrets_path,
            "max_staging_bytes": finder.max_staging_bytes,
            "max_tool_steps": finder.max_tool_steps,
            "max_sessions": finder.max_sessions,
            "llm_base_url": finder.llm_base_url,
            "llm_model": finder.llm_model,
            "enabled_sources": finder.enabled_sources,
        },
        "daemon_socket": config.daemon_socket(),
        "max_upload_bytes": import.max_upload_bytes,
    }))
}
