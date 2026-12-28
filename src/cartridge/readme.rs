//! README.md → playbook. Pulls out what a model needs to operate a repo:
//! what it is, when to use it, how to run it, where outputs go. Also finds the
//! first real screenshot (skipping CI/status badges).

use super::Entrypoint;

pub const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_REFERENCE_CHARS: usize = 8_000;

/// Hugging Face (and Jekyll-style) YAML front matter at the top of README.md.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrontMeta {
    pub title: Option<String>,
    pub emoji: Option<String>,
    pub sdk: Option<String>,
    pub app_file: Option<String>,
    pub short_description: Option<String>,
    pub tags: Vec<String>,
    pub thumbnail: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImageRef {
    pub alt: String,
    pub url: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReadmeInfo {
    pub front: FrontMeta,
    pub title: Option<String>,
    pub purpose: String,
    pub features: Vec<String>,
    pub usage: Vec<String>,
    pub setup: Vec<String>,
    pub headings: Vec<String>,
    pub images: Vec<ImageRef>,
    /// README text without front matter.
    pub body: String,
}

impl ReadmeInfo {
    /// One or two sentences for the library card.
    pub fn summary(&self) -> String {
        let src = self.front.short_description.clone().unwrap_or_else(|| self.purpose.clone());
        let mut out = String::new();
        for sentence in src.split_inclusive(". ") {
            if out.len() + sentence.len() > 180 && !out.is_empty() {
                break;
            }
            out.push_str(sentence);
        }
        clip(out.trim(), 200)
    }
}

/// Split off `---` front matter; returns (meta, rest).
pub fn split_front_matter(text: &str) -> (FrontMeta, &str) {
    let t = text.trim_start_matches('\u{feff}').trim_start();
    let Some(rest) = t.strip_prefix("---") else { return (FrontMeta::default(), t) };
    if !rest.starts_with(['\n', '\r']) {
        return (FrontMeta::default(), t);
    }
    let Some(end) = rest.find("\n---") else { return (FrontMeta::default(), t) };
    let yaml = &rest[..end];
    let after = rest[end + 4..].trim_start_matches(|c| c != '\n').trim_start_matches(['\r', '\n']);
    let mut m = FrontMeta::default();
    let mut in_tags = false;
    for line in yaml.lines() {
        let trimmed = line.trim();
        if in_tags {
            if let Some(tag) = trimmed.strip_prefix("- ") {
                m.tags.push(unquote(tag));
                continue;
            }
            in_tags = false;
        }
        let Some((k, v)) = trimmed.split_once(':') else { continue };
        let v = unquote(v.trim());
        match k.trim() {
            "title" => m.title = Some(v),
            "emoji" => m.emoji = Some(v),
            "sdk" => m.sdk = Some(v),
            "app_file" => m.app_file = Some(v),
            "short_description" => m.short_description = Some(v),
            "thumbnail" => m.thumbnail = Some(v).filter(|s| !s.is_empty()),
            "tags" => {
                if v.starts_with('[') {
                    m.tags = v.trim_matches(['[', ']']).split(',').map(|s| unquote(s.trim())).filter(|s| !s.is_empty()).collect();
                } else {
                    in_tags = v.is_empty();
                }
            }
            _ => {}
        }
    }
    (m, after)
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches(|c| c == '"' || c == '\'').to_string()
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n - 1).collect();
    out.push('…');
    out
}

