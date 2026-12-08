use mozart_finder::net::{NetError, SafeHttpClient};
use mozart_finder::secrets::SecretsStore;
use mozart_finder::skills::{
    AssetKind, DomainPolicy, SkillOrigin, SkillRegistry, BROWSER_USER_AGENT,
    DEFAULT_SKILL_PRIORITY, MAX_SKILL_MARKDOWN_BYTES,
};
use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn builtin_skills_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("skills")
}

#[test]
fn builtin_eight_skills_load_cleanly_in_priority_order_and_compile_default_policy() {
    let empty_user = tempdir().unwrap();
    let reg = SkillRegistry::load(&builtin_skills_dir(), empty_user.path(), None);
    let reg_empty_list = SkillRegistry::load(&builtin_skills_dir(), empty_user.path(), Some(&[]));

    assert!(
        reg.rejected.is_empty(),
        "no builtin skill should be rejected: {:?}",
        reg.rejected
    );

    let names: Vec<&str> = reg.skills.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "modelscope",
            "moegirl",
            "baike",
            "huggingface",
            "anilist",
            "github",
            "bangumi",
            "wikimedia"
        ]
    );

    let enabled_names: Vec<&str> = reg.enabled_skills().map(|s| s.name.as_str()).collect();
    assert_eq!(
        enabled_names,
        vec![
            "modelscope",
            "moegirl",
            "baike",
            "huggingface",
            "anilist",
            "github"
        ]
    );

    // Empty enabled_sources list behaves identically to None (activates default_enabled skills).
    let enabled_names_empty: Vec<&str> = reg_empty_list
        .enabled_skills()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(enabled_names_empty, enabled_names);

    for skill in &reg.skills {
        assert_eq!(skill.origin, SkillOrigin::Builtin);
        assert!(
            skill.markdown.len() <= MAX_SKILL_MARKDOWN_BYTES,
            "skill {} exceeds 6 KB markdown limit",
            skill.name
        );
        let expected_default = !matches!(skill.name.as_str(), "bangumi" | "wikimedia");
        assert_eq!(skill.default_enabled, expected_default, "skill {}", skill.name);
        assert_eq!(skill.enabled, expected_default, "skill {}", skill.name);
    }

    // Verify SkillSummary exposes priority, default_enabled, and region metadata.
    let summaries = reg.summaries(|slot| slot == "hf_token");
    assert_eq!(summaries.len(), 8);
    let ms = summaries.iter().find(|s| s.name == "modelscope").unwrap();
    assert_eq!(ms.priority, 10);
    assert!(ms.default_enabled);
    assert_eq!(ms.region.as_deref(), Some("domestic"));
    assert!(ms.enabled);

    let hf = summaries.iter().find(|s| s.name == "huggingface").unwrap();
    assert_eq!(hf.priority, 20);
    assert!(hf.token_configured);
    assert_eq!(hf.region.as_deref(), Some("domestic"));

    let bgm = summaries.iter().find(|s| s.name == "bangumi").unwrap();
    assert_eq!(bgm.priority, 80);
    assert!(!bgm.default_enabled);
    assert!(!bgm.enabled);
    assert_eq!(bgm.region.as_deref(), Some("global"));

    let wiki = summaries.iter().find(|s| s.name == "wikimedia").unwrap();
    assert_eq!(wiki.priority, 90);
    assert!(!wiki.default_enabled);
    assert!(!wiki.enabled);
    assert_eq!(wiki.region.as_deref(), Some("global"));

    // Verify exact API hosts active by default (domestic + fast global)
    assert!(reg.policy.match_api_host("www.modelscope.cn").is_some());
    assert!(reg.policy.match_api_host("modelscope.cn").is_some());
    assert!(reg.policy.match_api_host("hf-mirror.com").is_some());
    assert!(reg.policy.match_api_host("huggingface.co").is_some());
    assert!(reg.policy.match_api_host("api.github.com").is_some());
    assert!(reg.policy.match_api_host("zh.moegirl.org.cn").is_some());
    assert!(reg.policy.match_api_host("baike.baidu.com").is_some());
    assert!(reg.policy.match_api_host("graphql.anilist.co").is_some());

    // Optional global sources are disabled by default
    assert!(reg.policy.match_api_host("api.bgm.tv").is_none());
    assert!(reg.policy.match_api_host("zh.wikipedia.org").is_none());
    assert!(reg.policy.match_api_host("en.wikipedia.org").is_none());
    assert!(reg.policy.match_api_host("commons.wikimedia.org").is_none());
    assert!(reg.policy.match_api_host("evil.example.com").is_none());
    assert!(reg.policy.match_api_host("127.0.0.1").is_none());

    // Verify exact and leading-wildcard download hosts
    assert!(reg.policy.is_download_host_allowed("hf-mirror.com"));
    assert!(reg.policy.is_download_host_allowed("cdn.hf-mirror.com"));
    assert!(reg.policy.is_download_host_allowed("huggingface.co"));
    assert!(reg.policy.is_download_host_allowed("cdn.huggingface.co"));
    assert!(reg.policy.is_download_host_allowed("cdn-lfs.huggingface.co"));
    assert!(reg.policy.is_download_host_allowed("cdn-lfs-us-1.huggingface.co"));
    assert!(reg.policy.is_download_host_allowed("cdn-lfs.hf.co"));
    assert!(reg.policy.is_download_host_allowed("cas-bridge.xethub.hf.co"));
    assert!(reg.policy.is_download_host_allowed("edge.hf.co"));
    assert!(reg.policy.is_download_host_allowed("www.modelscope.cn"));
    assert!(reg.policy.is_download_host_allowed("oss.modelscope.cn"));
    assert!(reg.policy.is_download_host_allowed("bucket.aliyuncs.com"));
    assert!(reg.policy.is_download_host_allowed("objects.githubusercontent.com"));
    assert!(reg.policy.is_download_host_allowed("storage.moegirl.org.cn"));
    assert!(reg.policy.is_download_host_allowed("img.moegirl.org.cn"));
    assert!(reg.policy.is_download_host_allowed("commons.moegirl.org.cn"));
    assert!(reg.policy.is_download_host_allowed("bkimg.cdn.bcebos.com"));
    assert!(reg.policy.is_download_host_allowed("img0.bcebos.com"));
    assert!(reg.policy.is_download_host_allowed("s4.anilist.co"));

    // Disabled optional sources must not enter download allowlist by default
    assert!(!reg.policy.is_download_host_allowed("lain.bgm.tv"));
    assert!(!reg.policy.is_download_host_allowed("upload.wikimedia.org"));

    // Wildcard boundary negatives
    assert!(!reg.policy.is_download_host_allowed("hf.co"));
    assert!(!reg.policy.is_download_host_allowed("evil-hf.co"));
    assert!(!reg.policy.is_download_host_allowed("hf.co.attacker.com"));
    assert!(!reg.policy.is_download_host_allowed("hf-mirror.com.attacker.com"));
    assert!(!reg.policy.is_download_host_allowed("bcebos.com"));
    assert!(!reg.policy.is_download_host_allowed("evil.example.com"));
    assert!(!reg.policy.is_download_host_allowed("127.0.0.1"));

    // Browser User-Agent policy applies only to baike hosts (API + download)
    assert_eq!(
        reg.policy.user_agent_for_host("baike.baidu.com"),
        Some(BROWSER_USER_AGENT)
    );
    assert_eq!(
        reg.policy.user_agent_for_host("BAIKE.BAIDU.COM."),
        Some(BROWSER_USER_AGENT)
    );
    assert_eq!(
        reg.policy.user_agent_for_host("bkimg.cdn.bcebos.com"),
        Some(BROWSER_USER_AGENT)
    );
    assert_eq!(
        reg.policy.user_agent_for_host("img2.bcebos.com"),
        Some(BROWSER_USER_AGENT)
    );
    assert_eq!(reg.policy.user_agent_for_host("bcebos.com"), None);
    assert_eq!(reg.policy.user_agent_for_host("zh.moegirl.org.cn"), None);
    assert_eq!(reg.policy.user_agent_for_host("www.modelscope.cn"), None);
    assert_eq!(reg.policy.user_agent_for_host("hf-mirror.com"), None);

    // Token slots only attach to exact API hosts, never wildcard CDN hosts
    assert_eq!(reg.policy.token_slot_for_host("hf-mirror.com"), Some("hf_token"));
    assert_eq!(reg.policy.token_slot_for_host("huggingface.co"), Some("hf_token"));
    assert_eq!(reg.policy.token_slot_for_host("www.modelscope.cn"), Some("modelscope_token"));
    assert_eq!(reg.policy.token_slot_for_host("api.github.com"), Some("github_token"));
    assert_eq!(reg.policy.token_slot_for_host("cdn-lfs.hf.co"), None);
    assert_eq!(reg.policy.token_slot_for_host("cas-bridge.xethub.hf.co"), None);
    assert_eq!(reg.policy.token_slot_for_host("baike.baidu.com"), None);
    assert_eq!(reg.policy.token_slot_for_host("zh.moegirl.org.cn"), None);

    // Asset kind classification
    assert!(reg.policy.is_avatar_api_host("zh.moegirl.org.cn"));
    assert!(reg.policy.is_avatar_api_host("baike.baidu.com"));
    assert!(reg.policy.is_avatar_api_host("graphql.anilist.co"));
    assert!(!reg.policy.is_avatar_api_host("www.modelscope.cn"));
    assert!(!reg.policy.is_avatar_api_host("hf-mirror.com"));

    // Prompt sections separate Voice Model Sources and Avatar Image Sources in priority order
    let rvc_order: Vec<&str> = reg
        .enabled_skills_for_kind(AssetKind::Rvc)
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(rvc_order, vec!["modelscope", "huggingface", "github"]);

    let avatar_order: Vec<&str> = reg
        .enabled_skills_for_kind(AssetKind::Avatar)
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(avatar_order, vec!["moegirl", "baike", "anilist"]);

    let prompt = reg.render_prompt_sections();
    let voice_idx = prompt.find("Voice Model Sources").unwrap();
    let avatar_idx = prompt.find("Avatar Image Sources").unwrap();
    assert!(voice_idx < avatar_idx);
    assert!(prompt.contains("Character Profile & Avatar Image Sources"));
    assert!(prompt.contains("人物情报快查"));

    let ms_idx = prompt.find("### 1. ModelScope (`modelscope`)").unwrap();
    let hf_idx = prompt.find("### 2. Hugging Face (`huggingface`)").unwrap();
    let gh_idx = prompt.find("### 3. GitHub (`github`)").unwrap();
    assert!(ms_idx < hf_idx && hf_idx < gh_idx);

    let moe_idx = prompt.find("### 1. 萌娘百科 (`moegirl`)").unwrap();
    let baike_idx = prompt.find("### 2. 百度百科 (`baike`)").unwrap();
    let ani_idx = prompt.find("### 3. AniList (`anilist`)").unwrap();
    assert!(avatar_idx < moe_idx && moe_idx < baike_idx && baike_idx < ani_idx);

    assert!(prompt.contains("pageimages|extracts|categories"));
    assert!(prompt.contains("NEVER request `prop=revisions`"));
    assert!(prompt.contains("card[]") && prompt.contains("外文名"));
    assert!(prompt.contains("alternative") && prompt.contains("media(perPage: 3"));

    assert!(!prompt.contains("(`bangumi`)"));
    assert!(!prompt.contains("(`wikimedia`)"));
    assert!(!prompt.contains("`bangumi`"));
    assert!(!prompt.contains("`wikimedia`"));
}

