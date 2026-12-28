//! Read-compatibility with skills written before the project was renamed.
//!
//! SkillBridge's own SKILL.md metadata keys are `skillbridge-*`
//! (`skillbridge-verified`, `skillbridge-run`, ...). Skills mined by earlier
//! builds carry the same keys under the legacy `domain-os-*` prefix. They are
//! read as if they had the new prefix, and the library upgrades their front
//! matter in place the first time it reads them.
//!
//! The proof hash (`miner::skill_proof_hash`) folds every key back to its
//! legacy spelling before hashing, so the rename is hash-neutral: a skill
//! proven under the old keys keeps a valid proof under the new ones, and
//! nothing that was actually verified changes.

use std::borrow::Cow;

/// The current metadata key prefix.
pub const PREFIX: &str = "skillbridge-";
/// The prefix earlier builds wrote (read-compat alias only; never written).
pub const LEGACY_PREFIX: &str = "domain-os-";

/// A metadata key with the legacy prefix renamed (`domain-os-run` ->
/// `skillbridge-run`); any other key unchanged.
pub fn key(k: &str) -> Cow<'_, str> {
    match k.strip_prefix(LEGACY_PREFIX) {
        Some(rest) => Cow::Owned(format!("{PREFIX}{rest}")),
        None => Cow::Borrowed(k),
    }
}

/// The form of one SKILL.md line the proof hash reads: a line whose first
/// word is a `skillbridge-*` key is hashed with the legacy prefix, so old and
/// new spellings of the same line hash alike.
pub fn canonical_line(l: &str) -> Cow<'_, str> {
    let t = l.trim_start();
    match t.strip_prefix(PREFIX) {
        Some(rest) => Cow::Owned(format!("{}{LEGACY_PREFIX}{rest}", &l[..l.len() - t.len()])),
        None => Cow::Borrowed(l),
    }
}

/// A SKILL.md with every legacy key in its front matter renamed, or None
/// when it has none. Only the key prefix changes: every other byte stays.
pub fn upgrade_text(md: &str) -> Option<String> {
    let mut out = String::with_capacity(md.len() + 64);
    let mut changed = false;
    let mut fences = 0;
    for (i, line) in md.split_inclusive('\n').enumerate() {
        if line.trim_end() == "---" && (i == 0 || fences == 1) {
            fences += 1;
            out.push_str(line);
            continue;
        }
        if fences == 1 {
            let t = line.trim_start();
            if let Some(rest) = t.strip_prefix(LEGACY_PREFIX) {
                out.push_str(&line[..line.len() - t.len()]);
                out.push_str(PREFIX);
                out.push_str(rest);
                changed = true;
                continue;
            }
        }
        out.push_str(line);
    }
    changed.then_some(out)
}

/// Upgrade one skill folder's SKILL.md in place (true when it changed).
pub fn upgrade_skill(dir: &std::path::Path) -> bool {
    let p = dir.join("SKILL.md");
    let Ok(md) = std::fs::read_to_string(&p) else { return false };
    match upgrade_text(&md) {
        Some(n) => std::fs::write(&p, n).is_ok(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_keys_read_as_new_and_hash_alike() {
        assert_eq!(key("domain-os-verified"), "skillbridge-verified");
        assert_eq!(key("skillbridge-run"), "skillbridge-run");
        assert_eq!(key("other"), "other");
        assert_eq!(canonical_line("  skillbridge-vein: \"x\""), "  domain-os-vein: \"x\"");
        assert_eq!(canonical_line("  domain-os-vein: \"x\""), "  domain-os-vein: \"x\"");
        assert_eq!(canonical_line("body text"), "body text");
    }

    #[test]
    fn upgrade_renames_only_front_matter_keys() {
        let md = "---\nname: a\nmetadata:\n  domain-os-kind: \"dry\"\n  domain-os-verified: \"pass\"\n---\n\n# A\ndomain-os-kind stays in the body\n";
        let n = upgrade_text(md).unwrap();
        assert_eq!(n, "---\nname: a\nmetadata:\n  skillbridge-kind: \"dry\"\n  skillbridge-verified: \"pass\"\n---\n\n# A\ndomain-os-kind stays in the body\n");
        assert_eq!(upgrade_text(&n), None);
        for (a, b) in md.lines().zip(n.lines()) {
            assert_eq!(canonical_line(a), canonical_line(b));
        }
    }
}
