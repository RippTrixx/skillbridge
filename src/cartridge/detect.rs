//! Find runnable entrypoints from project markers: Cargo.toml, package.json,
//! pyproject.toml, app.py (Hugging Face Spaces), Makefile, scripts/ and bin/.
//! Nothing here executes anything; it only builds the command list.

use std::fs;
use std::path::Path;

use super::readme::{strip_inline, ReadmeInfo};
use super::Entrypoint;

const MAX_ENTRYPOINTS: usize = 16;
const SCRIPT_DIRS: &[&str] = &["scripts", "script", "bin", "tools", "cli"];

fn kind_and_command(rel: &str) -> Option<(&'static str, String)> {
    let ext = rel.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    Some(match ext.as_str() {
        "py" => ("python", format!("python {rel}")),
        "sh" | "bash" => ("shell", format!("bash {rel}")),
        "js" | "mjs" | "cjs" => ("node", format!("node {rel}")),
        "ts" => ("node", format!("npx tsx {rel}")),
        "ps1" => ("powershell", format!("pwsh -File {rel}")),
        "bat" | "cmd" => ("shell", format!("cmd /c {rel}")),
        "rb" => ("ruby", format!("ruby {rel}")),
        "" => ("shell", format!("./{rel}")),
        _ => return None,
    })
}

/// A short description for a file: the README line that mentions it, else
/// the file's own docstring / header comment.
fn describe(dir: &Path, rel: &str, info: &ReadmeInfo) -> String {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    for line in info.body.lines() {
        if line.contains(base) && !line.trim_start().starts_with(['$', '`']) {
            let plain = strip_inline(line);
            let rest = plain.replacen(rel, "", 1).replacen(base, "", 1);
            let rest = rest.trim_matches(|c: char| c.is_whitespace() || "-—–:()[]|*`.,".contains(c));
            if rest.len() >= 8 && !rest.contains("```") {
                return clip(rest, 70);
            }
        }
    }
    let Ok(text) = fs::read_to_string(dir.join(rel)) else { return String::new() };
    for line in text.lines().take(15) {
        let t = line.trim();
        if t.starts_with("#!") || t.is_empty() || t.starts_with("# -*-") || t.starts_with("import ") || t.starts_with("from ") {
            continue;
        }
        let doc = t.trim_start_matches(['#', '/', '*', '"', '\'', ' ', '<']).trim_end_matches(['"', '\'']);
        if doc.len() >= 8 && (t.starts_with('#') || t.starts_with("//") || t.starts_with("\"\"\"") || t.starts_with("/*")) {
            return clip(doc, 70);
        }
    }
    String::new()
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut o: String = s.chars().take(n - 1).collect();
        o.push('…');
        o
    }
}

fn makefile_targets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.starts_with(['\t', ' ', '.', '#']) {
            continue;
        }
        let Some((t, rest)) = line.split_once(':') else { continue };
        if rest.starts_with('=') || t.contains(['$', '%', '=', ' ']) || t.is_empty() {
            continue;
        }
        if !out.contains(&t.to_string()) {
            out.push(t.to_string());
        }
    }
    out
}

