//! Playbooks are Markdown files in the SKILL.md format:
//!
//! ```text
//! ---
//! name: YouTube to Shorts
//! description: Cut vertical shorts from a long YouTube video.
//! triggers: [youtube, shorts, clip, vertical]
//! ---
//! # Steps
//! ...
//! ```
//!
//! Only the front matter is kept in the model's context until a prompt
//! matches; the body is injected on demand (see `kernel::playbooks`).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Playbook {
    pub name: String,
    pub description: String,
    pub triggers: Vec<String>,
    /// File stem, e.g. `youtube-to-shorts`.
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub body: String,
}

#[derive(Deserialize)]
struct FrontMatter {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    triggers: Vec<String>,
}

impl Playbook {
    pub fn parse(id: &str, text: &str) -> crate::Result<Self> {
        let text = text.trim_start_matches('\u{feff}');
        let rest = text
            .strip_prefix("---")
            .ok_or_else(|| crate::Error::ws(format!("playbook {id}: missing front matter")))?;
        let end = rest
            .find("\n---")
            .ok_or_else(|| crate::Error::ws(format!("playbook {id}: unterminated front matter")))?;
        let fm_src = &rest[..end];
        let body = rest[end + 4..].trim_start_matches(['\r', '\n']).to_string();
        // The front matter is a YAML subset; we accept `key: value` and
        // `key: [a, b]` lines, which also happen to be close to TOML.
        let fm = parse_front_matter(fm_src)
            .map_err(|e| crate::Error::ws(format!("playbook {id}: {e}")))?;
        Ok(Playbook { name: fm.name, description: fm.description, triggers: fm.triggers, id: id.to_string(), body })
    }

    pub fn render(&self) -> String {
        format!(
            "---\nname: {}\ndescription: {}\ntriggers: [{}]\n---\n{}",
            self.name,
            self.description.replace('\n', " "),
            self.triggers.join(", "),
            self.body.trim_end().to_string() + "\n"
        )
    }
}

fn parse_front_matter(src: &str) -> std::result::Result<FrontMatter, String> {
    let mut name = None;
    let mut description = String::new();
    let mut triggers = Vec::new();
    for line in src.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (k, v) = line.split_once(':').ok_or_else(|| format!("bad line `{line}`"))?;
        let v = v.trim();
        match k.trim() {
            "name" => name = Some(unquote(v)),
            "description" => description = unquote(v),
            "triggers" => {
                let inner = v.trim_start_matches('[').trim_end_matches(']');
                triggers = inner
                    .split(',')
                    .map(|t| unquote(t.trim()).to_lowercase())
                    .filter(|t| !t.is_empty())
                    .collect();
            }
            _ => {}
        }
    }
    Ok(FrontMatter { name: name.ok_or("missing name")?, description, triggers })
}

fn unquote(s: &str) -> String {
    s.trim_matches(|c| c == '"' || c == '\'').to_string()
}

/// Turn a display name into a file-safe slug.
pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_round_trips() {
        let src = "---\nname: X Thread Writer\ndescription: Turn a clip into a thread\ntriggers: [thread, x, twitter]\n---\n# Steps\n1. Hook\n";
        let p = Playbook::parse("x-thread-writer", src).unwrap();
        assert_eq!(p.name, "X Thread Writer");
        assert_eq!(p.triggers, vec!["thread", "x", "twitter"]);
        assert!(p.body.starts_with("# Steps"));
        let again = Playbook::parse("x-thread-writer", &p.render()).unwrap();
        assert_eq!(p, again);
    }

    #[test]
    fn rejects_missing_front_matter() {
        assert!(Playbook::parse("bad", "# no front matter").is_err());
    }

    #[test]
    fn slugs() {
        assert_eq!(slugify("Content & Media"), "content-media");
        assert_eq!(slugify("  Code / DevOps!! "), "code-devops");
    }
}
