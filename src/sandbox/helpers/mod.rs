//! Read-only helper scripts for agent-tools mining (SKILLBRIDGE_P2_TOOLS).
//!
//! SkillBridge writes them to `<workspaces>/.dos/v2/sb-helpers/<VERSION>/`
//! and mounts that folder read-only at `/opt/sb-helpers` in a tools-mode
//! mining box; the cartridge's compile fixture bank is mounted read-only at
//! `/opt/sb-fixtures`. Plain bash, no binaries, so they work on any image.
//! None of them ever writes a skill's status: only SkillBridge's own verify
//! run does. `verify-check` is a stub here: the real check runs on the host
//! (the `verify_check` MCP tool), so its rules can't drift from prove.

use std::path::{Path, PathBuf};

pub const VERSION: &str = "1";
/// Where helpers and the fixture bank appear inside a box.
pub const BOX_HELPERS: &str = "/opt/sb-helpers";
pub const BOX_FIXTURES: &str = "/opt/sb-fixtures";

pub const MINE_CMD: &str = include_str!("mine-cmd.sh");
pub const FIND_FIXTURE: &str = include_str!("find-fixture.sh");
pub const VERIFY_CHECK: &str = include_str!("verify-check.sh");

/// (file name in the box, script text)
pub fn scripts() -> [(&'static str, &'static str); 3] {
    [("mine-cmd", MINE_CMD), ("find-fixture", FIND_FIXTURE), ("verify-check", VERIFY_CHECK)]
}

pub fn dir(root: &Path) -> PathBuf {
    root.join(".dos").join("v2").join("sb-helpers").join(VERSION)
}

fn write_ro(p: &Path, text: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(p).ok().as_deref() == Some(text) {
        return Ok(());
    }
    let _ = std::fs::remove_file(p);
    std::fs::write(p, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o555))?;
    }
    Ok(())
}

/// Write the helper scripts (mode 0555) and return their folder. Only ever
/// writes under `<root>/.dos/v2/sb-helpers/`.
pub fn install(root: &Path) -> std::io::Result<PathBuf> {
    let d = dir(root);
    std::fs::create_dir_all(&d)?;
    for (name, text) in scripts() {
        write_ro(&d.join(name), text)?;
    }
    Ok(d)
}

/// One line per bank fixture: `type<TAB>file<TAB>kw1,kw2`, the index
/// find-fixture reads (bash can't parse manifest.json on every image).
pub fn fixture_index(bank: &super::compile::Bank) -> String {
    let mut s = String::new();
    for e in bank.fixtures.iter().filter(|e| !e.builtin && !e.file.is_empty()) {
        let clean = |x: &str| x.replace(['\t', '\n', ','], " ");
        s.push_str(&format!("{}\t{}\t{}\n", clean(&e.kind.to_lowercase()), clean(&e.file), e.keywords.iter().map(|k| clean(k)).collect::<Vec<_>>().join(",")));
        if let Some(f2) = &e.file2 {
            s.push_str(&format!("{}-2\t{}\t\n", clean(&e.kind.to_lowercase()), clean(f2)));
        }
    }
    if let Some(r) = &bank.raw {
        s.push_str(&format!("raw-binary\t{}\traw,call\n", r.file.replace(['\t', '\n'], " ")));
    }
    s
}