/// Markdown inline → plain text.
pub fn strip_inline(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == '!' && b.get(i + 1) == Some(&'[') {
            // image: drop entirely
            if let Some(end) = find_link_end(&b, i + 1) {
                i = end;
                continue;
            }
        }
        if c == '[' {
            if let Some(close) = b[i..].iter().position(|&x| x == ']').map(|p| p + i) {
                if b.get(close + 1) == Some(&'(') {
                    if let Some(paren) = b[close..].iter().position(|&x| x == ')').map(|p| p + close) {
                        out.extend(&b[i + 1..close]);
                        i = paren + 1;
                        continue;
                    }
                }
            }
        }
        if c == '<' {
            if let Some(end) = b[i..].iter().position(|&x| x == '>').map(|p| p + i) {
                let tag: String = b[i + 1..end].iter().collect();
                if tag.chars().next().is_some_and(|x| x.is_ascii_alphabetic() || x == '/') {
                    i = end + 1;
                    continue;
                }
            }
        }
        if c == '*' || c == '`' || (c == '_' && b.get(i + 1) == Some(&'_')) {
            i += if c == '_' { 2 } else { 1 };
            continue;
        }
        // _emphasis_ (but keep snake_case words intact)
        if c == '_' {
            let prev_word = i > 0 && b[i - 1].is_alphanumeric();
            let next_word = b.get(i + 1).is_some_and(|x| x.is_alphanumeric());
            if !(prev_word && next_word) {
                i += 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn find_link_end(b: &[char], open_bracket: usize) -> Option<usize> {
    let close = b[open_bracket..].iter().position(|&x| x == ']')? + open_bracket;
    if b.get(close + 1) != Some(&'(') {
        return None;
    }
    let paren = b[close..].iter().position(|&x| x == ')')? + close;
    Some(paren + 1)
}

/// Every image reference outside code blocks, in document order.
pub fn find_images(text: &str) -> Vec<ImageRef> {
    let mut out = Vec::new();
    let mut in_code = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        let mut rest = line;
        // Markdown ![alt](url "title")
        while let Some(p) = rest.find("![") {
            let tail = &rest[p + 2..];
            let Some(close) = tail.find("](") else { break };
            let alt = &tail[..close];
            let after = &tail[close + 2..];
            let Some(end) = after.find(')') else { break };
            let url = after[..end].split_whitespace().next().unwrap_or("").trim_matches(['<', '>']);
            if !url.is_empty() {
                out.push(ImageRef { alt: alt.to_string(), url: url.to_string() });
            }
            rest = &after[end..];
        }
        // HTML <img ... src="...">
        let lower = line.to_ascii_lowercase();
        let mut from = 0;
        while let Some(p) = lower[from..].find("<img") {
            let start = from + p;
            let end = lower[start..].find('>').map(|e| start + e).unwrap_or(lower.len());
            let tag = &line[start..end];
            let tag_l = &lower[start..end];
            let attr = |name: &str| -> Option<String> {
                let i = tag_l.find(&format!("{name}="))? + name.len() + 1;
                let q = tag.as_bytes().get(i).copied()?;
                if q == b'"' || q == b'\'' {
                    let s = &tag[i + 1..];
                    Some(s[..s.find(q as char)?].to_string())
                } else {
                    Some(tag[i..].split_whitespace().next()?.to_string())
                }
            };
            if let Some(src) = attr("src") {
                out.push(ImageRef { alt: attr("alt").unwrap_or_default(), url: src });
            }
            from = end.max(start + 4);
        }
    }
    out
}

/// Status/CI badges, logos and vector icons are never used as a preview.
pub fn is_badge(img: &ImageRef) -> bool {
    let u = img.url.to_ascii_lowercase();
    let a = img.alt.to_ascii_lowercase();
    const HOSTS: &[&str] = &[
        "shields.io", "badge", "badgen", "travis-ci", "circleci", "codecov", "coveralls", "/workflows/",
        "/actions/", "gitter", "discord", "colab.research", "star-history", "contrib.rocks", "forthebadge",
        "readthedocs.org/projects", "pepy.tech", "img.youtube.com/vi", "api.netlify", "sonarcloud",
        "codefactor", "deepsource", "snyk.io", "fossa", "app.codacy", "zenodo", "doi.org", "opencollective",
        "buymeacoffee", "ko-fi", "paypal", "producthunt.com/widgets", "trendshift",
    ];
    let path = u.split(['?', '#']).next().unwrap_or(&u);
    HOSTS.iter().any(|h| u.contains(h))
        || path.ends_with(".svg")
        || u.contains(".svg")
        || u.contains("status")
        || u.contains("logo")
        || u.contains("favicon")
        || u.contains("icon")
        || a.contains("badge")
        || a.contains("logo")
        || a.contains("license")
        || a.contains("build status")
        || a.contains("version")
        || u.starts_with("data:")
}

pub fn mime_for(path: &str) -> Option<&'static str> {
    let p = path.to_ascii_lowercase();
    let p = p.split(['?', '#']).next().unwrap_or(&p);
    Some(match p.rsplit('.').next()? {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        _ => return None,
    })
}

pub fn ext_for_mime(mime: &str) -> Option<&'static str> {
    Some(match mime.split(';').next()?.trim() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        _ => return None,
    })
}

