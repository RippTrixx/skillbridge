//! End-to-end smoke test of the `skillbridge` binary in a clean HOME:
//! --version and init (plain output when piped; init makes an empty library)
//! -> search -> serve (MCP initialize, tools/list, a search call) -> package
//! a proven skill and install it into another library -> the editing rule.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn sb(home: &Path, args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_skillbridge"))
        .args(args)
        .env("HOME", home)
        .env_remove("SKILLBRIDGE_HOME")
        .env_remove("SKILLBRIDGE_LIB")
        .env("PATH", "/usr/bin:/bin")
        .output()
        .expect("run skillbridge");
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn serve(home: &Path, input: &str) -> Vec<serde_json::Value> {
    let mut c = Command::new(env!("CARGO_BIN_EXE_skillbridge"))
        .arg("serve")
        .env("HOME", home)
        .env_remove("SKILLBRIDGE_HOME")
        .env_remove("SKILLBRIDGE_LIB")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn serve");
    c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let o = c.wait_with_output().unwrap();
    assert!(o.status.success(), "serve: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).lines().map(|l| serde_json::from_str(l).expect("one JSON reply per line")).collect()
}

/// A proven skill of the toy program `toy`, with its proof recorded.
fn proven_skill(lib: &Path, name: &str) {
    let d = lib.join("skills").join(name);
    std::fs::create_dir_all(d.join("scripts")).unwrap();
    std::fs::create_dir_all(d.join("assets")).unwrap();
    std::fs::write(
        d.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: \"Lists every flag of toy with what it does. Use when the user asks which options toy has.\"\nmetadata:\n  skillbridge-cartridge: \"toy\"\n  skillbridge-kind: \"dry\"\n  skillbridge-verified: \"pass\"\n  skillbridge-proof: \"scripts/verify.sh ran: exit 0\"\n  skillbridge-run: \"scripts/run.sh\"\n---\n\n# {name}\n\n## Prompts\nWhat flags does toy have?\nList the options of toy\n\n## Steps\n1. `toy --help`\n"),
    )
    .unwrap();
    std::fs::write(d.join("scripts/run.sh"), "#!/bin/sh\ntoy --help\n").unwrap();
    std::fs::write(d.join("scripts/verify.sh"), "#!/bin/sh\ntoy --help | grep -q -- --out\n").unwrap();
    std::fs::write(d.join("assets/verify.log"), "ok\n").unwrap();
    let hash = skillbridge::sandbox::miner::skill_proof_hash(&d);
    std::fs::write(d.join("assets/verify.proof"), format!("{hash}@toy-box")).unwrap();
}

#[test]
fn init_search_and_serve_in_a_clean_home() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("empty-home");
    std::fs::create_dir_all(&home).unwrap();

    // Piped (not a terminal): plain one-line version, no escape codes.
    let (code, out, _) = sb(&home, &["--version"]);
    assert_eq!(code, 0);
    assert_eq!(out, format!("skillbridge {}\n", env!("CARGO_PKG_VERSION")));

    // Empty library; init prints a plain header when piped.
    let (code, out, err) = sb(&home, &["init"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.starts_with(&format!("SkillBridge {}: mine any program", env!("CARGO_PKG_VERSION"))), "header: {out}");
    assert!(!out.contains('\x1b'), "no color when piped: {out}");
    assert!(out.contains("0 skill(s) in the library"), "{out}");
    let lib = home.join(".skillbridge/library");
    assert!(lib.join("skills").is_dir() && home.join(".skillbridge/config.toml").is_file());
    assert_eq!(std::fs::read_dir(lib.join("skills")).unwrap().count(), 0, "nothing is installed by init");
    let (code, out, err) = sb(&home, &["init", "--empty"]);
    assert_eq!(code, 0, "--empty is still accepted: {out}{err}");
    assert!(out.contains("already there, kept as is"), "{out}");
    let (code, out, _) = sb(&home, &["search", "convert", "a", "pdf", "to", "markdown"]);
    assert_eq!(code, 0);
    assert!(out.contains("library is empty"), "{out}");
    // MCP over stdio on the empty library.
    let r = serve(
        &home,
        concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"claude-code"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search","arguments":{"query":"convert a pdf to markdown"}}}"#,
            "\n"
        ),
    );
    assert_eq!(r.len(), 3, "the notification gets no reply: {r:?}");
    assert_eq!(r[0]["result"]["serverInfo"]["name"], "skillbridge");
    assert_eq!(r[0]["result"]["protocolVersion"], "2025-06-18");
    let names: Vec<&str> = r[1]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["search", "load", "run"]);
    assert_eq!(r[2]["result"]["isError"], false);
    assert_eq!(r[2]["result"]["content"][0]["text"], "[]");

    // A proven skill, packaged, then installed from that folder into another
    // clean HOME with --lib.
    proven_skill(&lib, "list-toy-options");
    let (code, out, err) = sb(&home, &["package", "toy"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("packaged 1 proven skill(s) of toy"), "{out}");
    let pkg = lib.join("packages/toy");
    assert!(pkg.join("manifest.json").is_file());
    let home2 = tmp.path().join("home2");
    let lib2 = tmp.path().join("my-lib");
    std::fs::create_dir_all(&home2).unwrap();
    let (code, out, err) = sb(&home2, &["--lib", lib2.to_str().unwrap(), "init"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("0 skill(s) in the library"), "{out}");
    let (code, out, err) = sb(&home2, &["--lib", lib2.to_str().unwrap(), "install", pkg.to_str().unwrap()]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains("installed package `toy`"), "{out}");
    assert!(out.contains("1 proven skill(s), 0 unproven"), "{out}");
    let (code, out, err) = sb(&home2, &["--lib", lib2.to_str().unwrap(), "install", tmp.path().join("nope").to_str().unwrap()]);
    assert_eq!(code, 1, "{out}");
    assert!(err.contains("not a SkillBridge package"), "{err}");
    let (code, out, _) = sb(&home2, &["--lib", lib2.to_str().unwrap(), "list"]);
    assert_eq!(code, 0);
    assert!(out.contains("proven     dry  toy          list-toy-options"), "{out}");
    let (_, out, _) = sb(&home2, &["--lib", lib2.to_str().unwrap(), "--json", "search", "what", "flags", "does", "toy", "have"]);
    let hits: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(hits[0]["skill"], "list-toy-options", "{out}");
    // No path of this machine in the library's index or the package manifest.
    let idx = std::fs::read_to_string(lib2.join("index.json")).unwrap();
    assert!(!idx.contains(tmp.path().to_str().unwrap()));
    let man = std::fs::read_to_string(lib2.join("packages/toy/manifest.json")).unwrap();
    assert!(!man.contains(tmp.path().to_str().unwrap()));

    // Editing rule: a changed script unproves; a changed intents.md doesn't.
    let k = lib2.join("skills/list-toy-options");
    std::fs::write(k.join("intents.md"), "- what can toy do\n").unwrap();
    let (_, out, err) = sb(&home2, &["--lib", lib2.to_str().unwrap(), "list"]);
    assert!(out.contains("proven     dry  toy          list-toy-options"), "{out}{err}");
    let run = k.join("scripts/run.sh");
    let body = std::fs::read_to_string(&run).unwrap();
    std::fs::write(&run, format!("{body}\n# edited\n")).unwrap();
    let (_, out, err) = sb(&home2, &["--lib", lib2.to_str().unwrap(), "list", "--all"]);
    assert!(err.contains("list-toy-options is unproven now"), "{err}");
    assert!(out.contains("unproven   dry  toy          list-toy-options"), "{out}");
}
