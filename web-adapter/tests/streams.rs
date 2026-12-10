use axum::{body::Body, http::header};
use http_body_util::BodyExt;
use mozart_core::config::WebAdapterConfig;
use mozart_web_adapter::{rpc::RpcClient, streams::Streams};
use std::{io::Write, time::Duration};

fn setup() -> (tempfile::TempDir, std::path::PathBuf, Streams) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("subtitles.jsonl");
    let mut config = WebAdapterConfig::load_from(None).unwrap();
    config.subtitles_path = path.clone();
    config.web.sse_heartbeat_ms = 20;
    let rpc = RpcClient::new(config.clone());
    (dir, path, Streams::new(rpc, config))
}
async fn business_frame(body: &mut Body) -> String {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let data = body.frame().await.expect("stream ended").unwrap().into_data().unwrap();
            let text = String::from_utf8(data.to_vec()).unwrap();
            if !text.starts_with(':') { return text; }
        }
    }).await.expect("event did not arrive")
}
fn id(frame: &str) -> String { frame.lines().find_map(|line| line.strip_prefix("id: ")).unwrap().to_owned() }

#[tokio::test]
async fn replay_partial_line_resume_and_shutdown() {
    let (_dir, path, streams) = setup();
    std::fs::write(&path, b"{\"n\":1}\n{\"n\":2").unwrap();
    let mut writer = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    let response = streams.subtitles(None).await.unwrap();
    assert_eq!(response.headers()[header::CONTENT_TYPE], "text/event-stream");
    let mut body = response.into_body();
    assert!(business_frame(&mut body).await.contains("event: reset"));
    let first = business_frame(&mut body).await;
    assert!(first.contains("data: {\"n\":1}"));
    let cursor = id(&first); assert!(cursor.ends_with(":8"));
    assert!(tokio::time::timeout(Duration::from_millis(80), business_frame(&mut body)).await.is_err());
    writer.write_all(b"}\n").unwrap();
    writer.flush().unwrap();
    let second = business_frame(&mut body).await;
    assert!(second.contains("event: subtitle")); assert!(second.contains("data: {\"n\":2}"));
    drop(body);
    let mut resumed = streams.subtitles(Some(cursor)).await.unwrap().into_body();
    let replay = business_frame(&mut resumed).await;
    assert!(!replay.contains("reset")); assert!(replay.contains("data: {\"n\":2}"));
    streams.shutdown();
    assert!(tokio::time::timeout(Duration::from_secs(2), resumed.frame()).await.unwrap().is_none());
}

#[tokio::test]
async fn same_inode_rewrite_resets_and_bad_line_errors() {
    let (_dir, path, streams) = setup();
    std::fs::write(&path, b"{\"old\":1}\n").unwrap();
    let mut body = streams.subtitles(None).await.unwrap().into_body();
    business_frame(&mut body).await;
    let original = id(&business_frame(&mut body).await);
    std::fs::write(&path, b"{\"new\":123456789}\n").unwrap();
    let reset = business_frame(&mut body).await;
    assert!(reset.contains("event: reset"));
    let replacement = business_frame(&mut body).await;
    assert!(replacement.contains("data: {\"new\":123456789}"));
    assert_ne!(id(&replacement).split(':').next(), original.split(':').next());
    std::fs::write(&path, b"not json\n").unwrap();
    assert!(business_frame(&mut body).await.contains("event: reset"));
    let error = business_frame(&mut body).await;
    assert!(error.contains("event: error")); assert!(error.contains("SourceUnavailable"));
    assert!(body.frame().await.is_none()); streams.shutdown();
}

#[tokio::test]
async fn cursor_rejected_before_stream_headers_and_missing_file_waits() {
    let (_dir, path, streams) = setup();
    let mut body = streams.subtitles(None).await.unwrap().into_body();
    assert!(business_frame(&mut body).await.contains("event: reset"));
    std::fs::write(&path, b"{}\n").unwrap();
    let reset = business_frame(&mut body).await; assert!(reset.contains("event: reset"));
    let frame = loop {
        let frame = business_frame(&mut body).await;
        if frame.contains("event: subtitle") { break frame; }
        assert!(frame.contains("event: reset"));
    };
    let cursor = id(&frame);
    let generation = cursor.split(':').next().unwrap();
    let error = streams.subtitles(Some(format!("{generation}:1"))).await.unwrap_err();
    assert_eq!(error.code, "BadRequest");
    assert_eq!(streams.subtitles(Some("invalid".into())).await.unwrap_err().code, "BadRequest");
    streams.shutdown();
}

