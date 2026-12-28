//! A retest batch runs every skill's verify in one box of its cartridge,
//! each skill's status from its own run, and leaves no box behind.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use skillbridge::dispatch::dispatch;
use skillbridge::kernel::KernelEvent;
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::telemetry::TelemetrySampler;
use skillbridge::workspace::copy_dir;
use serde_json::{json, Value};

fn skill(lib: &Path, name: &str, status: &str, verify: &str) {
    let d = lib.join(name);
    std::fs::create_dir_all(d.join("scripts")).unwrap();
    std::fs::write(
        d.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: test skill. Use when testing.\nmetadata:\n  skillbridge-cartridge: code-devops\n  skillbridge-verified: {status}\n---\n\n# {name}\n"),
    )
    .unwrap();
    std::fs::write(d.join("scripts").join("verify.sh"), verify).unwrap();
}

fn status(root: &Path, name: &str) -> String {
    let md = std::fs::read_to_string(root.join(".skill-library/skills").join(name).join("SKILL.md")).unwrap();
    md.lines().find_map(|l| l.trim().strip_prefix("skillbridge-verified:")).unwrap_or("").trim().trim_matches('"').to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retest_batch_uses_one_box_and_ejects_it() {
    std::env::set_var("SKILLBRIDGE_SANDBOX", "local");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspaces");
    let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces");
    copy_dir(&seeds, &root, &["asset_graph.db"]).unwrap();
    let lib = root.join(".skill-library").join("skills");
    // Each verify leaves a marker; the next one must still pass or fail on
    // its own script only.
    skill(&lib, "warm-a", "fail", "bash -n \"$0\"\ntouch \"$OUT_DIR/a-was-here\"\nexit 0\n");
    skill(&lib, "warm-b", "pass", "bash -n \"$0\"\nexit 4\n");
    skill(&lib, "warm-c", "untested", "bash -n \"$0\"\nexit 0\n");

    let events: Arc<Mutex<Vec<KernelEvent>>> = Arc::default();
    let ev = events.clone();
    let (studio, _sup) = Studio::new(
        StudioConfig { workspaces_root: root.clone(), builtin_exe: PathBuf::from(env!("CARGO_BIN_EXE_mcp-dummy")), builtin_args: vec![], pace: Duration::ZERO },
        Arc::new(move |e| ev.lock().unwrap().push(e)),
    )
    .unwrap();
    let tel = TelemetrySampler::new();
    let call = |cmd: &'static str, args: Value| {
        let studio = studio.clone();
        let tel = &tel;
        async move { dispatch(&studio, tel, cmd, &args).await }
    };

    let st = call("sandbox_skill_retest", json!({ "names": ["warm-a", "warm-b", "warm-c"], "p2": false })).await.unwrap();
    assert_eq!(st["running"], true);
    let mut seen_owner = None;
    let mut done = false;
    for _ in 0..300 {
        for s in call("sandbox_list", json!({})).await.unwrap().as_array().unwrap() {
            seen_owner = Some((s["owner"].clone(), s["no_timer"].clone(), s["expires_at"].clone()));
        }
        if call("sandbox_miner_status", json!({})).await.unwrap()["running"] == false {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(done, "the batch finished");
    let st = call("sandbox_miner_status", json!({})).await.unwrap();
    let r = &st["done"][0];
    assert_eq!(r["ok"], true, "{st}");
    assert_eq!(r["skills"], 3);
    if let Some((owner, no_timer, exp)) = seen_owner {
        assert_eq!(owner, "miner");
        assert_eq!(no_timer, true);
        assert_eq!(exp, 0);
    }
    // One box for the whole batch, and it's gone now.
    let boots = events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, KernelEvent::Sandbox(s) if s.kind == "boot" && s.stage.contains("Reading cartridge")))
        .count();
    assert_eq!(boots, 1, "one box per cartridge per batch");
    assert!(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().is_empty());
    // Each status from its own verify.
    assert_eq!(status(&root, "warm-a"), "pass");
    assert_eq!(status(&root, "warm-b"), "fail");
    assert_eq!(status(&root, "warm-c"), "pass");
    let log = st["log"].as_array().unwrap().iter().map(|l| l.as_str().unwrap_or("")).collect::<Vec<_>>().join("\n");
    assert!(log.contains("re-testing 3 skills in one box"), "{log}");

    // A verify that breaks its box: the next skill gets a fresh box (its
    // status still from its own run), and after MAX_RECYCLES (3) swaps the
    // batch stops, leaving what it didn't run as it was.
    let breaker = "bash -n \"$0\"\nrm -rf \"$PWD\"\nexit 0\n";
    for n in ["brk-1", "brk-2", "brk-3", "brk-4", "brk-5"] {
        skill(&lib, n, "fail", breaker);
    }
    skill(&lib, "after-break", "pass", "bash -n \"$0\"\nexit 2\n");
    let before = events.lock().unwrap().len();
    call("sandbox_skill_retest", json!({ "names": ["brk-1", "after-break", "brk-2", "brk-3", "brk-4", "brk-5"], "p2": false })).await.unwrap();
    let mut done = false;
    for _ in 0..300 {
        if call("sandbox_miner_status", json!({})).await.unwrap()["running"] == false {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(done);
    let st = call("sandbox_miner_status", json!({})).await.unwrap();
    let log = st["log"].as_array().unwrap().iter().map(|l| l.as_str().unwrap_or("")).collect::<Vec<_>>().join("\n");
    let boots = events.lock().unwrap()[before..]
        .iter()
        .filter(|e| matches!(e, KernelEvent::Sandbox(s) if s.kind == "boot" && s.stage.contains("Reading cartridge")))
        .count();
    assert_eq!(boots, 4, "first box + 3 replacements\n{log}");
    assert!(log.contains("starting a fresh one"), "{log}");
    assert!(log.contains("already been replaced 3 times"), "{log}");
    assert_eq!(status(&root, "brk-1"), "pass");
    assert_eq!(status(&root, "after-break"), "fail", "its own exit 2, in a fresh box");
    assert_eq!(status(&root, "brk-2"), "pass");
    assert_eq!(status(&root, "brk-3"), "pass");
    assert_eq!(status(&root, "brk-4"), "pass");
    assert_eq!(status(&root, "brk-5"), "fail", "never run: keeps its old status");
    assert_eq!(st["done"][0]["skills"], 5, "{st}");
    assert!(!log.contains("left behind"), "the batch ejected its own last box: {log}");
    assert!(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().is_empty(), "no box left behind");
    let holds: Vec<_> = std::fs::read_dir(root.join(".sandboxes")).map(|r| r.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
    assert!(holds.is_empty(), "no hold folder left: {holds:?}");

    // PROVE (SkillBridge only, no P2): every unproven skill of the cartridge
    // verified in one box, then the box ejected once.
    skill(&lib, "prv-1", "untested", "bash -n \"$0\"\nexit 0\n");
    skill(&lib, "prv-2", "untested", "bash -n \"$0\"\nexit 1\n");
    skill(&lib, "prv-3", "untested", "bash -n \"$0\"\nexit 0\n");
    let before = events.lock().unwrap().len();
    call("sandbox_skill_prove", json!({ "slug": "code-devops", "p2": false })).await.unwrap();
    let mut done = false;
    for _ in 0..300 {
        if call("sandbox_miner_status", json!({})).await.unwrap()["running"] == false {
            done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(done);
    let st = call("sandbox_miner_status", json!({})).await.unwrap();
    let boots = events.lock().unwrap()[before..]
        .iter()
        .filter(|e| matches!(e, KernelEvent::Sandbox(s) if s.kind == "boot" && s.stage.contains("Reading cartridge")))
        .count();
    assert_eq!(boots, 1, "{st}");
    assert_eq!(status(&root, "prv-1"), "pass");
    assert_eq!(status(&root, "prv-2"), "fail");
    assert_eq!(status(&root, "prv-3"), "pass");
    assert_eq!(st["done"][0]["ok"], true, "{st}");
    assert!(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().is_empty());
}
