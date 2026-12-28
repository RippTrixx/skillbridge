//! Phase 3 + 4: approval inbox (approve / tweak / redo), syscall traces,
//! watch folder, and the console-style launch with hero summary.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use skillbridge::cartridge;
use skillbridge::kernel::autopilot::ApprovalStatus;
use skillbridge::kernel::KernelEvent;
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::workspace::copy_dir;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inbox_launch_and_watch_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspaces");
    copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces"), &root, &["asset_graph.db"]).unwrap();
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

    // ---- launch (Phase 4): staged progress, last played stamped
    studio.launch_cartridge("content-media").await.unwrap();
    let stages: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| if let KernelEvent::Launch { stage, .. } = e { Some(stage.clone()) } else { None })
        .collect();
    assert_eq!(stages, vec!["Unmounting previous cartridge...", "Loading Playbooks...", "Connecting MCP Tools...", "Save Data Restored"]);
    assert_eq!(studio.mounted_slug().await.as_deref(), Some("content-media"));

    // ---- a simulated run fills the approval inbox (Phase 3)
    studio.set_model("simulated").await.unwrap();
    studio.kernel.run("Extract 3 Shorts from YouTube Video").await.unwrap();
    let inbox = studio.approval_inbox().await;
    assert_eq!(inbox.len(), 3, "{inbox:?}");
    assert!(inbox.iter().all(|i| i.status == ApprovalStatus::Pending && i.kind == "video"));
    {
        let evs = events.lock().unwrap();
        assert_eq!(evs.iter().filter(|e| matches!(e, KernelEvent::DeliverableReady(_))).count(), 3);
        let calls: Vec<_> = evs.iter().filter_map(|e| if let KernelEvent::Syscall(s) = e { Some(s.clone()) } else { None }).collect();
        assert!(calls.iter().any(|c| c.ok && c.method == "tools/call cut_clip"), "JSON-RPC traces for Dev View");
        assert_eq!(calls[0].request["method"], "tools/call");
    }

    let id = |t: &str| inbox.iter().find(|i| i.title.starts_with(t)).unwrap().id.clone();
    let a = studio.approve_deliverable(&id("Short #1")).await.unwrap();
    assert_eq!(a.status, ApprovalStatus::Approved);
    let t = studio.tweak_deliverable(&id("Short #2"), "make captions shorter").await.unwrap();
    assert_eq!((t.status, t.revision), (ApprovalStatus::Pending, 1));
    assert!(t.summary.contains("make captions shorter"));
    assert!(studio.tweak_deliverable(&id("Short #2"), "  ").await.is_err(), "empty feedback refused");
    let r = studio.redo_deliverable(&id("Short #3")).await.unwrap();
    assert_eq!(r.revision, 1);

    let inbox = studio.approval_inbox().await;
    let pending = inbox.iter().filter(|i| i.status == ApprovalStatus::Pending).count();
    assert_eq!(pending, 2);
    assert!(inbox.iter().any(|i| i.status == ApprovalStatus::Approved));

    // Persisted in state/approvals.json and visible on the hero spotlight.
    assert!(root.join("content-media/state/approvals.json").is_file());
    let hero = studio.hero_summary("content-media").await.unwrap();
    assert_eq!((hero.awaiting_count, hero.ready_count), (2, 1));
    assert_eq!(hero.recent_deliverables.len(), 3);
    assert!(hero.last_played_at > 0 && hero.playbook_count == 3 && hero.mcp_count == 3);

    // ---- watch folder: a dropped file starts a run on its own
    let w = studio.set_watch_folder(true).await.unwrap();
    assert!(w.enabled && w.path.ends_with("inbox"));
    let src = tmp.path().join("podcast.mp4");
    std::fs::write(&src, b"fake video").unwrap();
    let names = studio.ingest_files(&[src.to_string_lossy().into_owned()]).await.unwrap();
    assert_eq!(names, vec!["podcast.mp4"]);
    assert_eq!(studio.poll_watch_folder().await.unwrap(), 1);
    assert_eq!(studio.poll_watch_folder().await.unwrap(), 0, "each file runs once");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(events.lock().unwrap().iter().any(|e| matches!(e, KernelEvent::RunStarted { title, .. } if title.contains("inbox/podcast.mp4"))));

    // ---- Dev View file tree + switching cartridges via launch
    let files = studio.list_cartridge_files("content-media").await.unwrap();
    assert!(files.iter().any(|f| f.path == "workspace.toml") && files.iter().any(|f| f.path == "playbooks" && f.is_dir));
    studio.launch_cartridge("code-devops").await.unwrap();
    assert_eq!(studio.mounted_slug().await.as_deref(), Some("code-devops"));
    assert!(studio.approval_inbox().await.is_empty(), "inbox is per cartridge");
    let lib = cartridge::library(&studio.manager).unwrap();
    assert!(lib.cards.iter().all(|c| c.last_played_ms > 0));
    studio.shutdown().await;
}
