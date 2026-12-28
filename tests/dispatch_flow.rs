//! The server shell's dispatcher: same command names and camelCase args the
//! UI sends to Tauri, so one UI drives both shells.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use skillbridge::dispatch::dispatch;
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::telemetry::TelemetrySampler;
use skillbridge::workspace::copy_dir;
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dispatch_matches_ui_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspaces");
    let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces");
    copy_dir(&seeds, &root, &["asset_graph.db"]).unwrap();
    let (studio, _sup) = Studio::new(
        StudioConfig {
            workspaces_root: root.clone(),
            builtin_exe: PathBuf::from(env!("CARGO_BIN_EXE_mcp-dummy")),
            builtin_args: vec![],
            pace: Duration::ZERO,
        },
        Arc::new(|_| {}),
    )
    .unwrap();
    let tel = TelemetrySampler::new();
    let call = |cmd: &'static str, args: Value| {
        let studio = studio.clone();
        let tel = &tel;
        async move { dispatch(&studio, tel, cmd, &args).await }
    };

    let list = call("list_workspaces", json!({})).await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 2);

    call("launch_cartridge", json!({ "workspaceId": "content-media" })).await.unwrap();
    let snap = call("get_snapshot", json!({})).await.unwrap();
    assert_eq!(snap["mounted"]["slug"], "content-media");

    let hero = call("get_cartridge_hero_summary", json!({ "workspaceId": "content-media" })).await.unwrap();
    assert!(hero.is_object());

    // camelCase args, as the UI sends them.
    let ws = call("create_workspace", json!({ "name": "Scratch", "description": "", "cloneFrom": null })).await.unwrap();
    assert_eq!(ws["slug"], "scratch");

    call("boot_run", json!({})).await.unwrap();
    let inbox = call("get_approval_inbox", json!({})).await.unwrap();
    assert!(!inbox.as_array().unwrap().is_empty(), "boot run should leave deliverables");

    let t = call("get_telemetry", json!({})).await.unwrap();
    assert!(t["ram_bytes"].as_u64().unwrap() > 0);

    // Clear errors for bad args, unknown commands and key commands.
    let e = call("mount_workspace", json!({})).await.unwrap_err().to_string();
    assert!(e.contains("slug"), "{e}");
    assert!(call("nope", json!({})).await.is_err());
    // Keys are read from the environment only: there is no command that saves one.
    let e = call("save_api_key", json!({ "provider": "anthropic", "key": "x" })).await.unwrap_err().to_string();
    assert!(e.contains("unknown command"), "{e}");

    studio.shutdown().await;
}
