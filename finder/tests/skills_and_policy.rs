use mozart_finder::skills::{AssetKind, DomainPolicy, SkillOrigin, SkillRegistry};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use tempfile::tempdir;

fn builtin_skills_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("skills")
}

#[test]
fn builtin_six_skills_load_cleanly_and_compile_policy() {
    let empty_user = tempdir().unwrap();
    let reg = SkillRegistry::load(&builtin_skills_dir(), empty_user.path(), None);

    assert!(
        reg.rejected.is_empty(),
        "no builtin skill should be rejected: {:?}",
        reg.rejected
    );

    let names: Vec<&str> = reg.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "anilist",
            "bangumi",
            "github",
            "huggingface",
            "modelscope",
            "wikimedia"
        ]
    );

    for skill in &reg.skills {
        assert!(skill.enabled);
        assert_eq!(skill.origin, SkillOrigin::Builtin);
        assert!(
            skill.markdown.len() <= mozart_finder::skills::MAX_SKILL_MARKDOWN_BYTES,
            "skill {} exceeds 6 KB markdown limit",
            skill.name
        );
    }

    // Verify exact API hosts
    assert!(reg.policy.match_api_host("huggingface.co").is_some());
    assert!(reg.policy.match_api_host("hf-mirror.com").is_some());
    assert!(reg.policy.match_api_host("www.modelscope.cn").is_some());
    assert!(reg.policy.match_api_host("api.github.com").is_some());
    assert!(reg.policy.match_api_host("api.bgm.tv").is_some());
    assert!(reg.policy.match_api_host("zh.wikipedia.org").is_some());
    assert!(reg.policy.match_api_host("commons.wikimedia.org").is_some());
    assert!(reg.policy.match_api_host("graphql.anilist.co").is_some());
    assert!(reg.policy.match_api_host("evil.example.com").is_none());
    assert!(reg.policy.match_api_host("127.0.0.1").is_none());

    // Verify exact and leading-wildcard download hosts
    assert!(reg.policy.is_download_host_allowed("huggingface.co"));
    assert!(reg.policy.is_download_host_allowed("cdn-lfs.hf.co"));
    assert!(reg.policy.is_download_host_allowed("cas-bridge.xethub.hf.co"));
    assert!(reg.policy.is_download_host_allowed("cdn.huggingface.co"));
    assert!(reg.policy.is_download_host_allowed("oss.modelscope.cn"));
    assert!(reg.policy.is_download_host_allowed("bucket.aliyuncs.com"));
    assert!(reg.policy.is_download_host_allowed("objects.githubusercontent.com"));
    assert!(reg.policy.is_download_host_allowed("lain.bgm.tv"));
    assert!(reg.policy.is_download_host_allowed("upload.wikimedia.org"));
    assert!(reg.policy.is_download_host_allowed("s4.anilist.co"));

    // Wildcard boundary negatives
    assert!(!reg.policy.is_download_host_allowed("hf.co"));
    assert!(!reg.policy.is_download_host_allowed("evil-hf.co"));
    assert!(!reg.policy.is_download_host_allowed("hf.co.attacker.com"));
    assert!(!reg.policy.is_download_host_allowed("evil.example.com"));
    assert!(!reg.policy.is_download_host_allowed("127.0.0.1"));

    // Token slots only attach to exact API hosts, never wildcard CDN hosts
    assert_eq!(reg.policy.token_slot_for_host("huggingface.co"), Some("hf_token"));
    assert_eq!(reg.policy.token_slot_for_host("www.modelscope.cn"), Some("modelscope_token"));
    assert_eq!(reg.policy.token_slot_for_host("api.github.com"), Some("github_token"));
    assert_eq!(reg.policy.token_slot_for_host("cdn-lfs.hf.co"), None);
    assert_eq!(reg.policy.token_slot_for_host("api.bgm.tv"), None);

    // Asset kind classification
    assert!(reg.policy.is_avatar_api_host("api.bgm.tv"));
    assert!(!reg.policy.is_avatar_api_host("huggingface.co"));
}