/// Install the helpers plus `fixtures-<slug>.tsv` for one cartridge; returns
/// (helpers folder, fixture bank folder when it exists).
pub fn prepare(root: &Path, slug: &str) -> std::io::Result<(PathBuf, Option<PathBuf>)> {
    let d = install(root)?;
    let bank_dir = super::compile::fixtures_dir(root, slug);
    let bank = super::compile::Bank::load(&bank_dir);
    let safe: String = slug.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' }).collect();
    write_ro(&d.join(format!("fixtures-{safe}.tsv")), &fixture_index(&bank))?;
    Ok((d, bank_dir.is_dir().then_some(bank_dir)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("dos-helpers-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn helpers_never_write_a_status() {
        for (name, text) in scripts() {
            assert!(!text.contains("skillbridge-verified"), "{name} mentions the status key");
            assert!(text.starts_with("#!/usr/bin/env bash"), "{name}");
        }
        assert!(VERIFY_CHECK.contains("verify_check tool"));
    }

    #[test]
    fn install_writes_read_only_scripts_under_dos_v2_only() {
        let root = tmp("install");
        let d = install(&root).unwrap();
        assert!(d.starts_with(root.join(".dos").join("v2")));
        for (name, text) in scripts() {
            assert_eq!(std::fs::read_to_string(d.join(name)).unwrap(), text);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(d.join(name)).unwrap().permissions().mode() & 0o777, 0o555);
            }
        }
        // idempotent (files are 0555)
        install(&root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fixture_index_lists_bank_files() {
        let d = tmp("bank");
        std::fs::write(d.join("app.apk"), b"PK").unwrap();
        std::fs::write(d.join("call.bin"), b"\x90").unwrap();
        std::fs::write(
            d.join("manifest.json"),
            r#"{"fixtures":[{"type":"elf","builtin":true,"keywords":["elf"]},{"type":"apk","file":"app.apk","keywords":["APK","aab"]},{"type":"pe","file":"gone.exe","keywords":["pe32"]}],"raw_binary":{"file":"call.bin","address":"0x1000","flags":["--target-format","raw-binary"]}}"#,
        )
        .unwrap();
        let idx = fixture_index(&super::super::compile::Bank::load(&d));
        assert_eq!(idx, "apk\tapp.apk\tapk,aab\nraw-binary\tcall.bin\traw,call\n");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Runs the real scripts with bash against a fake CLI (no box needed).
    #[cfg(unix)]
    #[test]
    fn mine_cmd_drafts_and_refuses_an_existing_folder() {
        if !std::path::Path::new("/bin/bash").exists() && !std::path::Path::new("/usr/bin/bash").exists() {
            return;
        }
        let root = tmp("minecmd");
        let d = install(&root).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("faketool"), "#!/bin/sh\necho \"Usage: faketool $1 <file>\"\necho \"  Inspect a file.\"\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(bin.join("faketool"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = root.join("out");
        std::fs::create_dir_all(out.join("skills")).unwrap();
        let run = || {
            std::process::Command::new("bash")
                .arg(d.join("mine-cmd"))
                .args(["faketool", "inspect-thing"])
                .env("OUT_DIR", &out)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap()
        };
        let o = run();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let sk = out.join("skills/faketool-inspect-thing");
        let md = std::fs::read_to_string(sk.join("SKILL.md")).unwrap();
        assert!(md.contains("name: faketool-inspect-thing"));
        assert!(md.contains("skillbridge-vein: \"faketool inspect-thing\""));
        assert!(!md.contains("skillbridge-verified"));
        let v = std::fs::read_to_string(sk.join("scripts/verify.sh")).unwrap();
        assert!(v.contains("exit 2"), "an unfinished draft must fail prove");
        assert!(!v.contains("skillbridge-verified"));
        // An unfinished draft fails when run.
        let vr = std::process::Command::new("bash").arg(sk.join("scripts/verify.sh")).output().unwrap();
        assert_eq!(vr.status.code(), Some(2));
        // Second time: refuses, leaves the folder as it was.
        std::fs::write(sk.join("SKILL.md"), "mine").unwrap();
        let o2 = run();
        assert_eq!(o2.status.code(), Some(3));
        assert_eq!(std::fs::read_to_string(sk.join("SKILL.md")).unwrap(), "mine");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn find_fixture_copies_from_the_bank_by_type_keyword_or_extension() {
        let root = tmp("findfx");
        let d = install(&root).unwrap();
        let bank = root.join("bank");
        std::fs::create_dir_all(&bank).unwrap();
        std::fs::write(bank.join("app.apk"), b"PK-apk").unwrap();
        std::fs::write(bank.join("demo.pcap"), b"pcap").unwrap();
        let idx = root.join("idx.tsv");
        std::fs::write(&idx, "apk\tapp.apk\tapk,aab\n").unwrap();
        let to = root.join("to");
        let ff = |t: &str| {
            // The script reads /opt/sb-helpers/fixtures-$SB_SLUG.tsv; point it at a temp copy.
            let script = std::fs::read_to_string(d.join("find-fixture")).unwrap().replace("IDX=/opt/sb-helpers/fixtures-${SB_SLUG:-none}.tsv", &format!("IDX={}", idx.display()));
            std::process::Command::new("bash").arg("-c").arg(script).arg("find-fixture").args([t, "--to"]).arg(&to).env("SB_FIXTURES", &bank).output().unwrap()
        };
        let o = ff("aab");
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(std::fs::read(to.join("app.apk")).unwrap(), b"PK-apk");
        assert!(String::from_utf8_lossy(&o.stdout).contains("sha256"));
        assert!(ff("pcap").status.success());
        assert!(to.join("demo.pcap").is_file());
        assert!(ff("elf").status.success());
        assert!(to.join("fixture.elf").is_file());
        let bad = ff("nosuchtype");
        assert_eq!(bad.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&bad.stderr).contains("fixture types"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
