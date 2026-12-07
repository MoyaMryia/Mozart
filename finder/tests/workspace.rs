use mozart_core::model_meta::{
    ModelMetaInfo, MODEL_DISPLAY_NAME_MAX_CHARS, MODEL_NOTE_MAX_CHARS, MODEL_TAGS_MAX_COUNT,
    MODEL_TAG_MAX_CHARS,
};
use mozart_finder::workspace::{
    CurateRequest, InspectResult, Workspace, WorkspaceConfig,
};
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use tempfile::tempdir;
use zip::write::SimpleFileOptions;
use zip::ZipWriter;

const MINIMAL_PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde";

fn write_stub_import_script(tools_dir: &Path) {
    fs::create_dir_all(tools_dir).unwrap();
    let script = r#"#!/usr/bin/env python3
import argparse, json, pathlib, sys
p = argparse.ArgumentParser()
p.add_argument("--check-only", action="store_true")
p.add_argument("--source", required=True)
p.add_argument("--model-id", required=True)
p.add_argument("--index", default=None)
args, _ = p.parse_known_args()
data = pathlib.Path(args.source).read_bytes()
if b"BAD_V1" in data:
    print(json.dumps({"event": "error", "code": "InvalidArgument", "reason": "RVC v1 unsupported"}))
    sys.exit(2)
print(json.dumps({
    "event": "done",
    "model_id": args.model_id,
    "sample_rate": 40000,
    "emb_channels": 768,
    "has_index": args.index is not None,
    "has_sculptor": False
}))
"#;
    fs::write(tools_dir.join("import_model.py"), script).unwrap();
}

fn create_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).unwrap();
    let mut zip = ZipWriter::new(file);
    let opts = SimpleFileOptions::default();
    for (name, data) in entries {
        zip.start_file(*name, opts).unwrap();
        zip.write_all(data).unwrap();
    }
    zip.finish().unwrap();
}

fn make_workspace(root: &Path, with_stub_tools: bool) -> Workspace {
    let staging_dir = root.join("staging");
    let tools_dir = root.join("tools");
    if with_stub_tools {
        write_stub_import_script(&tools_dir);
    }
    let mut cfg = WorkspaceConfig::with_defaults(staging_dir, 64 * 1024 * 1024);
    cfg.min_free_disk_bytes = 1024;
    cfg.python_bin = PathBuf::from("python3");
    cfg.tools_dir = tools_dir;
    Workspace::new(cfg)
}