#[test]
fn explicit_enabled_sources_activates_optional_global_skills_and_scopes_policies() {
    let empty_user = tempdir().unwrap();
    let enabled = vec!["bangumi".to_string(), "wikimedia".to_string()];
    let reg = SkillRegistry::load(&builtin_skills_dir(), empty_user.path(), Some(&enabled));
    assert!(reg.rejected.is_empty());

    let active: Vec<&str> = reg.enabled_skills().map(|s| s.name.as_str()).collect();
    assert_eq!(active, vec!["bangumi", "wikimedia"]);

    assert!(reg.policy.match_api_host("api.bgm.tv").is_some());
    assert!(reg.policy.match_api_host("zh.wikipedia.org").is_some());
    assert!(reg.policy.match_api_host("en.wikipedia.org").is_some());
    assert!(reg.policy.match_api_host("commons.wikimedia.org").is_some());
    assert!(reg.policy.is_avatar_api_host("api.bgm.tv"));
    assert!(reg.policy.is_download_host_allowed("lain.bgm.tv"));
    assert!(reg.policy.is_download_host_allowed("upload.wikimedia.org"));

    // Non-selected default skills and their UA policies are inactive
    assert!(reg.policy.match_api_host("www.modelscope.cn").is_none());
    assert!(reg.policy.match_api_host("hf-mirror.com").is_none());
    assert!(reg.policy.match_api_host("zh.moegirl.org.cn").is_none());
    assert!(reg.policy.match_api_host("baike.baidu.com").is_none());
    assert_eq!(reg.policy.user_agent_for_host("baike.baidu.com"), None);
    assert_eq!(reg.policy.user_agent_for_host("bkimg.cdn.bcebos.com"), None);

    let prompt = reg.render_prompt_sections();
    assert!(!prompt.contains("Voice Model Sources"));
    let bgm_idx = prompt.find("### 1. Bangumi (`bangumi`)").unwrap();
    let wiki_idx = prompt.find("### 2. Wikimedia / Wikipedia (`wikimedia`)").unwrap();
    assert!(bgm_idx < wiki_idx);
    assert!(prompt.contains("infobox[]"));
    assert!(prompt.contains("Read `title`, `description` (one-line identity), `extract`"));
    // Disabled domestic/default sources must NOT be recommended when only bangumi/wikimedia are enabled
    let header_before_guides = &prompt[..bgm_idx];
    assert!(header_before_guides.contains("`bangumi`"));
    assert!(header_before_guides.contains("`wikimedia`"));
    assert!(!header_before_guides.contains("`baike`"));
    assert!(!header_before_guides.contains("`moegirl`"));
    assert!(!header_before_guides.contains("`anilist`"));
}

