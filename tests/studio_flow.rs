//! End-to-end: seed cartridges → mount → simulated boot run → edit step →
//! hot-swap to the second cartridge → unmount.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use skillbridge::kernel::{KernelEvent, StepStatus};
use skillbridge::mcp_bus::AppStatus;
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::workspace::{copy_dir, Playbook};
use serde_json::json;

fn seeds() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("workspaces")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_flow() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("workspaces");
    copy_dir(&seeds(), &root, &["asset_graph.db"]).unwrap();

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

    let list = studio.manager.list().unwrap();
    let slugs: Vec<_> = list.iter().map(|w| w.slug.as_str()).collect();
    assert_eq!(slugs, vec!["code-devops", "content-media"]);

    // Mount Content & Media: three MCP apps come up.
    let ws = studio.mount("content-media").await.unwrap();
    assert_eq!(ws.helpers.len(), 3);
    assert_eq!(ws.playbooks.len(), 3);
    let snap = studio.snapshot().await.unwrap();
    assert_eq!(snap.apps.len(), 3);
    assert!(snap.apps.values().all(|s| matches!(s, AppStatus::Running { .. })));
    assert!(snap.budget.used > 0, "always-on context charged");

    // Simulated boot run.
    studio.set_model("simulated").await.unwrap();
    studio.kernel.run("Extract 3 Shorts from YouTube Video").await.unwrap();
    let evs = events.lock().unwrap().clone();
    let titles: Vec<String> = evs
        .iter()
        .filter_map(|e| if let KernelEvent::Step(s) = e { Some(s.title.clone()) } else { None })
        .collect();
    assert!(titles.contains(&"Loaded Playbook: YouTube to Shorts".to_string()), "{titles:?}");
    assert!(!titles.iter().any(|t| t.contains("X Thread")), "only the matched playbook loads");
    let render_done = evs.iter().any(|e| {
        matches!(e, KernelEvent::Step(s) if s.kind == "render" && s.status == StepStatus::Done
            && s.processing.as_deref().unwrap_or("").contains("100% Complete"))
    });
    assert!(render_done);
    // Draft 02 / 03 appear (pending, queued), then finish into the approval inbox.
    let drafts = evs.iter().filter(|e| matches!(e, KernelEvent::Draft { .. })).count();
    assert_eq!(drafts, 4);
    assert_eq!(evs.iter().filter(|e| matches!(e, KernelEvent::DeliverableReady(_))).count(), 3);
    assert!(evs.iter().any(|e| matches!(e, KernelEvent::RunFinished { ok: true, .. })));
    assert!(evs.iter().any(|e| matches!(e, KernelEvent::Log { text, .. } if text.contains("cut_clip"))));

    let snap = studio.snapshot().await.unwrap();
    assert_eq!(snap.recent_saves[0].id, "short_hook_01.mp4");
    assert!(snap.budget.used > 28_000, "transcript tokens charged");

    // Edit step settings → checkpoint persisted, duration recomputed.
    let render_id = snap.checkpoints.iter().find(|c| c.step_id.ends_with("render")).unwrap().step_id.clone();
    let merged = studio.update_step_params(&render_id, json!({"start_time": "01:10"})).await.unwrap();
    assert_eq!(merged["duration"], "48 seconds");
    let on_disk = std::fs::read_to_string(root.join("content-media/state/checkpoints.json")).unwrap();
    assert!(on_disk.contains("01:10"));

    // Save a playbook through the studio.
    let ws = studio
        .save_playbook(Playbook {
            name: "Podcast Clips".into(),
            description: "Audiograms".into(),
            triggers: vec!["podcast".into()],
            id: String::new(),
            body: "1. Cut\n".into(),
        })
        .await
        .unwrap();
    assert_eq!(ws.playbooks.len(), 4);

    // Hot-swap to Code & DevOps.
    let ws = studio.mount("code-devops").await.unwrap();
    assert_eq!(ws.manifest.workspace.name, "Code & DevOps");
    let running = studio.supervisor.running().await;
    assert_eq!(running, vec!["Git".to_string(), "Shell".to_string()]);
    let snap = studio.snapshot().await.unwrap();
    assert_eq!(snap.budget.limit, 128_000);
    assert_eq!(snap.selected_model, "ollama");

    // Clone a workspace.
    let c = studio.create_workspace("Content Clone", "copy", Some("content-media")).await.unwrap();
    assert_eq!(c.playbooks.len(), 4);

    studio.unmount().await;
    assert!(studio.supervisor.running().await.is_empty());
    assert!(studio.mounted_slug().await.is_none());
}
