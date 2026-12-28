//! Podman runtime against a stand-in `podman` script: the right commands go
//! out, keys travel by environment only, and eject removes the container.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use skillbridge::dispatch::dispatch;
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::telemetry::TelemetrySampler;
use skillbridge::workspace::copy_dir;
use serde_json::json;

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn podman_commands() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let log = tmp.path().join("podman.log");
    let fake = tmp.path().join("podman");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho \"ARGS $*\" >> {log}\necho \"KEY=${{ANTHROPIC_API_KEY:-none}}\" >> {log}\ncase \"$1\" in exec) echo inside;; esac\nexit 0\n",
            log = log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::env::set_var("SKILLBRIDGE_PODMAN", &fake);
    std::env::set_var("SKILLBRIDGE_SANDBOX", "podman");
    std::env::set_var("ANTHROPIC_API_KEY", "test-anth-key");

    let root = tmp.path().join("workspaces");
    let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces");
    copy_dir(&seeds, &root, &["asset_graph.db"]).unwrap();
    // Ask for the key in this copy of the terminal-only cartridge.
    let toml = root.join("code-devops").join("workspace.toml");
    let t = std::fs::read_to_string(&toml).unwrap().replace("ttl_minutes = 20", "ttl_minutes = 20\nkeys = [\"anthropic\"]");
    std::fs::write(&toml, t).unwrap();

    let (studio, _sup) = Studio::new(
        StudioConfig { workspaces_root: root.clone(), builtin_exe: PathBuf::from(env!("CARGO_BIN_EXE_mcp-dummy")), builtin_args: vec![], pace: Duration::ZERO },
        Arc::new(|_| {}),
    )
    .unwrap();
    let tel = TelemetrySampler::new();
    let s = dispatch(&studio, &tel, "sandbox_start", &json!({ "slug": "code-devops" })).await.unwrap();
    assert_eq!(s["runtime"], "podman");
    assert_eq!(s["isolated"], true);
    let id = s["id"].as_str().unwrap().to_string();
    let out = dispatch(&studio, &tel, "sandbox_exec", &json!({ "id": id, "command": "uname" })).await.unwrap();
    assert!(out["output"].as_str().unwrap().contains("inside"));
    dispatch(&studio, &tel, "sandbox_eject", &json!({ "id": id })).await.unwrap();

    let l = std::fs::read_to_string(&log).unwrap();
    let run = l.lines().find(|x| x.starts_with("ARGS run ")).expect("podman run issued");
    assert!(run.contains("--network none"));
    assert!(run.contains("--cap-drop ALL"));
    assert!(run.contains("--memory 512m"));
    assert!(run.contains("-e ANTHROPIC_API_KEY "));
    assert!(!run.contains("test-anth-key"), "key never on the command line");
    assert!(run.contains("docker.io/library/alpine:3.20 sh -c sleep infinity"));
    assert!(l.contains("KEY=test-anth-key"), "key reaches podman by env");
    assert!(l.contains(&format!("ARGS exec dos-{id} sh -c [ -f /cartridge/.dos/env.sh ] && . /cartridge/.dos/env.sh; uname")), "commands source the gear env");
    assert!(l.contains(&format!("ARGS rm -f -t 2 dos-{id}")));
}