#[test]
fn rejects_executable_scripts_oversized_markdown_and_invalid_frontmatter() {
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

    // Skill with invalid region must be rejected
    let bad_region_dir = user.path().join("bad-region");
    fs::create_dir_all(&bad_region_dir).unwrap();
    fs::write(
        bad_region_dir.join("SKILL.md"),
        "---\nname: bad-region\ndisplay_name: Bad Region\nasset_kinds: [rvc]\napi_hosts: [region.example.com]\nregion: mars\n---\nGuide\n",
    )
    .unwrap();

    // Skill with arbitrary/unsupported user_agent must be rejected
    let bad_ua_dir = user.path().join("bad-ua");
    fs::create_dir_all(&bad_ua_dir).unwrap();
    fs::write(
        bad_ua_dir.join("SKILL.md"),
        "---\nname: bad-ua\ndisplay_name: Bad UA\nasset_kinds: [avatar]\napi_hosts: [ua.example.com]\nuser_agent: custom-spoof\n---\nGuide\n",
    )
    .unwrap();

    let reg = SkillRegistry::load(builtin.path(), user.path(), None);
    assert!(reg.skills.is_empty());
    assert_eq!(reg.rejected.len(), 6);
    assert!(reg.policy.match_api_host("bad-py.example.com").is_none());
    assert!(reg.policy.match_api_host("bad-sh.example.com").is_none());
    assert!(reg.policy.match_api_host("bad-exec.example.com").is_none());
    assert!(reg.policy.match_api_host("big.example.com").is_none());
    assert!(reg.policy.match_api_host("region.example.com").is_none());
    assert!(reg.policy.match_api_host("ua.example.com").is_none());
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
    assert_eq!(hf.priority, DEFAULT_SKILL_PRIORITY);
    assert!(hf.default_enabled);
    assert_eq!(hf.region, None);
    assert_eq!(hf.user_agent, None);
    assert!(hf.enabled);

    // Overridden host active; old default HF host gone; disabled github host gone
    assert!(reg.policy.match_api_host("custom-hf.example.org").is_some());
    assert!(reg.policy.is_download_host_allowed("edge.cdn.example.org"));
    assert!(reg.policy.match_api_host("huggingface.co").is_none());
    assert!(reg.policy.match_api_host("hf-mirror.com").is_none());
    assert!(reg.policy.match_api_host("api.github.com").is_none());
    assert!(reg.policy.match_api_host("api.bgm.tv").is_some());

    // Compile empty enabled set produces empty policy
    let empty_policy = DomainPolicy::compile(&[]);
    assert!(empty_policy.match_api_host("custom-hf.example.org").is_none());
}