fn heading(line: &str) -> Option<(usize, String)> {
    let t = line.trim_start();
    let level = t.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&level) && t[level..].starts_with(' ') {
        return Some((level, strip_inline(t[level..].trim().trim_end_matches('#'))));
    }
    let l = t.to_ascii_lowercase();
    for (tag, lvl) in [("<h1", 1), ("<h2", 2), ("<h3", 3)] {
        if l.starts_with(tag) {
            let text = strip_inline(t);
            if !text.is_empty() {
                return Some((lvl, text));
            }
        }
    }
    None
}

fn section_is(h: &str, words: &[&str]) -> bool {
    let h = h.to_ascii_lowercase();
    words.iter().any(|w| h.contains(w))
}

const USAGE: &[&str] = &["usage", "quick", "getting started", "get started", "run", "example", "cli", "command", "how to use", "demo", "inference"];
const SETUP: &[&str] = &["install", "setup", "set up", "requirement", "build", "prerequisite", "dependenc"];
const FEATURES: &[&str] = &["feature", "what it does", "capabilit", "highlight", "overview", "why", "what is", "about"];
const SHELL_LANGS: &[&str] = &["", "sh", "bash", "shell", "console", "zsh", "powershell", "ps1", "pwsh", "cmd", "bat", "shell-session", "terminal"];

fn command_lines(lang: &str, block: &[String]) -> Vec<String> {
    let console = matches!(lang, "console" | "shell-session" | "terminal");
    block
        .iter()
        .filter_map(|l| {
            let t = l.trim();
            let (prompted, cmd) = match t.strip_prefix("$ ").or_else(|| t.strip_prefix("> ")).or_else(|| t.strip_prefix("PS> ")) {
                Some(c) => (true, c.trim()),
                None => (false, t),
            };
            if cmd.is_empty() || cmd.starts_with('#') || cmd.starts_with("//") || cmd.to_ascii_lowercase().starts_with("rem ") {
                return None;
            }
            if console && !prompted {
                return None; // output line
            }
            Some(clip(cmd, 160))
        })
        .collect()
}

pub fn parse(text: &str) -> ReadmeInfo {
    let (front, body) = split_front_matter(text);
    let mut info = ReadmeInfo { front, body: body.to_string(), ..Default::default() };
    info.images = find_images(body);

    let mut current = String::new();
    let mut in_code: Option<(String, Vec<String>)> = None;
    let mut para: Vec<String> = Vec::new();
    let mut purpose_done = false;
    let mut first_shell_block: Vec<String> = Vec::new();

    let flush_para = |para: &mut Vec<String>, info: &mut ReadmeInfo, done: &mut bool, current: &str| {
        if !*done && !para.is_empty() {
            let text = strip_inline(&para.join(" "));
            let alpha = text.chars().filter(|c| c.is_alphabetic()).count();
            let in_meta_section = section_is(current, SETUP) || section_is(current, &["license", "contribut", "citation", "acknowledg"]);
            if alpha >= 30 && !in_meta_section {
                info.purpose = clip(&text, 600);
                *done = true;
            }
        }
        para.clear();
    };

    for line in body.lines() {
        let t = line.trim_start();
        if let Some((lang, buf)) = in_code.as_mut() {
            if t.starts_with("```") || t.starts_with("~~~") {
                let lang = lang.clone();
                if SHELL_LANGS.contains(&lang.as_str()) {
                    let cmds = command_lines(&lang, buf);
                    if section_is(&current, SETUP) {
                        info.setup.extend(cmds);
                    } else if section_is(&current, USAGE) {
                        info.usage.extend(cmds);
                    } else if first_shell_block.is_empty() {
                        first_shell_block = cmds;
                    }
                }
                in_code = None;
            } else {
                buf.push(line.to_string());
            }
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            flush_para(&mut para, &mut info, &mut purpose_done, &current);
            let lang = t.trim_start_matches(['`', '~']).split_whitespace().next().unwrap_or("").to_ascii_lowercase();
            in_code = Some((lang, Vec::new()));
            continue;
        }
        if let Some((level, h)) = heading(line) {
            flush_para(&mut para, &mut info, &mut purpose_done, &current);
            if level == 1 && info.title.is_none() && !h.is_empty() {
                info.title = Some(clip(&h, 60));
            } else if !h.is_empty() {
                info.headings.push(h.clone());
            }
            current = h;
            continue;
        }
        if t.is_empty() {
            flush_para(&mut para, &mut info, &mut purpose_done, &current);
            continue;
        }
        let bullet = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")).or_else(|| t.strip_prefix("+ ")).or_else(|| {
            let d = t.chars().take_while(|c| c.is_ascii_digit()).count();
            (d > 0 && t[d..].starts_with(". ")).then(|| &t[d + 2..])
        });
        if let Some(b) = bullet {
            flush_para(&mut para, &mut info, &mut purpose_done, &current);
            if section_is(&current, FEATURES) || (info.features.len() < 3 && !purpose_done) {
                let s = strip_inline(b);
                if s.len() > 3 && info.features.len() < 8 {
                    info.features.push(clip(&s, 140));
                }
            }
            continue;
        }
        // Skip badge rows, html wrappers, tables and quotes for the purpose paragraph.
        if t.starts_with('|') || t.starts_with('>') || t.starts_with("[![") || t.starts_with("![") || t.starts_with('<') {
            if t.starts_with('>') && !purpose_done {
                para.push(t.trim_start_matches('>').to_string());
            }
            continue;
        }
        para.push(t.to_string());
    }
    flush_para(&mut para, &mut info, &mut purpose_done, &current);
    if info.usage.is_empty() {
        info.usage = first_shell_block;
    }
    info.usage.truncate(12);
    info.setup.truncate(8);
    if info.purpose.is_empty() {
        if let Some(d) = &info.front.short_description {
            info.purpose = d.clone();
        }
    }
    info
}

