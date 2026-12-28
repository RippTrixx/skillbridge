//! Try the importer from a terminal (no UI):
//! `cargo run --no-default-features --example import_repo -- <url> [workspaces-dir]`
use skillbridge::{cartridge, workspace::WorkspaceManager};

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let url = args.next().expect("usage: import_repo <url> [workspaces-dir]");
    let root = args.next().unwrap_or_else(|| "imported-workspaces".into());
    let mgr = WorkspaceManager::new(root).expect("workspaces dir");
    match cartridge::import_repo_cartridge(&mgr, &url).await {
        Ok(r) => println!("{}", serde_json::to_string_pretty(&r).unwrap()),
        Err(e) => {
            eprintln!("import failed: {e}");
            std::process::exit(1);
        }
    }
}