pub fn entrypoints(dir: &Path, info: &ReadmeInfo) -> Vec<Entrypoint> {
    let mut out: Vec<Entrypoint> = Vec::new();
    let add = |out: &mut Vec<Entrypoint>, e: Entrypoint| {
        if out.len() < MAX_ENTRYPOINTS && !out.iter().any(|x| x.command == e.command) {
            out.push(e);
        }
    };

    // Hugging Face Space app.
    let app_file = info.front.app_file.clone().or_else(|| dir.join("app.py").is_file().then(|| "app.py".to_string()));
    if let Some(app) = app_file.filter(|a| dir.join(a).is_file()) {
        let sdk = info.front.sdk.clone().unwrap_or_else(|| "python".into());
        add(&mut out, Entrypoint {
            name: app.clone(),
            command: format!("python {app}"),
            description: format!("Launch the {sdk} app UI locally"),
            kind: "python".into(),
        });
    }

    // Scripts folders.
    for d in SCRIPT_DIRS {
        let p = dir.join(d);
        let Ok(rd) = fs::read_dir(&p) else { continue };
        let mut files: Vec<_> = rd.filter_map(|e| e.ok()).filter(|e| e.path().is_file()).collect();
        files.sort_by_key(|e| e.file_name());
        for f in files.into_iter().take(10) {
            let name = f.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name.ends_with(".md") || name == "__init__.py" {
                continue;
            }
            let rel = format!("{d}/{name}");
            if let Some((kind, command)) = kind_and_command(&rel) {
                let description = describe(dir, &rel, info);
                add(&mut out, Entrypoint { name, command, description, kind: kind.into() });
            }
        }
    }

    // Root-level scripts (cli.py, clip.py, run.sh ...).
    if let Ok(rd) = fs::read_dir(dir) {
        let mut files: Vec<_> = rd.filter_map(|e| e.ok()).filter(|e| e.path().is_file()).collect();
        files.sort_by_key(|e| e.file_name());
        for f in files {
            let name = f.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            let is_py_main = lower.ends_with(".py")
                && !lower.starts_with("setup")
                && !lower.starts_with("test")
                && fs::read_to_string(f.path()).map(|t| t.contains("__main__") || t.contains("argparse") || t.contains("gradio")).unwrap_or(false);
            let is_script = lower.ends_with(".sh") || lower.ends_with(".ps1") || lower.ends_with(".bat");
            if (is_py_main || is_script) && name != "app.py" {
                if let Some((kind, command)) = kind_and_command(&name) {
                    let description = describe(dir, &name, info);
                    add(&mut out, Entrypoint { name, command, description, kind: kind.into() });
                }
            }
        }
    }

    // package.json scripts + bin.
    if let Ok(text) = fs::read_to_string(dir.join("package.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(scripts) = v.get("scripts").and_then(|s| s.as_object()) {
                for (k, cmd) in scripts.iter().filter(|(k, _)| !k.starts_with("pre") && !k.starts_with("post")).take(6) {
                    add(&mut out, Entrypoint {
                        name: format!("npm run {k}"),
                        command: format!("npm run {k}"),
                        description: clip(cmd.as_str().unwrap_or(""), 70),
                        kind: "npm".into(),
                    });
                }
            }
            match v.get("bin") {
                Some(serde_json::Value::String(p)) => add(&mut out, Entrypoint {
                    name: v.get("name").and_then(|n| n.as_str()).unwrap_or("bin").to_string(),
                    command: format!("node {p}"),
                    description: "Package CLI".into(),
                    kind: "node".into(),
                }),
                Some(serde_json::Value::Object(m)) => {
                    for (k, p) in m.iter().take(4) {
                        add(&mut out, Entrypoint {
                            name: k.clone(),
                            command: format!("node {}", p.as_str().unwrap_or("")),
                            description: "Package CLI".into(),
                            kind: "node".into(),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    // Cargo.toml binaries.
    if let Ok(text) = fs::read_to_string(dir.join("Cargo.toml")) {
        if let Ok(t) = text.parse::<toml::Table>() {
            let bins: Vec<String> = t
                .get("bin")
                .and_then(|b| b.as_array())
                .map(|a| a.iter().filter_map(|b| b.get("name")?.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let pkg = t.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str()).map(str::to_string);
            if bins.is_empty() {
                if let Some(p) = pkg.filter(|_| dir.join("src/main.rs").is_file()) {
                    add(&mut out, Entrypoint { name: p, command: "cargo run --release --".into(), description: "Rust binary".into(), kind: "cargo".into() });
                }
            }
            for b in bins.into_iter().take(4) {
                add(&mut out, Entrypoint {
                    command: format!("cargo run --release --bin {b} --"),
                    name: b,
                    description: "Rust binary".into(),
                    kind: "cargo".into(),
                });
            }
        }
    }

    // Go module.
    if dir.join("go.mod").is_file() && (dir.join("main.go").is_file() || dir.join("cmd").is_dir()) {
        let cmd = if dir.join("main.go").is_file() { "go run .".to_string() } else { "go run ./cmd/...".to_string() };
        add(&mut out, Entrypoint { name: "go run".into(), command: cmd, description: "Go program".into(), kind: "go".into() });
    }

    // pyproject console scripts.
    if let Ok(text) = fs::read_to_string(dir.join("pyproject.toml")) {
        if let Ok(t) = text.parse::<toml::Table>() {
            let scripts = t
                .get("project")
                .and_then(|p| p.get("scripts"))
                .or_else(|| t.get("tool").and_then(|x| x.get("poetry")).and_then(|p| p.get("scripts")))
                .and_then(|s| s.as_table())
                .cloned()
                .unwrap_or_default();
            for (k, target) in scripts.iter().take(4) {
                add(&mut out, Entrypoint {
                    name: k.clone(),
                    command: k.clone(),
                    description: format!("Console script ({}); needs `pip install -e .`", target.as_str().unwrap_or("")),
                    kind: "python".into(),
                });
            }
        }
    }

    // Makefile targets.
    for mf in ["Makefile", "makefile", "GNUmakefile"] {
        if let Ok(text) = fs::read_to_string(dir.join(mf)) {
            for t in makefile_targets(&text).into_iter().take(6) {
                add(&mut out, Entrypoint { name: format!("make {t}"), command: format!("make {t}"), description: String::new(), kind: "make".into() });
            }
            break;
        }
    }

    // Last resort: the README's own usage commands.
    if out.is_empty() {
        for (i, c) in info.usage.iter().take(3).enumerate() {
            add(&mut out, Entrypoint {
                name: format!("README command {}", i + 1),
                command: c.clone(),
                description: "From the README usage section".into(),
                kind: "readme".into(),
            });
        }
    }
    out
}

/// Project version from the usual manifests.
pub fn version(dir: &Path) -> Option<String> {
    if let Ok(t) = fs::read_to_string(dir.join("Cargo.toml")).map(|s| s.parse::<toml::Table>()) {
        if let Some(v) = t.ok().and_then(|t| t.get("package")?.get("version")?.as_str().map(str::to_string)) {
            return Some(v);
        }
    }
    if let Ok(s) = fs::read_to_string(dir.join("package.json")) {
        if let Some(v) = serde_json::from_str::<serde_json::Value>(&s).ok().and_then(|v| v.get("version")?.as_str().map(str::to_string)) {
            return Some(v);
        }
    }
    if let Ok(t) = fs::read_to_string(dir.join("pyproject.toml")).map(|s| s.parse::<toml::Table>()) {
        let t = t.ok()?;
        let v = t
            .get("project")
            .and_then(|p| p.get("version"))
            .or_else(|| t.get("tool").and_then(|x| x.get("poetry")).and_then(|p| p.get("version")));
        if let Some(v) = v.and_then(|v| v.as_str()) {
            return Some(v.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cartridge::readme;

    #[test]
    fn detects_scripts_npm_make_and_readme_descriptions() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        fs::write(d.join("clip.py"), "import argparse\nif __name__ == '__main__': pass\n").unwrap();
        fs::create_dir_all(d.join("scripts")).unwrap();
        fs::write(d.join("scripts/transcribe.sh"), "#!/bin/bash\n# Whisper audio-to-text script\nwhisper $1\n").unwrap();
        fs::write(d.join("package.json"), r#"{"version":"1.2.4","scripts":{"start":"node index.js","prestart":"x"}}"#).unwrap();
        fs::write(d.join("Makefile"), ".PHONY: all\nVAR := 1\nall: build\n\tcc x\nbuild:\n\tcc y\n").unwrap();
        let info = readme::parse("# Video Clipper CLI\n\nThis CLI cuts video segments with FFmpeg from long recordings.\n\n- `clip.py` (CLI utility for FFmpeg cutting)\n");
        let e = entrypoints(d, &info);
        let names: Vec<_> = e.iter().map(|x| x.name.as_str()).collect();
        assert!(names.contains(&"clip.py") && names.contains(&"transcribe.sh"));
        assert!(names.contains(&"npm run start") && !names.contains(&"npm run prestart"));
        assert!(names.contains(&"make all") && names.contains(&"make build"));
        let clip = e.iter().find(|x| x.name == "clip.py").unwrap();
        assert_eq!(clip.description, "CLI utility for FFmpeg cutting");
        assert_eq!(e.iter().find(|x| x.name == "transcribe.sh").unwrap().description, "Whisper audio-to-text script");
        assert_eq!(version(d).as_deref(), Some("1.2.4"));
    }
}