const STOP: &[&str] = &[
    "the", "and", "for", "with", "that", "this", "from", "your", "you", "are", "into", "using", "use", "can", "will",
    "have", "has", "its", "our", "all", "any", "not", "but", "which", "their", "them", "also", "via", "more", "how",
    "what", "when", "run", "app", "tool", "tools", "based", "simple", "easy", "fast", "make", "made", "new", "one",
    "repo", "repository", "project", "github", "open", "source", "library", "python", "readme", "install",
];

/// Trigger words for the manual: repo-name parts, tags, then the most
/// frequent content words of the purpose and feature lines.
pub fn triggers(repo_name: &str, info: &ReadmeInfo, extra: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |w: &str| {
        let w = w.trim().to_lowercase();
        if w.len() >= 3 && !STOP.contains(&w.as_str()) && !out.contains(&w) && out.len() < 14 {
            out.push(w);
        }
    };
    for w in extra {
        push(w);
    }
    for w in repo_name.split(|c: char| !c.is_alphanumeric()) {
        push(w);
    }
    for t in &info.front.tags {
        push(t);
    }
    let mut freq: Vec<(String, usize)> = Vec::new();
    let text = format!("{} {}", info.purpose, info.features.join(" "));
    for w in text.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
        if w.len() < 4 || STOP.contains(&w) || w.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        match freq.iter_mut().find(|(k, _)| k == w) {
            Some((_, n)) => *n += 1,
            None => freq.push((w.to_string(), 1)),
        }
    }
    freq.sort_by_key(|f| std::cmp::Reverse(f.1));
    for (w, _) in freq.into_iter().take(8) {
        push(&w);
    }
    out
}

