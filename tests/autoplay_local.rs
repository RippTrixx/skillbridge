//! Generic Play on the local runtime: a cartridge with no `[sandbox]` table
//! is detected, installed (streamed), started with PRESS START, played by the
//! offline co-op walkthrough, ejected, and then QUICK LOADs from the cache.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use skillbridge::dispatch::dispatch;
use skillbridge::kernel::KernelEvent;
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::telemetry::TelemetrySampler;
use serde_json::{json, Value};

const APP: &str = r#"
import http.server, os
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        b = b"<h1>Generic cartridge</h1>"
        self.send_response(200); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def do_HEAD(self):
        self.send_response(200); self.end_headers()
    def log_message(self, *a): pass
http.server.HTTPServer(("0.0.0.0", int(os.environ["PORT"])), H).serve_forever()
"#;

fn make_cartridge(root: &std::path::Path) {
    let d = root.join("tiny-tool");
    std::fs::create_dir_all(d.join("skills/use-it")).unwrap();
    std::fs::write(
        d.join("workspace.toml"),
        "[workspace]\nslug = \"tiny-tool\"\nname = \"Tiny Tool\"\ndescription = \"An imported repo with no box settings\"\n",
    )
    .unwrap();
    std::fs::write(d.join("requirements.txt"), "").unwrap();
    std::fs::write(d.join("app.py"), APP).unwrap();
    std::fs::write(d.join("AGENTS.md"), "# How to use\nRun app.py and open it.\n").unwrap();
    std::fs::write(d.join("skills/use-it/SKILL.md"), "Use it well.").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn generic_play_installs_starts_and_quick_loads() {
    std::env::set_var("SKILLBRIDGE_SANDBOX", "local");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspaces");
    std::fs::create_dir_all(&root).unwrap();
    make_cartridge(&root);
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
    studio.set_model("simulated").await.unwrap();
    let tel = TelemetrySampler::new();
    let call = |cmd: &'static str, args: Value| {
        let studio = studio.clone();
        let tel = &tel;
        async move { dispatch(&studio, tel, cmd, &args).await }
    };

    // What Play will do, before playing.
    let plan = call("sandbox_plan", json!({ "slug": "tiny-tool" })).await.unwrap();
    assert_eq!(plan["kind"], "Python");
    assert_eq!(plan["start"], "python3 app.py");
    assert_eq!(plan["guides"], json!(["AGENTS.md", "skills/use-it/SKILL.md"]));

    // First play: install runs and streams.
    let s = call("sandbox_start", json!({ "slug": "tiny-tool" })).await.unwrap();
    assert_eq!(s["status"], "running");
    assert_eq!(s["play"]["setup_status"], "done");
    assert_eq!(s["play"]["quick_load"], false);
    let stages: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| if let KernelEvent::Sandbox(s) = e { (s.kind == "boot").then(|| s.stage.clone()) } else { None })
        .collect();
    assert!(stages.iter().any(|x| x.starts_with("INSTALLING")), "{stages:?}");
    assert!(stages.iter().any(|x| x == "Install complete"));
    let id = s["id"].as_str().unwrap().to_string();
    let port = s["host_port"].as_u64().unwrap();

    // Not started yet: nothing answers.
    let st = call("sandbox_app_status", json!({ "id": id })).await.unwrap();
    assert_eq!(st["listening"], false);
    // PRESS START.
    let s2 = call("sandbox_start_app", json!({ "id": id })).await.unwrap();
    assert_eq!(s2["play"]["started"], true);
    let mut up = false;
    for _ in 0..60 {
        if call("sandbox_app_status", json!({ "id": id })).await.unwrap()["listening"] == true {
            up = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(up, "app answered after PRESS START");
    let page = reqwest::get(format!("http://127.0.0.1:{port}/")).await.unwrap().text().await.unwrap();
    assert!(page.contains("Generic cartridge"));

    // Co-op walkthrough (no model key): real commands, real output.
    let mut history: Vec<Value> = vec![];
    let mut said = vec![];
    for _ in 0..6 {
        let step = call("sandbox_coop_step", json!({ "id": id, "goal": "show me what this does", "history": history })).await.unwrap();
        assert_eq!(step["simulated"], true);
        said.push(step["say"].as_str().unwrap().to_string());
        if step["done"] == true {
            break;
        }
        let cmd = step["run"].as_str().unwrap().to_string();
        let out = call("sandbox_exec", json!({ "id": id, "command": cmd })).await.unwrap();
        history.push(json!({ "command": cmd, "output": out["output"], "code": out["code"] }));
    }
    assert_eq!(history.len(), 3);
    assert!(history[1]["output"].as_str().unwrap().contains("How to use"), "read the repo's own guide: {history:?}");
    assert!(said.last().unwrap().contains("PRESS START"));

    // Eject keeps installed files for next time.
    call("sandbox_eject", json!({ "id": id, "save": true })).await.unwrap();
    assert!(root.join(".play-cache/tiny-tool/files/.venv").is_dir());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port as u16)).await.is_err(), "app stopped");

    // Second play: QUICK LOAD, no install.
    events.lock().unwrap().clear();
    let s = call("sandbox_start", json!({ "slug": "tiny-tool" })).await.unwrap();
    assert_eq!(s["play"]["setup_status"], "cached");
    assert_eq!(s["play"]["quick_load"], true);
    let stages: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| if let KernelEvent::Sandbox(s) = e { (s.kind == "boot").then(|| s.stage.clone()) } else { None })
        .collect();
    assert!(!stages.iter().any(|x| x.starts_with("INSTALLING")));
    let id = s["id"].as_str().unwrap().to_string();
    let v = call("sandbox_exec", json!({ "id": id, "command": "ls .venv/bin" })).await.unwrap();
    assert!(v["output"].as_str().unwrap().contains("python"));
    call("sandbox_eject", json!({ "id": id, "save": false })).await.unwrap();
    // A changed lock file means a fresh install next time.
    std::fs::write(root.join("tiny-tool/requirements.txt"), "\n").unwrap();
    let s = call("sandbox_start", json!({ "slug": "tiny-tool" })).await.unwrap();
    assert_eq!(s["play"]["setup_status"], "done");
    call("sandbox_eject", json!({ "id": s["id"], "save": false })).await.unwrap();
}
