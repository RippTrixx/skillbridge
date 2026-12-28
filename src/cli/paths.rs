//! Where SkillBridge keeps things on the user's machine.
//!
//! * home: `--home`, else `SKILLBRIDGE_HOME`, else `~/.skillbridge`.
//! * library: `--lib`, else `SKILLBRIDGE_LIB`, else `library = "<path>"` in
//!   `<home>/config.toml`, else `<home>/library`. A plain folder:
//!   `skills/<name>/{SKILL.md,scripts/,intents.md,assets/}`, `index.json`,
//!   `packages/<slug>/`.
//! * cartridges (the programs mined, their box caches and run configs):
//!   `<home>/cartridges`.

use std::path::{Path, PathBuf};

use crate::sandbox::miner;

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    pub library: PathBuf,
    pub cartridges: PathBuf,
    /// Where the library path came from (shown by doctor).
    pub library_from: &'static str,
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from).filter(|p| !p.as_os_str().is_empty())
}

fn expand(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(h) = user_home() {
            return h.join(rest);
        }
    }
    p.to_path_buf()
}

fn absolute(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        p
    } else {
        std::env::current_dir().map(|d| d.join(&p)).unwrap_or(p)
    }
}

fn config_library(home: &Path) -> Option<PathBuf> {
    let t = std::fs::read_to_string(home.join("config.toml")).ok()?;
    let v: toml::Value = toml::from_str(&t).ok()?;
    v.get("library").and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()).map(PathBuf::from)
}

impl Paths {
    pub fn resolve(home: Option<&Path>, lib: Option<&Path>) -> Result<Paths, String> {
        let home = match home.map(Path::to_path_buf).or_else(|| std::env::var_os("SKILLBRIDGE_HOME").map(PathBuf::from)) {
            Some(h) => absolute(expand(&h)),
            None => user_home().ok_or("no HOME: pass --home <path>")?.join(".skillbridge"),
        };
        let (library, from) = if let Some(l) = lib {
            (absolute(expand(l)), "--lib")
        } else if let Some(l) = std::env::var_os("SKILLBRIDGE_LIB").filter(|v| !v.is_empty()) {
            (absolute(expand(Path::new(&l))), "SKILLBRIDGE_LIB")
        } else if let Some(l) = config_library(&home) {
            (absolute(expand(&l)), "config.toml")
        } else {
            (home.join("library"), "default")
        };
        Ok(Paths { cartridges: home.join("cartridges"), home, library, library_from: from })
    }

    /// Make the folders (never touches what is already there).
    pub fn create(&self) -> Result<(), String> {
        for d in [self.home.clone(), self.cartridges.clone(), self.library.join("skills"), self.library.join("packages")] {
            std::fs::create_dir_all(&d).map_err(|e| format!("can't create {}: {e}", d.display()))?;
        }
        let cfg = self.home.join("config.toml");
        if !cfg.exists() {
            let body = format!(
                "# SkillBridge settings. `skillbridge --lib <path>` or SKILLBRIDGE_LIB override `library`.\nlibrary = {}\n",
                toml::Value::String(self.library.display().to_string())
            );
            std::fs::write(&cfg, body).map_err(|e| format!("can't write {}: {e}", cfg.display()))?;
        }
        Ok(())
    }

    /// Point the engine at this library (call before any library access).
    pub fn activate(&self) -> Result<(), String> {
        std::fs::create_dir_all(&self.cartridges).map_err(|e| format!("can't create {}: {e}", self.cartridges.display()))?;
        miner::set_library_path(&self.library);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_defaults_under_home_and_lib_overrides() {
        let p = Paths::resolve(Some(Path::new("/tmp/sbh")), None).unwrap();
        assert_eq!(p.home, PathBuf::from("/tmp/sbh"));
        if std::env::var_os("SKILLBRIDGE_LIB").is_none() {
            assert_eq!(p.library, PathBuf::from("/tmp/sbh/library"));
        }
        assert_eq!(p.cartridges, PathBuf::from("/tmp/sbh/cartridges"));
        let q = Paths::resolve(Some(Path::new("/tmp/sbh")), Some(Path::new("/srv/mylib"))).unwrap();
        assert_eq!((q.library, q.library_from), (PathBuf::from("/srv/mylib"), "--lib"));
    }
}