#[test]
fn rejects_executable_scripts_and_oversized_markdown() {
    let builtin = tempdir().unwrap();
    let user = tempdir().unwrap();

    // Skill with a .py script must be rejected
    let py_dir = user.path().join("bad-py");
    fs::create_dir_all(&py_dir).unwrap();
    fs::write(
        py_dir.join("SKILL.md"),
        "---\nname: bad-py\ndisplay_name: Bad Py\nasset_kinds: [rvc]\napi_hosts: [bad-py.example.com]\n---\nGuide\n",
    )
    .unwrap();
    fs::write(py_dir.join("scrape.py"), "print('nope')\n").unwrap();

    // Skill with a nested .sh script must be rejected
    let sh_dir = user.path().join("bad-sh");
    fs::create_dir_all(sh_dir.join("scripts")).unwrap();
    fs::write(
        sh_dir.join("SKILL.md"),
        "---\nname: bad-sh\ndisplay_name: Bad Sh\nasset_kinds: [rvc]\napi_hosts: [bad-sh.example.com]\n---\nGuide\n",
    )
    .unwrap();
    fs::write(sh_dir.join("scripts/run.sh"), "#!/bin/sh\necho hi\n").unwrap();

    // Skill with executable permission bit on a plain file must be rejected
    let exec_dir = user.path().join("bad-exec");
    fs::create_dir_all(&exec_dir).unwrap();
    fs::write(
        exec_dir.join("SKILL.md"),
        "---\nname: bad-exec\ndisplay_name: Bad Exec\nasset_kinds: [rvc]\napi_hosts: [bad-exec.example.com]\n---\nGuide\n",
    )
    .unwrap();
    let bin_file = exec_dir.join("helper");
    fs::write(&bin_file, "binary").unwrap();
    fs::set_permissions(&bin_file, Permissions::from_mode(0o755)).unwrap();

    // Skill with > 6 KB markdown must be rejected
    let big_dir = user.path().join("too-big");
    fs::create_dir_all(&big_dir).unwrap();
    let big_body = "x".repeat(7 * 1024);
    fs::write(
        big_dir.join("SKILL.md"),
        format!(
            "---\nname: too-big\ndisplay_name: Too Big\nasset_kinds: [rvc]\napi_hosts: [big.example.com]\n---\n{big_body}\n"
        ),
    )
    .unwrap();

    let reg = SkillRegistry::load(builtin.path(), user.path(), None);
    assert!(reg.skills.is_empty());
    assert_eq!(reg.rejected.len(), 4);
    assert!(reg.policy.match_api_host("bad-py.example.com").is_none());
    assert!(reg.policy.match_api_host("bad-sh.example.com").is_none());
    assert!(reg.policy.match_api_host("bad-exec.example.com").is_none());
    assert!(reg.policy.match_api_host("big.example.com").is_none());
}

#[test]
fn user_skill_overrides_builtin_and_enabled_sources_filters_policy() {
    let user = tempdir().unwrap();
    let hf_override = user.path().join("huggingface");
    fs::create_dir_all(&hf_override).unwrap();
    fs::write(
        hf_override.join("SKILL.md"),
        "---\n\
         name: huggingface\n\
         display_name: Custom HF Mirror\n\
         asset_kinds:\n  - rvc\n\
         api_hosts:\n  - custom-hf.example.org\n\
         download_hosts:\n  - custom-hf.example.org\n  - \"*.cdn.example.org\"\n\
         token_slot: hf_token\n\
         rate_limit_rpm: 45\n\
         ---\n\
         Custom mirror guide.\n",
    )
    .unwrap();

    let enabled = vec!["huggingface".to_string(), "bangumi".to_string()];
    let reg = SkillRegistry::load(&builtin_skills_dir(), user.path(), Some(&enabled));
    assert!(reg.rejected.is_empty());

    let hf = reg.skills.iter().find(|s| s.name == "huggingface").unwrap();
    assert_eq!(hf.origin, SkillOrigin::User);
    assert_eq!(hf.display_name, "Custom HF Mirror");
    assert_eq!(hf.asset_kinds, vec![AssetKind::Rvc]);
    assert!(hf.enabled);

    // Overridden host active; old default HF host gone; disabled github host gone
    assert!(reg.policy.match_api_host("custom-hf.example.org").is_some());
    assert!(reg.policy.is_download_host_allowed("edge.cdn.example.org"));
    assert!(reg.policy.match_api_host("huggingface.co").is_none());
    assert!(reg.policy.match_api_host("api.github.com").is_none());
    assert!(reg.policy.match_api_host("api.bgm.tv").is_some());

    // Compile empty enabled set produces empty policy
    let empty_policy = DomainPolicy::compile(&[]);
    assert!(empty_policy.match_api_host("custom-hf.example.org").is_none());
}
