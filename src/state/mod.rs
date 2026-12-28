//! Per-workspace persistent state, all inside `workspaces/<slug>/state/`:
//!
//! * `asset_graph.db`   — SQLite graph of produced assets and how they relate
//!   (source video → clip → caption → post).
//! * `checkpoints.json` — step checkpoints so a run can resume / be edited.
//! * `brand_voice.json` — tone and style rules the kernel adds to prompts.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::Result;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Asset {
    pub id: String,
    pub kind: String,
    pub path: String,
    pub meta: serde_json::Value,
    pub created_at: i64,
}

pub struct AssetGraph {
    conn: Connection,
}

impl AssetGraph {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS assets(
                id TEXT PRIMARY KEY, kind TEXT NOT NULL, path TEXT NOT NULL,
                meta TEXT NOT NULL DEFAULT '{}', created_at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS edges(
                src TEXT NOT NULL, dst TEXT NOT NULL, rel TEXT NOT NULL,
                PRIMARY KEY(src, dst, rel));",
        )?;
        Ok(Self { conn })
    }

    pub fn put(&self, a: &Asset) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO assets(id, kind, path, meta, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![a.id, a.kind, a.path, a.meta.to_string(), a.created_at],
        )?;
        Ok(())
    }

    pub fn link(&self, src: &str, dst: &str, rel: &str) -> Result<()> {
        self.conn
            .execute("INSERT OR IGNORE INTO edges(src, dst, rel) VALUES (?1, ?2, ?3)", params![src, dst, rel])?;
        Ok(())
    }

    pub fn recent(&self, limit: usize) -> Result<Vec<Asset>> {
        let mut st = self
            .conn
            .prepare("SELECT id, kind, path, meta, created_at FROM assets ORDER BY created_at DESC, id DESC LIMIT ?1")?;
        let rows = st.query_map([limit as i64], |r| {
            let meta: String = r.get(3)?;
            Ok(Asset {
                id: r.get(0)?,
                kind: r.get(1)?,
                path: r.get(2)?,
                meta: serde_json::from_str(&meta).unwrap_or(serde_json::Value::Null),
                created_at: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Ids directly derived from `src` (e.g. clips cut from a source video).
    pub fn children(&self, src: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT dst FROM edges WHERE src = ?1 ORDER BY dst")?;
        let rows = st.query_map([src], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Checkpoint {
    pub step_id: String,
    pub label: String,
    pub params: serde_json::Value,
    pub at: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Checkpoints {
    pub run: Option<String>,
    pub steps: Vec<Checkpoint>,
}

impl Checkpoints {
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(s) => Ok(serde_json::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }

    /// Insert or replace a step's checkpoint.
    pub fn upsert(&mut self, cp: Checkpoint) {
        match self.steps.iter_mut().find(|c| c.step_id == cp.step_id) {
            Some(c) => *c = cp,
            None => self.steps.push(cp),
        }
    }

    pub fn get(&self, step_id: &str) -> Option<&Checkpoint> {
        self.steps.iter().find(|c| c.step_id == step_id)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct BrandVoice {
    #[serde(default)]
    pub tone: String,
    #[serde(default)]
    pub audience: String,
    #[serde(default)]
    pub do_list: Vec<String>,
    #[serde(default)]
    pub dont_list: Vec<String>,
    #[serde(default)]
    pub caption_style: String,
}

impl BrandVoice {
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(s) => Ok(serde_json::from_str(&s)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_json(path, self)
    }

    /// Short block appended to the system prompt.
    pub fn as_prompt(&self) -> String {
        if self.tone.is_empty() && self.do_list.is_empty() {
            return String::new();
        }
        format!(
            "Brand voice: {}. Audience: {}. Do: {}. Don't: {}. Captions: {}.",
            self.tone,
            self.audience,
            self.do_list.join("; "),
            self.dont_list.join("; "),
            self.caption_style
        )
    }
}

fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(v)?)?;
    fs::rename(tmp, path)?;
    Ok(())
}

/// Handles for one mounted workspace's state directory.
pub struct WorkspaceState {
    pub dir: PathBuf,
    pub graph: AssetGraph,
    pub checkpoints: Checkpoints,
    pub brand_voice: BrandVoice,
    pub approvals: crate::kernel::autopilot::ApprovalStore,
}

impl WorkspaceState {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            graph: AssetGraph::open(&dir.join("asset_graph.db"))?,
            checkpoints: Checkpoints::load(&dir.join("checkpoints.json"))?,
            brand_voice: BrandVoice::load(&dir.join("brand_voice.json"))?,
            approvals: crate::kernel::autopilot::ApprovalStore::open(dir)?,
        })
    }

    pub fn save_checkpoints(&self) -> Result<()> {
        self.checkpoints.save(&self.dir.join("checkpoints.json"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_put_link_recent() {
        let g = AssetGraph::in_memory().unwrap();
        let mk = |id: &str, t| Asset {
            id: id.into(),
            kind: "clip".into(),
            path: format!("{id}.mp4"),
            meta: serde_json::json!({"dur": 44}),
            created_at: t,
        };
        g.put(&mk("src", 1)).unwrap();
        g.put(&mk("short_hook_01", 2)).unwrap();
        g.link("src", "short_hook_01", "cut_from").unwrap();
        g.link("src", "short_hook_01", "cut_from").unwrap(); // idempotent
        let r = g.recent(10).unwrap();
        assert_eq!(r[0].id, "short_hook_01");
        assert_eq!(r[0].meta["dur"], 44);
        assert_eq!(g.children("src").unwrap(), vec!["short_hook_01"]);
    }

    #[test]
    fn checkpoints_and_voice_persist() {
        let t = tempfile::tempdir().unwrap();
        let mut st = WorkspaceState::open(t.path()).unwrap();
        st.checkpoints.upsert(Checkpoint {
            step_id: "s3".into(),
            label: "render".into(),
            params: serde_json::json!({"start": "01:14"}),
            at: 1,
        });
        st.checkpoints.upsert(Checkpoint {
            step_id: "s3".into(),
            label: "render".into(),
            params: serde_json::json!({"start": "01:10"}),
            at: 2,
        });
        st.save_checkpoints().unwrap();
        let again = WorkspaceState::open(t.path()).unwrap();
        assert_eq!(again.checkpoints.steps.len(), 1);
        assert_eq!(again.checkpoints.get("s3").unwrap().params["start"], "01:10");

        let bv = BrandVoice { tone: "direct".into(), ..Default::default() };
        bv.save(&t.path().join("brand_voice.json")).unwrap();
        assert_eq!(BrandVoice::load(&t.path().join("brand_voice.json")).unwrap().tone, "direct");
        assert!(bv.as_prompt().contains("direct"));
    }
}