#[tokio::test]
async fn workspace_zip_inspect_selective_curate_and_preflight_stub() {
    let tmp = tempdir().unwrap();
    let ws = make_workspace(tmp.path(), true);
    ws.ensure_layout().unwrap();

    // Multi-speaker collection archive
    let zip_path = tmp.path().join("staging/downloads/collection.zip");
    create_zip(
        &zip_path,
        &[
            ("speaker_a/voice_a.pth", b"GOOD_RVC_V2_WEIGHT_A"),
            ("speaker_a/added_IVF.index", b"INDEX_DATA_A"),
            ("speaker_a/cover.png", MINIMAL_PNG),
            ("speaker_b/voice_b.pth", b"BAD_V1_WEIGHT"),
        ],
    );

    // Read-only inspect lists all entries safely
    let inspected = ws.inspect("downloads/collection.zip").await.unwrap();
    match inspected {
        InspectResult::Zip {
            entries,
            total_files,
            bomb_risk,
            ..
        } => {
            assert_eq!(total_files, 4);
            assert!(!bomb_risk);
            assert_eq!(entries.len(), 4);
        }
        other => panic!("expected Zip inspect result, got {other:?}"),
    }

    // Curate without zip_pth_entry fails on multi-.pth zip
    assert!(ws
        .curate(
            CurateRequest {
                source_path: "downloads/collection.zip".to_string(),
                ..CurateRequest::default()
            },
            &[]
        )
        .await
        .is_err());

    // Selective curate speaker_a passes preflight and extracts PNG avatar
    let manifest_a = ws
        .curate(
            CurateRequest {
                source_path: "downloads/collection.zip".to_string(),
                zip_pth_entry: Some("speaker_a/voice_a.pth".to_string()),
                zip_index_entry: Some("speaker_a/added_IVF.index".to_string()),
                zip_avatar_entry: Some("speaker_a/cover.png".to_string()),
                model_id: Some("speaker-a".to_string()),
                display_name: Some("Sample Voice A".to_string()),
                source_id: Some("huggingface".to_string()),
                repo_id: Some("example-org/voice-pack".to_string()),
                license: Some("MIT".to_string()),
                ..CurateRequest::default()
            },
            &["speaker-a".to_string()], // collision with existing installed model!
        )
        .await
        .unwrap();

    assert_eq!(manifest_a.model_id, "speaker-a-2");
    assert_eq!(manifest_a.preflight.status, "ok");
    assert_eq!(manifest_a.preflight.compatible, Some(true));
    assert_eq!(manifest_a.preflight.sample_rate, Some(40000));
    assert!(manifest_a.preflight.has_index);
    assert_eq!(manifest_a.avatar_mime.as_deref(), Some("image/png"));

    let (avatar_bytes, avatar_mime) = ws.read_item_avatar(&manifest_a.item_id).unwrap();
    assert_eq!(avatar_mime, "image/png");
    assert_eq!(avatar_bytes, MINIMAL_PNG);

    // Selective curate speaker_b detects incompatible checkpoint via stub
    let manifest_b = ws
        .curate(
            CurateRequest {
                source_path: "downloads/collection.zip".to_string(),
                zip_pth_entry: Some("speaker_b/voice_b.pth".to_string()),
                model_id: Some("speaker-b".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();
    assert_eq!(manifest_b.preflight.status, "failed");
    assert_eq!(manifest_b.preflight.compatible, Some(false));

    // Deleting staging item returns freed bytes
    let freed = ws.delete_item(&manifest_a.item_id).unwrap();
    assert!(freed > 0);
    assert!(ws.get_item(&manifest_a.item_id).is_err());
}

#[tokio::test]
async fn workspace_blocks_path_traversal_symlinks_and_svg_images() {
    let tmp = tempdir().unwrap();
    let ws = make_workspace(tmp.path(), false);
    ws.ensure_layout().unwrap();

    // Outside file and symlink inside staging
    let outside = tmp.path().join("outside.pth");
    fs::write(&outside, b"OUTSIDE").unwrap();
    let link_inside = tmp.path().join("staging/downloads/link.pth");
    symlink(&outside, &link_inside).unwrap();

    // Path traversal & symlink must be rejected
    assert!(ws.inspect("../outside.pth").await.is_err());
    assert!(ws.inspect("/etc/passwd").await.is_err());
    assert!(ws.inspect("downloads/link.pth").await.is_err());

    // Zip with ../ path traversal entry
    let evil_zip = tmp.path().join("staging/downloads/evil.zip");
    create_zip(&evil_zip, &[("../evil.pth", b"TRAVERSAL")]);
    match ws.inspect("downloads/evil.zip").await.unwrap() {
        InspectResult::Zip { bomb_risk, warnings, .. } => {
            assert!(bomb_risk);
            assert!(!warnings.is_empty());
        }
        other => panic!("expected Zip result, got {other:?}"),
    }
    assert!(ws
        .curate(
            CurateRequest {
                source_path: "downloads/evil.zip".to_string(),
                ..CurateRequest::default()
            },
            &[]
        )
        .await
        .is_err());

    // Real .pth + SVG / fake PNG rejection + real PNG acceptance
    fs::write(tmp.path().join("staging/downloads/clean.pth"), b"WEIGHT").unwrap();
    fs::write(
        tmp.path().join("staging/downloads/vector.svg"),
        b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>",
    )
    .unwrap();
    fs::write(
        tmp.path().join("staging/downloads/fake.png"),
        b"<svg xmlns='http://www.w3.org/2000/svg'/>",
    )
    .unwrap();
    fs::write(tmp.path().join("staging/downloads/real.png"), MINIMAL_PNG).unwrap();

    // Inspect .svg and fake.png -> invalid
    match ws.inspect("downloads/vector.svg").await.unwrap() {
        InspectResult::Image { valid, reason, .. } => {
            assert!(!valid);
            assert!(reason.unwrap().contains("SVG"));
        }
        other => panic!("expected Image result, got {other:?}"),
    }
    match ws.inspect("downloads/fake.png").await.unwrap() {
        InspectResult::Image { valid, .. } => assert!(!valid),
        other => panic!("expected Image result, got {other:?}"),
    }
    match ws.inspect("downloads/real.png").await.unwrap() {
        InspectResult::Image { valid, mime, .. } => {
            assert!(valid);
            assert_eq!(mime.as_deref(), Some("image/png"));
        }
        other => panic!("expected Image result, got {other:?}"),
    }

    // Curate rejects SVG and fake PNG avatars
    assert!(ws
        .curate(
            CurateRequest {
                source_path: "downloads/clean.pth".to_string(),
                avatar_path: Some("downloads/vector.svg".to_string()),
                ..CurateRequest::default()
            },
            &[]
        )
        .await
        .is_err());
    assert!(ws
        .curate(
            CurateRequest {
                source_path: "downloads/clean.pth".to_string(),
                avatar_path: Some("downloads/fake.png".to_string()),
                ..CurateRequest::default()
            },
            &[]
        )
        .await
        .is_err());

    // Curate accepts real PNG avatar and falls back cleanly when toolchain unavailable
    let curated = ws
        .curate(
            CurateRequest {
                source_path: "downloads/clean.pth".to_string(),
                avatar_path: Some("downloads/real.png".to_string()),
                model_id: Some("sample-clean".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();
    assert_eq!(curated.avatar_mime.as_deref(), Some("image/png"));
    assert_eq!(curated.preflight.status, "toolchain_unavailable");
    assert_eq!(curated.preflight.compatible, None);
}

#[tokio::test]
async fn workspace_clamps_and_dedups_tags_against_core_meta_limits_and_formats_rfc3339() {
    let tmp = tempdir().unwrap();
    let ws = make_workspace(tmp.path(), false);
    ws.ensure_layout().unwrap();
    fs::write(tmp.path().join("staging/downloads/tagged.pth"), b"WEIGHT").unwrap();

    let long_tag = "a".repeat(MODEL_TAG_MAX_CHARS + 15);
    let long_name = "声".repeat(MODEL_DISPLAY_NAME_MAX_CHARS + 10);
    let long_note = "注".repeat(MODEL_NOTE_MAX_CHARS + 20);
    let raw_tags = vec![
        "  ".to_string(),
        "warm".to_string(),
        "warm".to_string(), // duplicate
        long_tag.clone(),
        format!("{}extra", &long_tag[..MODEL_TAG_MAX_CHARS]), // duplicate after clamping
        "t3".to_string(),
        "t4".to_string(),
        "t5".to_string(),
        "t6".to_string(),
        "t7".to_string(),
        "t8".to_string(),
        "t9-overflow".to_string(),
        "t10-overflow".to_string(),
    ];

    let manifest = ws
        .curate(
            CurateRequest {
                source_path: "downloads/tagged.pth".to_string(),
                model_id: Some("tagged-voice".to_string()),
                display_name: Some(long_name),
                tags: raw_tags,
                note: Some(long_note),
                source_id: Some("huggingface".to_string()),
                repo_id: Some("example-org/tagged".to_string()),
                ..CurateRequest::default()
            },
            &[],
        )
        .await
        .unwrap();

    assert_eq!(manifest.tags.len(), MODEL_TAGS_MAX_COUNT);
    assert_eq!(
        manifest.display_name.chars().count(),
        MODEL_DISPLAY_NAME_MAX_CHARS
    );
    assert!(manifest
        .tags
        .iter()
        .all(|t| !t.is_empty() && t.chars().count() <= MODEL_TAG_MAX_CHARS));
    assert!(!manifest.tags.iter().any(|t| t == "t9-overflow"));

    // Must pass mozart-core strict ModelMetaInfo validation without error
    let mut info = ModelMetaInfo::new_empty();
    manifest.to_meta_input().apply_to(&mut info).unwrap();
    assert_eq!(info.tags.len(), MODEL_TAGS_MAX_COUNT);

    // downloaded_at uses human-readable RFC 3339 UTC format (YYYY-MM-DDTHH:MM:SSZ)
    let view = manifest.to_http_view();
    let ts = view["downloaded_at"].as_str().unwrap();
    assert_eq!(ts.len(), 20, "expected RFC 3339 UTC timestamp, got {ts}");
    assert!(ts.ends_with('Z'));
    assert_eq!(&ts[4..5], "-");
    assert_eq!(&ts[7..8], "-");
    assert_eq!(&ts[10..11], "T");
    assert_eq!(&ts[13..14], ":");
    assert_eq!(&ts[16..17], ":");
}
