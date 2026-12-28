//! Progressive playbook loading.
//!
//! Every turn the model sees only a one-line index of the workspace's
//! playbooks (name + description). A playbook's full body is injected into
//! context only when the prompt matches it, and its tokens are charged to the
//! budget at that moment. This keeps a cartridge with dozens of playbooks
//! cheap until one is actually needed.

use crate::workspace::Playbook;

use super::budget::estimate_tokens;

#[derive(Debug, Clone, PartialEq)]
pub struct Match<'a> {
    pub playbook: &'a Playbook,
    pub score: u32,
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Score a prompt against one playbook.
///
/// * each trigger word/phrase present in the prompt: +3
/// * each significant word of the playbook name present: +2
pub fn score(prompt: &str, pb: &Playbook) -> u32 {
    let pw = words(prompt);
    let joined = format!(" {} ", pw.join(" "));
    let mut s = 0;
    for t in &pb.triggers {
        let tw = words(t);
        if tw.is_empty() {
            continue;
        }
        let phrase = format!(" {} ", tw.join(" "));
        if joined.contains(&phrase) {
            s += 3;
        }
    }
    for w in words(&pb.name) {
        if w.len() > 2 && pw.contains(&w) {
            s += 2;
        }
    }
    s
}

/// Minimum score for a playbook to be injected.
pub const THRESHOLD: u32 = 3;

/// Matching playbooks, best first. Only these get their bodies loaded.
pub fn match_playbooks<'a>(prompt: &str, playbooks: &'a [Playbook]) -> Vec<Match<'a>> {
    let mut m: Vec<Match> = playbooks
        .iter()
        .map(|p| Match { playbook: p, score: score(prompt, p) })
        .filter(|m| m.score >= THRESHOLD)
        .collect();
    m.sort_by(|a, b| b.score.cmp(&a.score).then(a.playbook.name.cmp(&b.playbook.name)));
    m
}

/// The cheap always-on index.
pub fn index(playbooks: &[Playbook]) -> String {
    let mut s = String::from("Available playbooks (load on demand):\n");
    for p in playbooks {
        s.push_str(&format!("- {}: {}\n", p.name, p.description));
    }
    s
}

pub fn body_tokens(pb: &Playbook) -> u64 {
    estimate_tokens(&pb.body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pb(name: &str, triggers: &[&str]) -> Playbook {
        Playbook {
            name: name.into(),
            description: String::new(),
            triggers: triggers.iter().map(|s| s.to_string()).collect(),
            id: crate::workspace::slugify(name),
            body: "x".repeat(400),
        }
    }

    fn set() -> Vec<Playbook> {
        vec![
            pb("YouTube to Shorts", &["youtube", "shorts", "vertical", "clip"]),
            pb("X Thread Writer", &["thread", "tweet", "x thread"]),
            pb("LinkedIn Carousel", &["linkedin", "carousel", "slides"]),
        ]
    }

    #[test]
    fn matches_the_right_playbook() {
        let s = set();
        let m = match_playbooks("Extract 3 Shorts from YouTube Video", &s);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].playbook.name, "YouTube to Shorts");
        assert!(m[0].score >= 6);
    }

    #[test]
    fn multi_word_triggers_need_the_phrase() {
        let s = set();
        let m = match_playbooks("write an x thread about MCP", &s);
        assert_eq!(m[0].playbook.name, "X Thread Writer");
        // "x" alone in another context must not hit the phrase trigger
        assert!(score("box x ray", &s[1]) < THRESHOLD);
    }

    #[test]
    fn nothing_injected_for_unrelated_prompts() {
        let s = set();
        assert!(match_playbooks("what's the weather", &s).is_empty());
    }

    #[test]
    fn ranks_best_first_and_index_is_cheap() {
        let s = set();
        let m = match_playbooks("turn this youtube clip into a linkedin carousel", &s);
        assert_eq!(m.len(), 2);
        assert!(m[0].score >= m[1].score);
        let idx = index(&s);
        assert!(estimate_tokens(&idx) < body_tokens(&s[0]) * 3);
    }
}
