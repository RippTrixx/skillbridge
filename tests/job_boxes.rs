//! Job boxes (Skill Miner, Skill Gateway) have no timer and live exactly as
//! long as their job's lease; player boxes keep their timer.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use skillbridge::dispatch::dispatch;
use skillbridge::sandbox::{BoxLease, BoxOwner};
use skillbridge::studio::{Studio, StudioConfig};
use skillbridge::telemetry::TelemetrySampler;
use skillbridge::workspace::copy_dir;
use serde_json::json;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_box_has_no_timer_and_goes_with_its_lease() {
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
    let sb = studio.sandbox.clone();

    // Player box: the cartridge's own timer (20 min here), as before.
    let p = dispatch(&studio, &tel, "sandbox_start", &json!({ "slug": "code-devops" })).await.unwrap();
    assert_eq!(p["owner"], "player");
    assert_eq!(p["no_timer"], false);
    let left = p["expires_at"].as_i64().unwrap() - p["started_at"].as_i64().unwrap();
    assert_eq!(left, 20 * 60_000);
    let pid = p["id"].as_str().unwrap().to_string();
    let e = dispatch(&studio, &tel, "sandbox_extend", &json!({ "id": pid, "minutes": 15 })).await.unwrap();
    assert_eq!(e["expires_at"].as_i64().unwrap(), p["expires_at"].as_i64().unwrap() + 15 * 60_000, "EXTEND still works for play");
    dispatch(&studio, &tel, "sandbox_eject", &json!({ "id": pid })).await.unwrap();

    // Job box: no timer, EXTEND is a no-op, the reaper leaves it alone
    // while the job holds its lease...
    let lease = BoxLease::new();
    let s = sb.start_job(&studio.manager, "code-devops", BoxOwner::Miner, &lease).await.unwrap();
    assert!(s.no_timer);
    assert_eq!(s.owner, BoxOwner::Miner);
    assert_eq!(s.expires_at, 0);
    let e = dispatch(&studio, &tel, "sandbox_extend", &json!({ "id": s.id, "minutes": 15 })).await.unwrap();
    assert_eq!(e["expires_at"], 0);
    assert!(sb.reap_expired().await.is_empty());
    assert!(sb.reap_orphans().await.is_empty());
    assert_eq!(sb.list().await.len(), 1);
    // ...and ejects it once the job is gone.
    drop(lease);
    assert_eq!(sb.reap_orphans().await, vec![s.id.clone()]);
    assert!(sb.list().await.is_empty());

    // A job that panics drops its lease on the way out: the box goes too.
    let lease = BoxLease::new();
    let s = sb.start_job(&studio.manager, "code-devops", BoxOwner::Gateway, &lease).await.unwrap();
    let h = tokio::spawn(async move {
        let _held = lease;
        panic!("job blew up");
    });
    assert!(h.await.unwrap_err().is_panic());
    // The background reaper (every 2 s) gets it without being asked.
    sb.spawn_reaper();
    let mut gone = false;
    for _ in 0..50 {
        if sb.list().await.iter().all(|x| x.id != s.id) {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(gone, "the reaper ejected the panicked job's box");

    // A player box can't be started as a job box.
    assert!(sb.start_job(&studio.manager, "code-devops", BoxOwner::Player, &BoxLease::new()).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reaper_ejects_each_worker_box_with_its_own_lease() {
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
    let sb = studio.sandbox.clone();
    // Three workers of one parallel batch, each its own box and lease
    // (start_job_shared is start_job on the local runtime).
    let leases: Vec<BoxLease> = (0..3).map(|_| BoxLease::new()).collect();
    let mut ids = vec![];
    for l in &leases {
        let s = sb.start_job_shared(&studio.manager, "code-devops", BoxOwner::Miner, l).await.unwrap();
        assert!(s.no_timer);
        assert!(!s.shared_cache, "no shared cache on the local runtime");
        ids.push(s.id);
    }
    // A player box alongside keeps its timer and is never reaped here.
    let p = dispatch(&studio, &TelemetrySampler::new(), "sandbox_start", &json!({ "slug": "code-devops" })).await.unwrap();
    assert!(p["expires_at"].as_i64().unwrap() > 0);
    assert!(sb.reap_orphans().await.is_empty(), "all leased");
    // One worker crashes (its lease goes): only its box is ejected.
    let mut leases = leases;
    drop(leases.remove(1));
    assert_eq!(sb.reap_orphans().await, vec![ids[1].clone()]);
    assert_eq!(sb.list().await.len(), 3);
    // The job ends (or panics): every remaining worker box goes.
    let h = tokio::spawn(async move {
        let _held = leases;
        panic!("batch blew up");
    });
    assert!(h.await.unwrap_err().is_panic());
    let mut gone = sb.reap_orphans().await;
    gone.sort();
    let mut want = vec![ids[0].clone(), ids[2].clone()];
    want.sort();
    assert_eq!(gone, want);
    let left = sb.list().await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, p["id"].as_str().unwrap(), "only the player box is left");
    assert!(sb.start_job_shared(&studio.manager, "code-devops", BoxOwner::Player, &BoxLease::new()).await.is_err());
}
