//! Repo → cartridge: import a local git repo, mount it in isolation, run the
//! simulated loop, write to the save file, sync an upstream change, export
//! and re-import as a shared `.cartridge`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use skillbridge::cartridge::{self, SourceType};
use skillbridge::kernel::KernelEvent;
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::workspace::copy_dir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "-c", "init.defaultBranch=main"])
        .args(args)
        .output()
        .expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

const README: &str = "# Video Clipper CLI\n\n[![CI](https://img.shields.io/badge/ci-passing-green)](x)\n\nA tiny command line tool that transcribes long videos and cuts highlight segments with FFmpeg and local scripts.\n\n![Editor screenshot](docs/screenshot.png)\n\n## Features\n- Highlight detection\n- Multi-clip extraction\n\n## Usage\n```bash\n$ python clip.py --in talk.mp4 --out state/outputs\n```\n\n- `clip.py` (CLI utility for FFmpeg cutting)\n";

fn make_origin(root: &Path) -> PathBuf {
    let o = root.join("video-clipper-cli");
    fs::create_dir_all(o.join("docs")).unwrap();
    fs::create_dir_all(o.join("scripts")).unwrap();
    fs::write(o.join("README.md"), README).unwrap();
    fs::write(o.join("clip.py"), "import argparse\nif __name__ == '__main__':\n    pass\n").unwrap();
    fs::write(o.join("scripts/transcribe.sh"), "#!/bin/bash\n# Whisper audio-to-text script\n").unwrap();
    // 1x1 PNG
    let png: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0x0D, 0x49, 0x48, 0x44, 0x52, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0,
        0x1F, 0x15, 0xC4, 0x89, 0, 0, 0, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0, 1, 0, 0, 5, 0, 1, 0x0D, 0x0A, 0x2D, 0xB4,
        0, 0, 0, 0, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    fs::write(o.join("docs/screenshot.png"), png).unwrap();
    fs::write(o.join("package.json"), r#"{"name":"video-clipper-cli","version":"1.2.4"}"#).unwrap();
    git(&o, &["init", "-q"]);
    git(&o, &["add", "."]);
    git(&o, &["commit", "-qm", "init"]);
    o
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_mount_sync_export() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspaces");
    copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces"), &root, &["asset_graph.db"]).unwrap();
    let origin = make_origin(tmp.path());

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

    // ---- import
    let r = studio.import_repo_cartridge(origin.to_str().unwrap()).await.unwrap();
    assert_eq!(r.slug, "video-clipper-cli");
    assert_eq!(r.meta.source_type, SourceType::Local);
    assert_eq!(r.manifest.cartridge.name, "Video Clipper CLI");
    assert_eq!(r.manifest.cartridge.version, "1.2.4");
    assert!(r.manual_parsed && r.preview_found);
    assert_eq!(r.meta.preview_image.as_deref(), Some("docs/screenshot.png"), "badge skipped, screenshot used");
    let names: Vec<_> = r.manifest.entrypoints.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"clip.py") && names.contains(&"transcribe.sh"), "{names:?}");

    let dir = root.join("video-clipper-cli");
    let manual = fs::read_to_string(dir.join("playbooks/readme-manual.md")).unwrap();
    for h in ["## Purpose", "## Activation Rules", "## CLI / Script Entrypoints", "## Output Folder"] {
        assert!(manual.contains(h), "manual missing {h}");
    }
    let exclude = fs::read_to_string(dir.join(".git/info/exclude")).unwrap();
    assert!(exclude.contains("/state/") && exclude.contains("/.cartridge_preview/"));
    assert_eq!(git(&dir, &["status", "--porcelain"]), "", "generated files must not dirty the repo");
    assert!(studio.import_repo_cartridge(origin.to_str().unwrap()).await.is_err(), "duplicate refused");

    let lib = studio.library().await.unwrap();
    let card = lib.cards.iter().find(|c| c.slug == "video-clipper-cli").unwrap();
    assert!(card.has_preview && card.is_repo && card.helpers == 2 && card.playbooks == 1);
    assert!(lib.cards.iter().any(|c| c.slug == "content-media" && !c.is_repo));
    assert!(studio.cartridge_preview("video-clipper-cli").await.unwrap().unwrap().starts_with("data:image/png;base64,"));

    // ---- mount: strict isolation (only this repo's manual + entrypoints, no apps)
    studio.mount("content-media").await.unwrap();
    let ws = studio.mount("video-clipper-cli").await.unwrap();
    assert_eq!(ws.playbooks.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), vec!["readme-manual"]);
    assert!(ws.manifest.apps.is_empty());
    assert!(studio.snapshot().await.unwrap().apps.is_empty(), "previous cartridge's MCP apps stopped");

    studio.set_model("simulated").await.unwrap();
    studio.kernel.run("cut a highlight clip from my video").await.unwrap();
    let evs = events.lock().unwrap().clone();
    let titles: Vec<String> =
        evs.iter().filter_map(|e| if let KernelEvent::Step(s) = e { Some(s.title.clone()) } else { None }).collect();
    assert!(titles.contains(&"Loaded Playbook: README.md (Repo Manual)".to_string()), "{titles:?}");
    assert!(titles.contains(&"Selected entrypoint: clip.py".to_string()), "{titles:?}");
    assert!(!titles.iter().any(|t| t.contains("YouTube")), "no other cartridge's playbooks");

    // ---- save file survives sync
    fs::write(dir.join("state/outputs/clip_01.mp4"), b"fake").unwrap();
    fs::write(origin.join("scripts/render.sh"), "#!/bin/bash\n# Render final vertical export\n").unwrap();
    fs::write(origin.join("README.md"), format!("{README}\nNow with rendering.\n")).unwrap();
    git(&origin, &["add", "."]);
    git(&origin, &["commit", "-qm", "render"]);
    let s = studio.sync_repo_cartridge("video-clipper-cli").await.unwrap();
    assert!(s.updated, "{s:?}");
    assert!(s.new_entrypoints.contains(&"render.sh".to_string()), "{s:?}");
    assert!(dir.join("state/outputs/clip_01.mp4").is_file(), "state/ untouched");
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");
    assert!(studio.kernel.mounted.lock().await.as_ref().unwrap().ws.helpers.len() == 3, "mounted cartridge refreshed");

    // A helper edited inline in Studio keeps its command across syncs.
    let mut params = toml::Table::new();
    params.insert("command".into(), toml::Value::String("python clip.py --vertical".into()));
    params.insert("kind".into(), toml::Value::String("python".into()));
    let def = skillbridge::workspace::HelperDef { name: "clip.py".into(), description: "Cut 9:16".into(), app: None, tool: None, params };
    let w = studio.add_helper(def, "code").await.unwrap();
    assert_eq!(w.helpers.len(), 3, "edited in place, no duplicate");
    assert_eq!(git(&dir, &["status", "--porcelain"]), "");

    // A manual the user edited is kept on the next sync.
    let mpath = dir.join("playbooks/readme-manual.md");
    let edited = fs::read_to_string(&mpath).unwrap().replace("## Output Folder", "## Output Folder\nMy note.");
    fs::write(&mpath, &edited).unwrap();
    fs::write(origin.join("README.md"), format!("{README}\nAgain.\n")).unwrap();
    git(&origin, &["commit", "-qam", "again"]);
    let s = studio.sync_repo_cartridge("video-clipper-cli").await.unwrap();
    assert!(s.manual_kept);
    let clip = studio.manager.load("video-clipper-cli").unwrap().helpers.into_iter().find(|h| h.name == "clip.py").unwrap();
    assert_eq!(clip.params.get("command").and_then(|v| v.as_str()), Some("python clip.py --vertical"));
    assert_eq!(fs::read_to_string(&mpath).unwrap(), edited);

    // ---- export (no state/, no .git) and re-import as a shared cartridge
    let out = studio.export_cartridge("video-clipper-cli", Some(tmp.path().join("exports"))).await.unwrap();
    studio.unmount().await;
    studio.remove_cartridge("video-clipper-cli").await.unwrap();
    let shared = studio.import_repo_cartridge(&out).await.unwrap();
    assert_eq!(shared.meta.source_type, SourceType::Shared);
    let d2 = root.join(&shared.slug);
    assert!(!d2.join(".git").exists() && !d2.join("state/outputs/clip_01.mp4").exists());
    assert_eq!(studio.manager.load(&shared.slug).unwrap().helpers.len(), 3);
    assert!(cartridge::library(&studio.manager).unwrap().cards.iter().any(|c| c.source_badge == "SHARED"));
    studio.shutdown().await;
}
