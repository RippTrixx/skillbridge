//! Sandbox sessions on the local runtime: boot the Content & Media program,
//! use it over HTTP, run terminal commands, eject and keep /out.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use skillbridge::dispatch::dispatch;
use skillbridge::kernel::KernelEvent;
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::telemetry::TelemetrySampler;
use skillbridge::workspace::copy_dir;
use serde_json::{json, Value};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn insert_play_eject_keeps_out() {
    std::env::set_var("SKILLBRIDGE_SANDBOX", "local");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspaces");
    let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces");
    copy_dir(&seeds, &root, &["asset_graph.db"]).unwrap();
    let events: Arc<Mutex<Vec<KernelEvent>>> = Arc::default();
    let ev = events.clone();
    let (studio, _sup) = Studio::new(
        StudioConfig {
            workspaces_root: root.clone(),
            builtin_exe: PathBuf::from(env!("CARGO_BIN_EXE_mcp-dummy")),
            builtin_args: vec![],
            pace: Duration::ZERO,
        },
        Arc::new(move |e| ev.lock().unwrap().push(e)),
    )
    .unwrap();
    let tel = TelemetrySampler::new();
    let call = |cmd: &'static str, args: Value| {
        let studio = studio.clone();
        let tel = &tel;
        async move { dispatch(&studio, tel, cmd, &args).await }
    };

    let info = call("sandbox_info", json!({})).await.unwrap();
    assert_eq!(info["runtime"], "local");
    assert_eq!(info["isolated"], false);

    // Boot the cartridge's program.
    let s = call("sandbox_start", json!({ "slug": "content-media" })).await.unwrap();
    assert_eq!(s["status"], "running");
    let id = s["id"].as_str().unwrap().to_string();
    let port = s["host_port"].as_u64().unwrap();
    assert_eq!(s["app_url"], format!("http://127.0.0.1:{port}/"));
    assert!(s["expires_at"].as_i64().unwrap() > s["started_at"].as_i64().unwrap());
    let stages: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| if let KernelEvent::Sandbox(s) = e { (s.kind == "boot").then(|| s.stage.clone()) } else { None })
        .collect();
    assert!(stages.first().unwrap().contains("Reading cartridge"));
    assert_eq!(stages.last().unwrap(), "Ready");

    // Use the program live.
    let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
    let page = http.get(format!("http://127.0.0.1:{port}/")).send().await.unwrap().text().await.unwrap();
    assert!(page.contains("Shorts Studio"));
    let r = http.post(format!("http://127.0.0.1:{port}/make")).form(&[("url", "https://youtu.be/x")]).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 303);
    let files = call("sandbox_files", json!({ "id": id })).await.unwrap();
    assert_eq!(files.as_array().unwrap().len(), 3);

    // Terminal: runs inside the cartridge copy, never the real cartridge.
    let out = call("sandbox_exec", json!({ "id": id, "command": "ls sandbox && echo hi > made-in-box.txt" })).await.unwrap();
    assert!(out["output"].as_str().unwrap().contains("app.py"));
    assert!(!root.join("content-media").join("made-in-box.txt").exists());
    // Keys from the console's own environment are not visible in the box.
    std::env::set_var("DOS_SECRET_PROBE", "leak");
    let env = call("sandbox_exec", json!({ "id": id, "command": "env" })).await.unwrap();
    assert!(!env["output"].as_str().unwrap().contains("DOS_SECRET_PROBE"));

    let before = s["expires_at"].as_i64().unwrap();
    let ext = call("sandbox_extend", json!({ "id": id, "minutes": 15 })).await.unwrap();
    assert!(ext["expires_at"].as_i64().unwrap() >= before + 14 * 60_000);

    // Eject: keep /out, wipe the box.
    let rep = call("sandbox_eject", json!({ "id": id, "save": true })).await.unwrap();
    assert_eq!(rep["saved"].as_array().unwrap().len(), 3);
    let saved_to = root.join(rep["saved_to"].as_str().unwrap());
    assert!(saved_to.join("short-01.json").is_file());
    assert!(!root.join(".sandboxes").join(&id).exists(), "scratch folder wiped");
    assert!(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().is_empty());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port as u16)).await.is_err(), "program stopped");

    // Terminal-only cartridge, eject without saving.
    let s = call("sandbox_start", json!({ "slug": "code-devops" })).await.unwrap();
    assert!(s["app_url"].is_null());
    let id = s["id"].as_str().unwrap().to_string();
    let out = call("sandbox_exec", json!({ "id": id, "command": "echo $OUT_DIR; echo x > $OUT_DIR/a.txt" })).await.unwrap();
    assert!(out["output"].as_str().unwrap().contains("/out"));
    let rep = call("sandbox_eject", json!({ "id": id, "save": false })).await.unwrap();
    assert!(rep["saved"].as_array().unwrap().is_empty());
    assert!(call("sandbox_exec", json!({ "id": id, "command": "true" })).await.is_err());
}