#[tokio::test]
async fn circuit_breaker_marks_unreachable_host_and_fast_fails_subsequent_requests() {
    let builtin = tempdir().unwrap();
    let user = tempdir().unwrap();
    let dead_dir = user.path().join("dead-source");
    fs::create_dir_all(&dead_dir).unwrap();
    fs::write(
        dead_dir.join("SKILL.md"),
        "---\n\
         name: dead-source\n\
         display_name: Dead Source\n\
         asset_kinds: [rvc]\n\
         api_hosts: [circuit-breaker-test.invalid]\n\
         download_hosts: [circuit-breaker-test.invalid]\n\
         ---\n\
         Unreachable RFC 2606 test host.\n",
    )
    .unwrap();

    let reg = SkillRegistry::load(builtin.path(), user.path(), None);
    assert!(reg.rejected.is_empty());

    let secrets_dir = tempdir().unwrap();
    let secrets = SecretsStore::load(secrets_dir.path().join("secrets.json")).unwrap();
    let client = SafeHttpClient::new().unwrap();

    // First attempt hits DNS failure on reserved .invalid TLD and trips the circuit breaker.
    let first_err = client
        .http_read(
            &reg.policy,
            &secrets,
            "GET",
            "https://circuit-breaker-test.invalid/api",
            None,
            None,
        )
        .await
        .unwrap_err();
    match first_err {
        NetError::SourceUnavailable { host, .. } => {
            assert_eq!(host, "circuit-breaker-test.invalid");
        }
        other => panic!("expected SourceUnavailable on first unreachable call, got {other:?}"),
    }
    assert!(client.is_host_unreachable("circuit-breaker-test.invalid"));

    // Second attempt immediately fast-fails from the circuit breaker without waiting on DNS/TCP.
    let started = Instant::now();
    let second_err = client
        .http_read(
            &reg.policy,
            &secrets,
            "GET",
            "https://circuit-breaker-test.invalid/api",
            None,
            None,
        )
        .await
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "tripped circuit breaker should fail fast, took {elapsed:?}"
    );
    match second_err {
        NetError::SourceUnavailable { host, reason } => {
            assert_eq!(host, "circuit-breaker-test.invalid");
            assert!(
                reason.contains("temporarily skipped"),
                "expected cached fast-fail reason, got: {reason}"
            );
        }
        other => panic!("expected cached SourceUnavailable, got {other:?}"),
    }

    // Download path also honors the tripped circuit breaker immediately.
    let dl_err = client
        .open_download_stream(
            &reg.policy,
            &secrets,
            "https://circuit-breaker-test.invalid/voice.pth",
        )
        .await
        .err()
        .expect("expected SourceUnavailable on tripped download host");
    assert!(matches!(
        dl_err,
        NetError::SourceUnavailable { ref host, ref reason }
            if host == "circuit-breaker-test.invalid" && reason.contains("temporarily skipped")
    ));

    // Security checks still reject insecure schemes and disallowed hosts before circuit breaker.
    assert!(matches!(
        client
            .http_read(
                &reg.policy,
                &secrets,
                "GET",
                "http://circuit-breaker-test.invalid/api",
                None,
                None
            )
            .await,
        Err(NetError::InsecureScheme(_))
    ));
    assert!(matches!(
        client
            .http_read(
                &reg.policy,
                &secrets,
                "GET",
                "https://evil.example.com/api",
                None,
                None
            )
            .await,
        Err(NetError::HostNotAllowed(_))
    ));

    client.clear_unreachable_hosts();
    assert!(!client.is_host_unreachable("circuit-breaker-test.invalid"));
}
