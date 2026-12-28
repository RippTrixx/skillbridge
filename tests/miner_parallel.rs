//! Parallel prove / retest batches: one queue split across several boxes of
//! a cartridge, each skill's status from its own run in its own box, every
//! box ejected when the batch ends (or crashes), none left behind.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use skillbridge::dispatch::dispatch;
use skillbridge::kernel::KernelEvent;
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::telemetry::TelemetrySampler;
use skillbridge::workspace::copy_dir;
use serde_json::{json, Value};

fn skill(lib: &Path, name: &str, status: &str, verify: &str) {
    let d = lib.join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("scripts")).unwrap();
    std::fs::write(
        d.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: test skill. Use when testing.\nmetadata:\n  skillbridge-cartridge: code-devops\n  skillbridge-verified: {status}\n---\n\n# {name}\n"),
    )
    .unwrap();
    // `bash -n` makes it a real check for the static guard (a script of
    // only sleep/touch/exit, or an environment probe like `uname`, is
    // rejected as proving nothing).
    std::fs::write(d.join("scripts").join("verify.sh"), format!("bash -n \"$0\"\n{verify}")).unwrap();
}

fn status(root: &Path, name: &str) -> String {
    let md = std::fs::read_to_string(root.join(".skill-library/skills").join(name).join("SKILL.md")).unwrap();
    md.lines().find_map(|l| l.trim().strip_prefix("skillbridge-verified:")).unwrap_or("").trim().trim_matches('"').to_string()
}