/// The manual body (front matter is added by `Playbook::render`).
pub fn render_manual(name: &str, source: &str, info: &ReadmeInfo, entrypoints: &[Entrypoint], trig: &[String]) -> String {
    let mut s = String::new();
    s.push_str(&format!("# {name} — Repo Manual\n\n"));
    s.push_str(&format!("Generated by SkillBridge from README.md of `{source}`. Edit freely; sync keeps your edits.\n\n"));

    s.push_str("## Purpose (what it is)\n");
    if info.purpose.is_empty() {
        s.push_str("The README does not describe the project in prose. Infer the purpose from the entrypoints below and ask the user before running anything.\n");
    } else {
        s.push_str(&info.purpose);
        s.push('\n');
    }
    if !info.features.is_empty() {
        s.push('\n');
        for f in &info.features {
            s.push_str(&format!("- {f}\n"));
        }
    }

    s.push_str("\n## Activation Rules (when to use it)\n");
    s.push_str(&format!("- Use this cartridge when the user's request is about: {}.\n", trig.join(", ")));
    if let Some(sdk) = &info.front.sdk {
        s.push_str(&format!("- This is a Hugging Face Space built with {sdk}; its app entrypoint serves a local UI.\n"));
    }
    s.push_str("- Only the tools listed below belong to this cartridge. Do not call tools from other workspaces.\n");
    s.push_str("- If the request is outside this repository's scope, say so instead of improvising commands.\n");

    s.push_str("\n## CLI / Script Entrypoints (how to run it)\n");
    s.push_str("Working directory: the cartridge root. Show the exact command and get the user's go-ahead before executing.\n\n");
    if entrypoints.is_empty() {
        s.push_str("- No entrypoints detected.\n");
    }
    for e in entrypoints {
        let d = if e.description.is_empty() { String::new() } else { format!(" — {}", e.description) };
        s.push_str(&format!("- **{}**: `{}`{}\n", e.name, e.command, d));
    }
    if !info.setup.is_empty() {
        s.push_str("\nSetup (run once, only with the user's OK):\n```sh\n");
        for c in &info.setup {
            s.push_str(c);
            s.push('\n');
        }
        s.push_str("```\n");
    }
    if !info.usage.is_empty() {
        s.push_str("\nUsage examples from the README:\n```sh\n");
        for c in &info.usage {
            s.push_str(c);
            s.push('\n');
        }
        s.push_str("```\n");
    }

    s.push_str("\n## Output Folder\n");
    s.push_str("Write every generated file, log and download to `./state/outputs` (pass it as the tool's output flag when it has one). ");
    s.push_str("`state/` is excluded from git, so outputs survive `git pull` and never get committed.\n");

    if !info.body.trim().is_empty() {
        s.push_str("\n## README (reference)\n");
        let body = info.body.trim();
        if body.len() > MAX_REFERENCE_CHARS {
            let mut cut = MAX_REFERENCE_CHARS;
            while !body.is_char_boundary(cut) {
                cut -= 1;
            }
            s.push_str(&body[..cut]);
            s.push_str("\n\n…(truncated)\n");
        } else {
            s.push_str(body);
            s.push('\n');
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const HF: &str = "\n---\ntitle: Whisper Clipper\nemoji: 🎬\nsdk: gradio\napp_file: app.py\nshort_description: Cut clips by transcript\ntags:\n  - video\n  - whisper\n---\n# Whisper Clipper\n\n[![CI](https://github.com/u/r/actions/workflows/ci.yml/badge.svg)](x) ![Logo](logo.png)\n\nCut highlight clips out of long videos by searching the Whisper transcript, then export vertical shorts.\n\n![Demo screenshot](docs/screenshot.png)\n\n## Features\n- Transcript search\n- 9:16 export\n\n## Usage\n```bash\n$ python clip.py --in talk.mp4 --out state/outputs\n# comment\n```\n";

    #[test]
    fn hugging_face_front_matter_is_stripped() {
        let i = parse(HF);
        assert_eq!(i.front.title.as_deref(), Some("Whisper Clipper"));
        assert_eq!(i.front.sdk.as_deref(), Some("gradio"));
        assert_eq!(i.front.tags, vec!["video", "whisper"]);
        assert!(!i.body.contains("sdk: gradio"));
        assert_eq!(i.title.as_deref(), Some("Whisper Clipper"));
        assert!(i.purpose.starts_with("Cut highlight clips"));
        assert_eq!(i.features, vec!["Transcript search", "9:16 export"]);
        assert_eq!(i.usage, vec!["python clip.py --in talk.mp4 --out state/outputs"]);
    }

    #[test]
    fn first_non_badge_image_wins() {
        let i = parse(HF);
        let first = i.images.iter().find(|x| !is_badge(x)).unwrap();
        assert_eq!(first.url, "docs/screenshot.png");
        let html = find_images("<p align=center><img alt=\"shot\" width=600 src='assets/demo.gif'></p>");
        assert_eq!(html[0].url, "assets/demo.gif");
        assert!(is_badge(&ImageRef { alt: "x".into(), url: "https://img.shields.io/pypi/v/x".into() }));
    }

    #[test]
    fn manual_has_all_sections() {
        let i = parse(HF);
        let t = triggers("whisper-clipper", &i, &[]);
        assert!(t.contains(&"whisper".to_string()) && t.contains(&"clipper".to_string()));
        let m = render_manual("Whisper Clipper", "github.com/u/r", &i, &[], &t);
        for h in ["## Purpose", "## Activation Rules", "## CLI / Script Entrypoints", "## Output Folder", "./state/outputs"] {
            assert!(m.contains(h), "missing {h}");
        }
    }
}
