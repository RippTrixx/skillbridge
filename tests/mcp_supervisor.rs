//! MCP supervisor against the dummy stdio server binary.

use std::path::PathBuf;

use skillbridge::mcp_bus::{AppStatus, Supervisor};
use skillbridge::workspace::AppConfig;
use serde_json::json;

fn dummy() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mcp-dummy"))
}

fn app(name: &str, command: &str, args: &[&str]) -> AppConfig {
    AppConfig {
        name: name.into(),
        command: command.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        env: Default::default(),
        icon: "cog".into(),
        ready_label: "Active".into(),
        autostart: true,
    }
}

#[tokio::test]
async fn spawn_handshake_list_call_and_stop() {
    let (sup, mut events) = Supervisor::new(dummy(), vec![]);
    let tools = sup.start(&app("Video Engine", "builtin", &["video"])).await.unwrap();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"cut_clip"), "{names:?}");

    // Explicit command path works too.
    let path = dummy().to_string_lossy().into_owned();
    sup.start(&app("Git", &path, &["git"])).await.unwrap();
    assert_eq!(sup.running().await, vec!["Git".to_string(), "Video Engine".to_string()]);

    match sup.statuses().await.get("Video Engine").unwrap() {
        AppStatus::Running { label, server, tools } => {
            assert_eq!(label, "Active");
            assert_eq!(server, "sim-video");
            assert_eq!(tools.len(), 4);
        }
        other => panic!("unexpected {other:?}"),
    }

    let out = sup.call_tool("Video Engine", "cut_clip", json!({"start": "01:14"})).await.unwrap();
    assert_eq!(out["structuredContent"]["tool"], "cut_clip");
    assert_eq!(out["structuredContent"]["arguments"]["start"], "01:14");
    assert!(sup.call_tool("Nope", "x", json!({})).await.is_err());

    // Clean shutdown on unmount.
    sup.stop_all().await;
    assert!(sup.running().await.is_empty());
    assert!(sup.statuses().await.is_empty());

    let mut saw_stopped = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(ev.status, AppStatus::Stopped) {
            saw_stopped = true;
        }
    }
    assert!(saw_stopped);
}

#[tokio::test]
async fn bad_command_reports_error_without_panicking() {
    let (sup, _ev) = Supervisor::new(dummy(), vec![]);
    sup.start_all(&[app("Ghost", "definitely-not-a-real-binary-xyz", &[])]).await;
    assert!(matches!(sup.statuses().await.get("Ghost"), Some(AppStatus::Error { .. })));
    assert!(sup.running().await.is_empty());
}