#[tokio::test]
async fn tail_mode_skips_large_archive_and_preserves_live_append_and_matching_cursor() {
    let tail_window = mozart_web_adapter::journal::TAIL_REPLAY_BYTES.get();
    let (_dir, path, streams) = setup();
    // Write > 2 * TAIL_REPLAY_BYTES so the trailing window strictly skips early records.
    let pad = "p".repeat(400);
    let mut file = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
    for seq in 0..800 {
        writeln!(file, "{}", serde_json::json!({"seq": seq, "pad": pad})).unwrap();
    }
    file.flush().unwrap();
    drop(file);
    let file_len = std::fs::metadata(&path).unwrap().len();
    assert!(file_len > tail_window * 2);

    let mut body = streams.subtitles_with_options(None, true, None).await.unwrap().into_body();
    assert!(business_frame(&mut body).await.contains("event: reset"));
    let first = business_frame(&mut body).await;
    let first_offset: u64 = id(&first).split(':').nth(1).unwrap().parse().unwrap();
    assert!(first_offset >= file_len - tail_window, "first offset {first_offset} before tail window");
    let first_data = first.lines().find_map(|line| line.strip_prefix("data: ")).unwrap();
    let first_seq = serde_json::from_str::<serde_json::Value>(first_data).unwrap()["seq"].as_u64().unwrap();
    assert!(first_seq > 100, "expected tail replay to skip early archive, got seq={first_seq}");

    // Drain up to seq 799 and capture its cursor.
    let mut last_cursor = id(&first);
    let mut last_seq = first_seq;
    while last_seq < 799 {
        let frame = business_frame(&mut body).await;
        last_cursor = id(&frame);
        let data = frame.lines().find_map(|line| line.strip_prefix("data: ")).unwrap();
        last_seq = serde_json::from_str::<serde_json::Value>(data).unwrap()["seq"].as_u64().unwrap();
    }
    assert_eq!(last_seq, 799);

    // Live append after tail replay arrives without reset.
    let mut writer = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(writer, "{{\"seq\":800}}").unwrap();
    writer.flush().unwrap();
    let live = business_frame(&mut body).await;
    assert!(live.contains("data: {\"seq\":800}"));

    // Mid-connection rewrite with another > 2 * TAIL_REPLAY_BYTES file resets to the new tail window.
    let mut rewritten = Vec::new();
    for seq in 1000..1800 {
        writeln!(rewritten, "{}", serde_json::json!({"seq": seq, "pad": pad})).unwrap();
    }
    assert!(rewritten.len() as u64 > tail_window * 2);
    std::fs::write(&path, &rewritten).unwrap();
    let reset_frame = business_frame(&mut body).await;
    assert!(reset_frame.contains("event: reset"));
    let after_reset = business_frame(&mut body).await;
    let after_data = after_reset.lines().find_map(|line| line.strip_prefix("data: ")).unwrap();
    let after_seq = serde_json::from_str::<serde_json::Value>(after_data).unwrap()["seq"].as_u64().unwrap();
    assert!(after_seq > 1100, "expected mid-stream reset to use tail window, got seq={after_seq}");
    drop(body);

    // Matching cursor from the earlier generation now mismatches and resets into the tail window.
    let mut stale_resumed = streams.subtitles_with_options(Some(last_cursor), true, None).await.unwrap().into_body();
    assert!(business_frame(&mut stale_resumed).await.contains("event: reset"));
    let stale_first = business_frame(&mut stale_resumed).await;
    let stale_data = stale_first.lines().find_map(|line| line.strip_prefix("data: ")).unwrap();
    let stale_seq = serde_json::from_str::<serde_json::Value>(stale_data).unwrap()["seq"].as_u64().unwrap();
    assert!(stale_seq > 1100);
    // Drain to 1799 and verify matching cursor resumes strictly without reset.
    let mut cur_cursor = id(&stale_first);
    let mut cur_seq = stale_seq;
    while cur_seq < 1799 {
        let frame = business_frame(&mut stale_resumed).await;
        cur_cursor = id(&frame);
        let data = frame.lines().find_map(|line| line.strip_prefix("data: ")).unwrap();
        cur_seq = serde_json::from_str::<serde_json::Value>(data).unwrap()["seq"].as_u64().unwrap();
    }
    drop(stale_resumed);
    let mut writer2 = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(writer2, "{{\"seq\":1800}}").unwrap();
    writer2.flush().unwrap();
    let mut resumed = streams.subtitles_with_options(Some(cur_cursor), true, None).await.unwrap().into_body();
    let next = business_frame(&mut resumed).await;
    assert!(!next.contains("event: reset"));
    assert!(next.contains("data: {\"seq\":1800}"));
    streams.shutdown();
}
