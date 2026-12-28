//! The editing rule for a plain-folder library.
//!
//! A skill is proven only while its files are the ones its proof covered:
//! `assets/verify.proof` holds `<files hash>@<box pin>`, and the files hash
//! (`miner::skill_proof_hash`: SKILL.md without the status lines a verify
//! writes, plus every file under `scripts/`) must still match. Editing
//! SKILL.md or anything in `scripts/` by hand therefore makes the skill
//! unproven until `skillbridge prove` passes it again. `intents.md` (the asks
//! a skill answers) is outside the hash, so editing it never does.

use std::path::Path;

use crate::sandbox::miner::{self, del_meta, parse_front, render_front, set_meta, skill_proof_hash, status_of, PROOF_FILE};

/// Why a `pass` skill no longer counts as proven, or None while it does.
pub fn stale_reason(dir: &Path) -> Option<&'static str> {
    let proof = std::fs::read_to_string(dir.join("assets").join(PROOF_FILE)).ok();
    let Some(proof) = proof.map(|p| p.trim().to_string()).filter(|p| !p.is_empty()) else {
        return Some("it has no recorded proof");
    };
    let recorded = proof.split('@').next().unwrap_or("");
    (recorded != skill_proof_hash(dir)).then_some("its SKILL.md or scripts changed since its proof")
}

/// Mark every passing skill whose proof no longer matches its files as
/// unproven (status `untested`, proof line removed). Returns the skills it
/// changed with the reason. Never touches any other skill or file.
pub fn enforce(root: &Path) -> Vec<(String, &'static str)> {
    let mut out = vec![];
    let dir = root.join(miner::real_lib()).join("skills");
    let Ok(rd) = std::fs::read_dir(&dir) else { return out };
    let mut dirs: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.join("SKILL.md").is_file()).collect();
    dirs.sort();
    for d in dirs {
        let p = d.join("SKILL.md");
        let Ok(md) = std::fs::read_to_string(&p) else { continue };
        let mut f = parse_front(&md);
        if status_of(&f) != "pass" {
            continue;
        }
        let Some(why) = stale_reason(&d) else { continue };
        set_meta(&mut f, "skillbridge-verified", "untested");
        del_meta(&mut f, "skillbridge-proof");
        if std::fs::write(&p, render_front(&f)).is_ok() {
            out.push((d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), why));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(lib: &Path, name: &str) -> std::path::PathBuf {
        let d = lib.join("skills").join(name);
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::create_dir_all(d.join("assets")).unwrap();
        std::fs::write(d.join("SKILL.md"), format!("---\nname: {name}\ndescription: \"d\"\nmetadata:\n  skillbridge-cartridge: \"toy\"\n  skillbridge-kind: \"wet\"\n  skillbridge-verified: \"pass\"\n  skillbridge-proof: \"scripts/verify.sh: exit 0\"\n---\n\n# {name}\nbody\n")).unwrap();
        std::fs::write(d.join("scripts/verify.sh"), "toy --check\n").unwrap();
        std::fs::write(d.join("assets").join(PROOF_FILE), format!("{}@pin", skill_proof_hash(&d))).unwrap();
        d
    }

    #[test]
    fn editing_skill_md_or_scripts_unproves_but_intents_md_does_not() {
        let root = std::env::temp_dir().join(format!("sb-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lib = root.join(miner::real_lib());
        let a = skill(&lib, "a");
        let b = skill(&lib, "b");
        let c = skill(&lib, "c");
        assert!(enforce(&root).is_empty(), "fresh proofs stand");
        std::fs::write(a.join("intents.md"), "- do the thing\n").unwrap();
        let md = std::fs::read_to_string(b.join("SKILL.md")).unwrap();
        std::fs::write(b.join("SKILL.md"), md.replace("body", "edited body")).unwrap();
        std::fs::write(c.join("scripts/verify.sh"), "toy --check --other\n").unwrap();
        let changed: Vec<String> = enforce(&root).into_iter().map(|(n, _)| n).collect();
        assert_eq!(changed, vec!["b".to_string(), "c".to_string()]);
        for (d, want) in [(&a, "pass"), (&b, "untested"), (&c, "untested")] {
            assert_eq!(status_of(&parse_front(&std::fs::read_to_string(d.join("SKILL.md")).unwrap())), want);
        }
        // Status lines a verify writes are outside the hash: rewriting them keeps the proof.
        let md = std::fs::read_to_string(a.join("SKILL.md")).unwrap();
        std::fs::write(a.join("SKILL.md"), md.replace("  skillbridge-kind: \"wet\"\n", "  skillbridge-kind: \"wet\"\n  skillbridge-tags: \"wet, x\"\n")).unwrap();
        assert!(enforce(&root).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
