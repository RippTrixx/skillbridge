//! Agent tools (SKILLBRIDGE_P2_TOOLS) end to end on the local runtime: a batch
//! token tied to one box, the MCP calls a Claude Code session makes
//! (initialize, tools/list, box_exec, verify_check), the step history, and
//! the token closing. verify_check must never change SKILL.md.
//! (The miner itself refuses tools mode on the local runtime; the handler is
//! exercised here directly so no container is needed.)

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use skillbridge::dispatch::dispatch;
use skillbridge::sandbox::boxtool::{self, BoxCtx, Reply};
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::telemetry::TelemetrySampler;
use skillbridge::workspace::copy_dir;
use serde_json::{json, Value};

async fn call_tool(token: &str, id: u64, name: &str, args: Value) -> Value {
    let body = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}}).to_string();
    match boxtool::handle(token, true, body.as_bytes()).await {
        Reply::Json(v) => v,
        r => panic!("{r:?}"),
    }
}

fn text(v: &Value) -> String {
    v["result"]["content"][0]["text"].as_str().unwrap_or("").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn box_exec_and_verify_check_over_a_batch_token() {
    std::env::set_var("SKILLBRIDGE_SANDBOX", "local");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspaces");
    let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces");
    copy_dir(&seeds, &root, &["asset_graph.db"]).unwrap();
    let (studio, _sup) = Studio::new(
        StudioConfig { workspaces_root: root.clone(), builtin_exe: PathBuf::from(env!("CARGO_BIN_EXE_mcp-dummy")), builtin_args: vec![], pace: Duration::ZERO },
        Arc::new(|_| {}),
    )
    .unwrap();
    let tel = TelemetrySampler::new();
    let s = dispatch(&studio, &tel, "sandbox_start", &json!({ "slug": "code-devops" })).await.unwrap();
    let id = s["id"].as_str().unwrap().to_string();
    let out_skills = studio.sandbox.out_dir(&id).await.unwrap().join("skills");
    std::fs::create_dir_all(&out_skills).unwrap();

    let tok = boxtool::open(BoxCtx { sandbox: studio.sandbox.clone(), box_id: id.clone(), slug: "code-devops".into(), out_skills: out_skills.clone(), max_calls: 6 });
    let t = tok.token().to_string();

    // initialize + tools/list
    let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"claude-code"}}}).to_string();
    let Reply::Json(v) = boxtool::handle(&t, true, init.as_bytes()).await else { panic!() };
    assert_eq!(v["result"]["serverInfo"]["name"], "skillbridge");
    let Reply::Json(v) = boxtool::handle(&t, true, br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await else { panic!() };
    assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 2);

    // box_exec: runs in the box (its out dir), helpers dir is on PATH.
    let r = call_tool(&t, 3, "box_exec", json!({"command": "echo $PATH | cut -d: -f1; echo hi > $OUT_DIR/made.txt; exit 3"})).await;
    let out = text(&r);
    assert!(out.starts_with("exit 3\n"), "{out}");
    assert!(out.contains("/opt/sb-helpers"));
    assert!(out_skills.parent().unwrap().join("made.txt").is_file());

    // A skill written through box_exec, then checked.
    let mk = "mkdir -p $OUT_DIR/skills/demo/scripts && printf -- '---\\nname: demo\\ndescription: d\\nmetadata:\\n  skillbridge-vein: docs/a.md\\n---\\nbody\\n' > $OUT_DIR/skills/demo/SKILL.md && printf '#!/usr/bin/env bash\\nset -e\\nbash -n \"$0\"\\n' > $OUT_DIR/skills/demo/scripts/verify.sh";
    assert!(text(&call_tool(&t, 4, "box_exec", json!({"command": mk})).await).starts_with("exit 0"));
    let md_before = std::fs::read(out_skills.join("demo/SKILL.md")).unwrap();
    let vc = text(&call_tool(&t, 5, "verify_check", json!({"skill": "demo"})).await);
    assert!(vc.starts_with("verify_check: pass (exit 0)"), "{vc}");
    assert_eq!(std::fs::read(out_skills.join("demo/SKILL.md")).unwrap(), md_before, "verify_check must not touch SKILL.md");
    assert!(!out_skills.join("demo/assets/verify.log").exists(), "verify_check writes no log");
    // A trivial verify: the same note prove gives.
    std::fs::write(out_skills.join("demo/scripts/verify.sh"), "#!/usr/bin/env bash\necho ok\n").unwrap();
    let vc2 = text(&call_tool(&t, 6, "verify_check", json!({"skill": "demo"})).await);
    assert!(vc2.contains(skillbridge::sandbox::miner::TRIVIAL_VERIFY_NOTE), "{vc2}");
    // Bad skill names are refused before anything runs.
    let bad = call_tool(&t, 7, "verify_check", json!({"skill": "../etc"})).await;
    assert_eq!(bad["error"]["code"], -32602);

    // Step history: every call, in order.
    let turns = tok.turns();
    assert_eq!(turns.len(), 4);
    assert_eq!(turns[0].code, Some(3));
    assert_eq!(turns[2].command, "verify_check demo");

    // Budget: max_calls 6 -> two more, then the model is told to finish.
    let _ = call_tool(&t, 8, "box_exec", json!({"command": "true"})).await;
    let _ = call_tool(&t, 9, "box_exec", json!({"command": "true"})).await;
    let spent = call_tool(&t, 10, "box_exec", json!({"command": "true"})).await;
    assert!(text(&spent).contains("step budget"));
    assert_eq!(spent["result"]["isError"], true);
    assert_eq!(tok.calls(), 6);

    // The batch ends: the token is gone.
    drop(tok);
    assert_eq!(boxtool::handle(&t, true, br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#).await, Reply::NotFound);
    let _ = dispatch(&studio, &tel, "sandbox_eject", &json!({ "id": id, "save": false })).await;
}