fn boots(events: &Arc<Mutex<Vec<KernelEvent>>>, from: usize) -> usize {
    events.lock().unwrap()[from..]
        .iter()
        .filter(|e| matches!(e, KernelEvent::Sandbox(s) if s.kind == "boot" && s.stage.contains("Reading cartridge")))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batches_split_across_boxes_and_leave_none_behind() {
    std::env::set_var("SKILLBRIDGE_SANDBOX", "local");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspaces");
    let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces");
    copy_dir(&seeds, &root, &["asset_graph.db"]).unwrap();
    let lib = root.join(".skill-library").join("skills");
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
    // Run a batch to the end; returns (miner status, most boxes seen at
    // once, most boxes the status listed at once).
    let run = |cmd: &'static str, args: Value| {
        let call = &call;
        async move {
            call(cmd, args).await.unwrap();
            let (mut most, mut listed) = (0usize, 0usize);
            for _ in 0..600 {
                most = most.max(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().len());
                let st = call("sandbox_miner_status", json!({})).await.unwrap();
                listed = listed.max(st["session_ids"].as_array().map(|a| a.len()).unwrap_or(0));
                if st["running"] == false {
                    return (st, most, listed);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("the batch never finished");
        }
    };
    let log_of = |st: &Value| st["log"].as_array().unwrap().iter().map(|l| l.as_str().unwrap_or("")).collect::<Vec<_>>().join("\n");
    let no_leaks = |what: &str| {
        let holds: Vec<_> = std::fs::read_dir(root.join(".sandboxes")).map(|r| r.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
        assert!(holds.is_empty(), "{what}: no box folder or hold folder left: {holds:?}");
    };

    // 1. SPLIT: 6 skills over 3 boxes. Each verify takes ~0.6 s, so one box
    //    would need ~3.6 s; three share the queue.
    let names: Vec<String> = (1..=6).map(|i| format!("par-{i}")).collect();
    for (i, n) in names.iter().enumerate() {
        let code = if i % 3 == 1 { 5 } else { 0 };
        skill(&lib, n, if code == 0 { "fail" } else { "pass" }, &format!("sleep 0.6\ntouch \"$OUT_DIR/{n}-was-here\"\nexit {code}\n"));
    }
    let before = events.lock().unwrap().len();
    let t = Instant::now();
    let (st, most, listed) = run("sandbox_skill_retest", json!({ "names": names, "p2": false, "workers": 3 })).await;
    let took = t.elapsed();
    let log = log_of(&st);
    assert_eq!(st["done"][0]["ok"], true, "{log}");
    assert_eq!(st["done"][0]["skills"], 6, "{log}");
    assert_eq!(boots(&events, before), 3, "three boxes, one each\n{log}");
    assert!(most >= 2 && listed >= 2, "boxes ran at the same time (seen {most}, listed {listed})\n{log}");
    assert!(log.contains("re-testing 6 skills in 3 boxes in parallel (3 asked for)"), "{log}");
    assert!(log.contains("[box 1]") && log.contains("[box 2]"), "{log}");
    assert!(log.contains("re-tested 6 of 6 skills in 3 boxes"), "{log}");
    assert!(took < Duration::from_millis(3500), "parallel: {took:?}\n{log}");
    for (i, n) in names.iter().enumerate() {
        assert_eq!(status(&root, n), if i % 3 == 1 { "fail" } else { "pass" }, "{n}: its own exit code");
    }
    assert!(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().is_empty());
    no_leaks("split");

    // Auto (no `workers`) on the local runtime: one box, as before.
    let before = events.lock().unwrap().len();
    let (st, _, _) = run("sandbox_skill_retest", json!({ "names": ["par-1", "par-2", "par-3"], "p2": false })).await;
    assert_eq!(boots(&events, before), 1, "{}", log_of(&st));
    assert!(log_of(&st).contains("re-testing 3 skills in one box"));

    // 2. A CRASHED WORKER BOX: box 1's second skill destroys its box. That
    //    worker swaps its box (statuses still from their own runs) and the
    //    other box carries on; nothing is left behind.
    skill(&lib, "crash-a", "fail", "sleep 0.3\nexit 0\n");
    skill(&lib, "crash-brk", "fail", "sleep 0.3\nrm -rf \"$PWD\"\nexit 0\n");
    for n in ["crash-c", "crash-d", "crash-e", "crash-f"] {
        skill(&lib, n, "fail", "sleep 0.3\nexit 0\n");
    }
    skill(&lib, "crash-g", "pass", "sleep 0.3\nexit 7\n");
    let before = events.lock().unwrap().len();
    let (st, _, _) = run("sandbox_skill_retest", json!({ "names": ["crash-a", "crash-brk", "crash-c", "crash-d", "crash-e", "crash-f", "crash-g"], "p2": false, "workers": 2 })).await;
    let log = log_of(&st);
    assert_eq!(st["done"][0]["ok"], true, "{log}");
    assert_eq!(st["done"][0]["skills"], 7, "{log}");
    assert!(log.contains("starting a fresh one"), "the broken box was replaced\n{log}");
    assert_eq!(boots(&events, before), 3, "two boxes + one replacement\n{log}");
    for n in ["crash-a", "crash-brk", "crash-c", "crash-d", "crash-e", "crash-f"] {
        assert_eq!(status(&root, n), "pass", "{n}\n{log}");
    }
    assert_eq!(status(&root, "crash-g"), "fail", "its own exit 7");
    assert!(!log.contains("left behind"), "{log}");
    assert!(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().is_empty());
    no_leaks("crashed box");

    // 3. HEAVY VERIFIES TAKE TURNS: two Ghidra skills in two boxes never run
    //    their verifies at the same time; the light ones don't wait.
    let stamp = tmp.path().join("stamps");
    std::fs::create_dir_all(&stamp).unwrap();
    for n in ["heavy-1", "heavy-2"] {
        let f = stamp.join(n);
        skill(&lib, n, "fail", &format!("# runs Ghidra analyzeHeadless\ndate +%s%N > {f}.start\nsleep 0.8\ndate +%s%N > {f}.end\nexit 0\n", f = f.display()));
    }
    // Heavy words are the cartridge's (its run config), never the engine's.
    std::fs::create_dir_all(root.join(".dos/run-config")).unwrap();
    std::fs::write(root.join(".dos/run-config/code-devops.toml"), "heavy_words = [\"analyzeheadless\"]\n").unwrap();
    std::env::set_var("SKILLBRIDGE_HEAVY_VERIFIES", "1");
    let (st, _, _) = run("sandbox_skill_retest", json!({ "names": ["heavy-1", "heavy-2"], "p2": false, "workers": 2 })).await;
    std::env::remove_var("SKILLBRIDGE_HEAVY_VERIFIES");
    assert!(log_of(&st).contains("at most 1 CPU-heavy verify(s) at once"), "{}", log_of(&st));
    assert_eq!(st["done"][0]["ok"], true, "{}", log_of(&st));
    let read = |n: &str, e: &str| std::fs::read_to_string(stamp.join(format!("{n}.{e}"))).unwrap().trim().parse::<u128>().unwrap();
    let (s1, e1, s2, e2) = (read("heavy-1", "start"), read("heavy-1", "end"), read("heavy-2", "start"), read("heavy-2", "end"));
    assert!(e1 <= s2 || e2 <= s1, "heavy verifies overlapped: {s1}-{e1} vs {s2}-{e2}");
    assert_eq!(status(&root, "heavy-1"), "pass");
    assert_eq!(status(&root, "heavy-2"), "pass");
    no_leaks("heavy");

    // 4. PROVE in parallel (SkillBridge only): every unproven skill of the
    //    cartridge, split across 2 boxes.
    for (n, code) in [("prv-1", 0), ("prv-2", 1), ("prv-3", 0), ("prv-4", 0)] {
        skill(&lib, n, "untested", &format!("sleep 0.3\nexit {code}\n"));
    }
    let before = events.lock().unwrap().len();
    let (st, _, _) = run("sandbox_skill_prove", json!({ "slug": "code-devops", "p2": false, "workers": 2 })).await;
    let log = log_of(&st);
    assert_eq!(st["done"][0]["ok"], true, "{log}");
    assert_eq!(boots(&events, before), 2, "{log}");
    assert!(log.contains("running 4 verify scripts in 2 boxes in parallel"), "{log}");
    assert_eq!(status(&root, "prv-1"), "pass");
    assert_eq!(status(&root, "prv-2"), "fail");
    assert_eq!(status(&root, "prv-3"), "pass");
    assert_eq!(status(&root, "prv-4"), "pass");
    assert_eq!(st["done"][0]["skills"], 3, "proved 3: {log}");
    assert!(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().is_empty());
    no_leaks("prove");

    // 5. A WORKER THAT PANICS (a SkillBridge bug) takes the job down, not the
    //    Miner: every worker's box is ejected, skills it never ran keep
    //    their status.
    for n in ["pan-1", "pan-2", "pan-boom", "pan-4", "pan-5", "pan-6"] {
        skill(&lib, n, "fail", "sleep 0.5\nexit 0\n");
    }
    std::env::set_var("SKILLBRIDGE_TEST_WORKER_PANIC", "pan-boom");
    let (st, _, _) = run("sandbox_skill_retest", json!({ "names": ["pan-1", "pan-2", "pan-boom", "pan-4", "pan-5", "pan-6"], "p2": false, "workers": 3 })).await;
    std::env::remove_var("SKILLBRIDGE_TEST_WORKER_PANIC");
    let log = log_of(&st);
    assert_eq!(st["done"][0]["ok"], false, "{log}");
    assert!(st["done"][0]["note"].as_str().unwrap().contains("crashed"), "{log}");
    assert!(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().is_empty(), "every worker box ejected\n{log}");
    assert_eq!(status(&root, "pan-boom"), "fail", "never run: old status");
    assert_eq!(status(&root, "pan-6"), "fail", "never run: old status");
    // The Miner is free for the next job.
    let (st, _, _) = run("sandbox_skill_retest", json!({ "names": ["pan-6"], "p2": false })).await;
    assert_eq!(st["done"][0]["ok"], true, "{}", log_of(&st));
    assert_eq!(status(&root, "pan-6"), "pass");
    assert!(call("sandbox_list", json!({})).await.unwrap().as_array().unwrap().is_empty());
}
