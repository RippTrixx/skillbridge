//! Discrimination check for a skill's verify: does it FAIL when the thing it
//! claims to prove is broken?
//!
//! A verify.sh that passes is only worth something if it would fail against a
//! broken program or a different input. After SkillBridge's own verify passes,
//! the miner runs the same verify again, in the same box, under two negative
//! controls (see `Miner::discrimination_gate`):
//!
//! * STUB: every program the cartridge declares (run config `stub_bins`, else
//!   its package.json `bin` / pyproject scripts, plus the box recipe's
//!   `/cartridge/.dos/bin` shims) is put on PATH as a stub. One stub prints
//!   nothing and exits 3, the other prints junk and exits 0. The verify must
//!   fail under both. Only for skills whose scripts call one of them.
//! * FIXTURE: for skills that take input (their run usage declares a
//!   `<placeholder>`) and ship input fixtures under assets/, every fixture is
//!   replaced by junk for one run (on the host, restored right after) and the
//!   verify must fail. Input-free commands (list, help, version) are skipped.
//!
//! A skill whose verify still passes is demoted to `fail` with the reason
//! "verify does not discriminate: ...". Universal engine: nothing here names
//! a cartridge; the programs come from the cartridge's own declarations.
//!
//! Also here: the static check that verify.sh really runs run.sh (a parsed
//! command, not a comment or a string) and the list of commands that never
//! count as a real check.

use std::path::{Path, PathBuf};

/// Bumped when the discrimination check changes: folded into the proof
/// cache key, so a skill proven before the check (or by an older one) is
/// verified, and checked, once more.
pub const DISCRIM_VERSION: &str = "discrim-v1";

/// The check's own record in a skill's assets/ (never a fixture).
pub const DISCRIM_LOG: &str = "discrim.log";

/// SKILL.md key with the last check's one-line summary.
pub const DISCRIM_KEY: &str = "skillbridge-discrim";

/// Where the real fixtures wait while the FIXTURE run sees junk (inside the
/// skill folder, so an interrupted run is undone by the next verify).
pub const FIXTURE_HOLD: &str = ".dos-discrim-fixtures";

/// What a changed fixture holds during the FIXTURE run.
pub const JUNK_FIXTURE: &str = "dos-discrim: changed input fixture\n";

/// Printed by a check command whose own setup failed (not the verify).
pub const SETUP_FAILED: &str = "@@DOS-DISCRIM-SETUP-FAILED@@";

pub const REASON_PREFIX: &str = "verify does not discriminate";

/// Commands that never prove anything on their own: they read the
/// environment, shuffle text or files, or always succeed. A verify line made
/// only of these (plus the shell's own words) is not a real check.
pub const WEAK: &[&str] = &[
    "uname", "hostname", "whoami", "id", "date", "pwd", "env", "printenv", "which", "type", "hash", "basename", "dirname", "tr", "cut", "sort", "uniq", "tee", "seq", "yes", "nproc", "arch", "tty", "stat", "realpath", "readlink", "mktemp", "trap", "wait", "chmod", "ln", "mv", "false", "unset", "shift", "declare", "jq", "rev", "fold", "column", "nl", "xxd", "od", "hexdump", "file", "du", "df", "md5sum", "sha1sum", "sha256sum", "cksum", "base64", "pushd", "popd", "umask", "ulimit", "getconf", "locale", "groups", "logname", "users", "uptime", "free",
];

/// Words that only prefix the program they run.
const PREFIXES: &[&str] = &["exec", "env", "nice", "nohup", "time", "sudo", "xargs", "stdbuf", "setsid", "then", "do", "else", "elif", "if", "while", "until", "!", "builtin", "{", "("];

/// Whether option `opt` of prefix command `owner` takes the next word as its
/// value (`env -u NAME`, `env -C DIR`, `nice -n 5`, `sudo -u USER`).
fn opt_takes_arg(owner: &str, opt: &str) -> bool {
    if opt.contains('=') {
        return false;
    }
    let list: &[&str] = match owner {
        "env" => &["-u", "--unset", "-C", "--chdir", "-S", "--split-string"],
        "nice" => &["-n", "--adjustment"],
        "sudo" => &["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U"],
        "xargs" => &["-I", "-L", "-P", "-d", "-n", "-s", "-E", "-a"],
        "stdbuf" => &["-i", "-o", "-e"],
        _ => &[],
    };
    list.contains(&opt)
}

/// The first program word of one shell command (assignments and prefixes
/// like `env`, `timeout 30`, `exec` skipped). None: it runs nothing.
pub fn program_word(words: &[String]) -> Option<(usize, String)> {
    let mut i = 0;
    while i < words.len() {
        let w = words[i].as_str();
        if is_assignment(w) || PREFIXES.contains(&w) {
            i += 1;
            continue;
        }
        if (w == "env" || w == "xargs" || w == "nice" || w == "stdbuf") && i + 1 < words.len() && words[i + 1].starts_with('-') {
            i += 2;
            continue;
        }
        if w.starts_with('-') && i > 0 && prefix_owner(words, i).is_some() {
            // An option of the prefix: `env -u NAME cmd` skips NAME too.
            let owner = prefix_owner(words, i).unwrap_or_default();
            i += if opt_takes_arg(&owner, w) { 2 } else { 1 };
            continue;
        }
        if w == "timeout" {
            // timeout [-k N] [-s SIG] [--foreground] DURATION cmd ...
            i += 1;
            while i < words.len() && words[i].starts_with('-') {
                i += if ["-k", "-s", "--kill-after", "--signal"].contains(&words[i].as_str()) { 2 } else { 1 };
            }
            i += 1;
            continue;
        }
        if w == "command" {
            // `command -v x` only looks x up.
            if words.get(i + 1).is_some_and(|n| n == "-v" || n == "-V") {
                return Some((i, "command -v".into()));
            }
            i += 1;
            continue;
        }
        return Some((i, w.to_string()));
    }
    None
}

/// The prefix command (`env`, `nice`, `sudo`, ...) whose options run up to
/// word `i`, if `i` is one of them.
fn prefix_owner(words: &[String], i: usize) -> Option<String> {
    let mut j = i;
    while j > 0 {
        j -= 1;
        let w = words[j].as_str();
        if ["env", "xargs", "nice", "stdbuf", "exec", "sudo", "time"].contains(&w) {
            return Some(w.to_string());
        }
        // Walk back over earlier options and the values they took.
        let prev_is_opt = j > 0 && words[j - 1].starts_with('-') && !words[j - 1].contains('=');
        if !(w.starts_with('-') || prev_is_opt) {
            return None;
        }
    }
    None
}

fn is_assignment(w: &str) -> bool {
    let Some((k, _)) = w.split_once('=') else { return false };
    let k = k.strip_suffix('+').unwrap_or(k);
    !k.is_empty() && k.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A shell script as its simple commands: comments, heredoc bodies and
/// quoting removed; each command is its words (quotes stripped). Command
/// substitutions (`$(..)`, backticks) and `bash -c '...'` bodies are
/// commands of their own. Good enough for scripts SkillBridge sees; not a
/// full shell parser.
pub fn commands(src: &str) -> Vec<Vec<String>> {
    let text = src.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut out: Vec<Vec<String>> = vec![];
    let mut heredoc: Option<String> = None;
    for line in text.lines() {
        if let Some(end) = &heredoc {
            if line.trim_start_matches('\t').trim() == end {
                heredoc = None;
            }
            continue;
        }
        let (cmds, hd) = split_line(line);
        heredoc = hd;
        out.extend(cmds);
    }
    // `bash -c '<script>'` / `sh -c`: its body is commands too.
    let mut extra = vec![];
    for c in &out {
        if let Some((i, p)) = program_word(c) {
            if is_shell(&p) {
                if let Some(j) = c.iter().skip(i + 1).position(|w| w == "-c") {
                    if let Some(body) = c.get(i + 2 + j) {
                        extra.extend(commands(body));
                    }
                }
            }
        }
    }
    out.extend(extra);
    out
}

pub fn is_shell(p: &str) -> bool {
    matches!(p.rsplit('/').next().unwrap_or(p), "bash" | "sh" | "dash" | "zsh" | "ksh")
}

/// One line: its commands, and the heredoc terminator it opens (if any).
fn split_line(line: &str) -> (Vec<Vec<String>>, Option<String>) {
    let mut cmds: Vec<Vec<String>> = vec![];
    let mut words: Vec<String> = vec![];
    let mut cur = String::new();
    let mut in_word = false;
    let mut heredoc = None;
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    // Quote state: ' and " (a stack, so "$(...)" inside double quotes splits).
    let mut dq_depth: Vec<bool> = vec![]; // true = inside double quotes at this subst level
    let mut in_dq = false;
    let flush_word = |cur: &mut String, in_word: &mut bool, words: &mut Vec<String>| {
        if *in_word {
            words.push(std::mem::take(cur));
            *in_word = false;
        }
    };
    let flush_cmd = |words: &mut Vec<String>, cmds: &mut Vec<Vec<String>>| {
        if !words.is_empty() {
            cmds.push(std::mem::take(words));
        }
    };
    while i < chars.len() {
        let c = chars[i];
        if in_dq {
            match c {
                '"' => {
                    in_dq = false;
                    in_word = true;
                }
                '\\' if i + 1 < chars.len() => {
                    cur.push(chars[i + 1]);
                    i += 1;
                }
                '$' if chars.get(i + 1) == Some(&'(') && chars.get(i + 2) != Some(&'(') => {
                    // A command substitution inside double quotes.
                    flush_word(&mut cur, &mut in_word, &mut words);
                    flush_cmd(&mut words, &mut cmds);
                    dq_depth.push(true);
                    in_dq = false;
                    i += 1;
                }
                '`' => {
                    flush_word(&mut cur, &mut in_word, &mut words);
                    flush_cmd(&mut words, &mut cmds);
                }
                _ => {
                    cur.push(c);
                    in_word = true;
                }
            }
            i += 1;
            continue;
        }
        match c {
            '\'' => {
                in_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    cur.push(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                in_dq = true;
                in_word = true;
            }
            '\\' if i + 1 < chars.len() => {
                cur.push(chars[i + 1]);
                in_word = true;
                i += 1;
            }
            '#' if !in_word => break,
            ' ' | '\t' => flush_word(&mut cur, &mut in_word, &mut words),
            ';' | '&' | '|' | '{' | '}' | '`' => {
                if (c == '{' || c == '}') && in_word {
                    // `${VAR}` or a brace inside a word.
                    cur.push(c);
                } else {
                    flush_word(&mut cur, &mut in_word, &mut words);
                    flush_cmd(&mut words, &mut cmds);
                }
            }
            '$' if chars.get(i + 1) == Some(&'{') => {
                // ${...}: keep the whole expansion in the word.
                let mut depth = 0;
                while i < chars.len() {
                    cur.push(chars[i]);
                    if chars[i] == '{' {
                        depth += 1;
                    } else if chars[i] == '}' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    i += 1;
                }
                in_word = true;
            }
            '$' if chars.get(i + 1) == Some(&'(') && chars.get(i + 2) == Some(&'(') => {
                // $(( arithmetic )): part of the word.
                cur.push_str("$((");
                i += 3;
                let mut depth = 2;
                while i < chars.len() && depth > 0 {
                    if chars[i] == '(' {
                        depth += 1;
                    } else if chars[i] == ')' {
                        depth -= 1;
                    }
                    cur.push(chars[i]);
                    i += 1;
                }
                in_word = true;
                continue;
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                flush_word(&mut cur, &mut in_word, &mut words);
                flush_cmd(&mut words, &mut cmds);
                dq_depth.push(false);
                i += 1;
            }
            '(' => {
                if in_word && cur.ends_with('=') {
                    // arr=( ... ): an array, words of the assignment.
                    cur.push('(');
                } else {
                    flush_word(&mut cur, &mut in_word, &mut words);
                    flush_cmd(&mut words, &mut cmds);
                }
            }
            ')' => {
                flush_word(&mut cur, &mut in_word, &mut words);
                flush_cmd(&mut words, &mut cmds);
                if let Some(back_in_dq) = dq_depth.pop() {
                    if back_in_dq {
                        in_dq = true;
                        in_word = true;
                    }
                }
            }
            '<' if chars.get(i + 1) == Some(&'<') && chars.get(i + 2) != Some(&'<') => {
                // Heredoc: the body (until the terminator) is not commands.
                flush_word(&mut cur, &mut in_word, &mut words);
                let mut j = i + 2;
                if chars.get(j) == Some(&'-') {
                    j += 1;
                }
                while j < chars.len() && (chars[j] == ' ' || chars[j] == '\t') {
                    j += 1;
                }
                let mut term = String::new();
                while j < chars.len() && !matches!(chars[j], ' ' | '\t' | ';' | '|' | '&' | '>' | '<' | ')') {
                    if chars[j] != '\'' && chars[j] != '"' && chars[j] != '\\' {
                        term.push(chars[j]);
                    }
                    j += 1;
                }
                if !term.is_empty() {
                    heredoc = Some(term);
                }
                i = j;
                continue;
            }
            '>' | '<' => {
                // A redirection: its target is not a word of the command.
                flush_word(&mut cur, &mut in_word, &mut words);
                let mut j = i + 1;
                while j < chars.len() && matches!(chars[j], '>' | '&' | '|') {
                    j += 1;
                }
                if chars.get(j) == Some(&'(') {
                    // Process substitution >(...) / <(...): a command.
                    i = j;
                    continue;
                }
                while j < chars.len() && (chars[j] == ' ' || chars[j] == '\t') {
                    j += 1;
                }
                // Skip the target word (quotes included).
                let mut q: Option<char> = None;
                while j < chars.len() {
                    let d = chars[j];
                    match q {
                        Some(x) if d == x => q = None,
                        Some(_) => {}
                        None if d == '\'' || d == '"' => q = Some(d),
                        None if matches!(d, ' ' | '\t' | ';' | '|' | '&' | ')') => break,
                        None => {}
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
            _ => {
                // A digit right before a redirection (2>&1) belongs to it.
                if c.is_ascii_digit() && !in_word && matches!(chars.get(i + 1), Some('>') | Some('<')) {
                    i += 1;
                    continue;
                }
                cur.push(c);
                in_word = true;
            }
        }
        i += 1;
    }
    flush_word(&mut cur, &mut in_word, &mut words);
    flush_cmd(&mut words, &mut cmds);
    (cmds, heredoc)
}

fn names_run_sh(w: &str) -> bool {
    w == "run.sh" || w.ends_with("/run.sh")
}

fn var_ref(w: &str) -> Option<&str> {
    let v = w.strip_prefix('$')?;
    let v = v.strip_prefix('{').and_then(|v| v.strip_suffix('}')).unwrap_or(v);
    (!v.is_empty() && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some(v)
}

/// verify.sh really runs scripts/run.sh: a parsed command (directly, through
/// bash/sh/source, or through a variable or function that holds it), not a
/// comment, an echo or a string.
pub fn runs_run_sh(verify: &str) -> bool {
    // Variables assigned a path to run.sh (anywhere, function bodies too).
    let mut vars: Vec<String> = vec![];
    for c in &commands(verify) {
        for w in c {
            if let Some((k, v)) = w.split_once('=') {
                if is_assignment(w) && names_run_sh(v.trim_end_matches(['"', '\''])) {
                    vars.push(k.to_string());
                }
            }
        }
    }
    // A function definition runs nothing by itself: its body counts only
    // through a call (`r(){ bash "$D/scripts/run.sh" "$@"; }` then `r x`).
    let (main, defs) = split_functions(verify);
    let mut funcs: Vec<String> = vec![];
    loop {
        let before = funcs.len();
        for (name, body) in &defs {
            if !funcs.contains(name) && commands(body).iter().any(|c| calls_run_sh(c, &vars) || program_word(c).is_some_and(|(_, p)| funcs.contains(&p))) {
                funcs.push(name.clone());
            }
        }
        if funcs.len() == before {
            break;
        }
    }
    commands(&main).iter().any(|c| calls_run_sh(c, &vars) || program_word(c).is_some_and(|(_, p)| funcs.contains(&p)))
}

/// A shell function definition's name and what follows its `()` (or
/// `function name`) on that line.
fn fn_def(line: &str) -> Option<(String, String)> {
    let t = line.trim();
    let (head, rest) = if let Some(r) = t.strip_prefix("function ") {
        let r = r.trim_start();
        let end = r.find(|c: char| c.is_whitespace() || c == '(' || c == '{').unwrap_or(r.len());
        let rest = r[end..].trim_start();
        (r[..end].to_string(), rest.strip_prefix("()").unwrap_or(rest).to_string())
    } else {
        let p = t.find("()")?;
        (t[..p].trim().to_string(), t[p + 2..].to_string())
    };
    let ok = !head.is_empty() && head.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == ':' || c == '.');
    ok.then(|| (head, rest.trim().to_string()))
}

/// The script without its function definitions, and each definition's
/// name and body (one-line `f(){ ...; }` and multi-line `f() {` ... `}`).
fn split_functions(src: &str) -> (String, Vec<(String, String)>) {
    let lines: Vec<&str> = src.lines().collect();
    let mut main = String::new();
    let mut defs: Vec<(String, String)> = vec![];
    let mut i = 0;
    while i < lines.len() {
        let Some((name, mut rest)) = fn_def(lines[i]) else {
            main.push_str(lines[i]);
            main.push('\n');
            i += 1;
            continue;
        };
        if rest.is_empty() && lines.get(i + 1).is_some_and(|n| n.trim().starts_with('{')) {
            i += 1;
            rest = lines[i].trim().to_string();
        }
        let Some(open) = rest.strip_prefix('{').or_else(|| rest.strip_prefix('(')) else {
            // Not a definition we can read (e.g. `x() cmd`): leave it as is.
            main.push_str(lines[i]);
            main.push('\n');
            i += 1;
            continue;
        };
        let depth0 = |s: &str| s.matches('{').count() as i64 - s.matches('}').count() as i64;
        let mut body = open.to_string();
        let mut depth = 1 + depth0(open);
        i += 1;
        while depth > 0 && i < lines.len() {
            depth += depth0(lines[i]);
            body.push('\n');
            body.push_str(lines[i]);
            i += 1;
        }
        let body = body.trim_end().trim_end_matches('}').trim_end().trim_end_matches(';').to_string();
        defs.push((name, body));
    }
    (main, defs)
}

fn calls_run_sh(c: &[String], vars: &[String]) -> bool {
    let Some((i, p)) = program_word(c) else { return false };
    let hit = |w: &str| names_run_sh(w) || var_ref(w).is_some_and(|v| vars.iter().any(|x| x == v));
    if hit(&p) {
        return true;
    }
    if is_shell(&p) || p == "source" || p == "." {
        // The first word that isn't an option is the script.
        let mut j = i + 1;
        while j < c.len() && c[j].starts_with('-') {
            if c[j] == "-c" {
                return false; // its body is parsed as commands of its own
            }
            j += 1;
        }
        return c.get(j).is_some_and(|w| hit(w));
    }
    false
}

/// The programs to stub for a skill's box: the run config's `stub_bins`
/// when it names any, else what the cartridge declares (package.json `bin`,
/// pyproject scripts) plus the box recipe's shims in `<cart>/.dos/bin`.
pub fn stub_bins(cart: &Path, cfg_bins: &[String]) -> Vec<String> {
    let mut v: Vec<String> = if !cfg_bins.is_empty() {
        cfg_bins.to_vec()
    } else {
        let mut v = super::miner::declared_bins(cart);
        if let Ok(rd) = std::fs::read_dir(cart.join(".dos").join("bin")) {
            let mut shims: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
            shims.sort();
            v.extend(shims);
        }
        v
    };
    let mut seen = std::collections::HashSet::new();
    v.retain(|n| bin_name_ok(n) && seen.insert(n.clone()));
    v
}

fn bin_name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() < 64 && !n.starts_with('-') && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.') && n != "." && n != ".."
}

/// Which of `bins` the skill's own scripts (scripts/*) run as a command.
pub fn bins_used(dir: &Path, bins: &[String]) -> Vec<String> {
    let mut text = String::new();
    if let Ok(rd) = std::fs::read_dir(dir.join("scripts")) {
        let mut fs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
        fs.sort();
        for f in fs {
            text.push_str(&std::fs::read_to_string(&f).unwrap_or_default());
            text.push('\n');
        }
    }
    let cmds = commands(&text);
    let mut used: Vec<String> = vec![];
    for b in bins {
        let named = cmds.iter().any(|c| {
            // As the program, or anywhere as a bare word (`npx rea`, `REA=$(command -v rea)`,
            // `xargs rea`): a path or a longer name doesn't count.
            c.iter().any(|w| w == b || w.rsplit('/').next() == Some(b.as_str()) && w.contains("/.dos/bin/"))
        });
        if named {
            used.push(b.clone());
        }
    }
    used
}

/// The skill's input fixtures: every file under assets/ except SkillBridge's
/// own records (verify log, timing, proof, this check's log, failure
/// snapshots, side files).
pub fn fixtures(dir: &Path) -> Vec<String> {
    let assets = dir.join("assets");
    let mut out = vec![];
    fn walk(d: &Path, rel: &str, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        let mut es: Vec<_> = rd.flatten().collect();
        es.sort_by_key(|e| e.file_name());
        for e in es {
            let n = e.file_name().to_string_lossy().to_string();
            let r = if rel.is_empty() { n.clone() } else { format!("{rel}/{n}") };
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if rel.is_empty() && n == "failed" {
                    continue;
                }
                walk(&e.path(), &r, out);
            } else if ft.is_file() {
                if rel.is_empty() && ["verify.log", "verify.ms", "verify.proof", DISCRIM_LOG].contains(&n.as_str()) {
                    continue;
                }
                if n.starts_with(".dos") {
                    continue;
                }
                out.push(r);
            }
        }
    }
    walk(&assets, "", &mut out);
    out
}

/// The fixtures the skill's own scripts use: named by their path under
/// assets/ (or a folder above it), by their file name, or through the whole
/// assets folder (`"$D/assets"`, `assets/.`, `assets/*`). Files under assets/
/// that no script names (example outputs, notes) are not inputs.
pub fn fixtures_used(dir: &Path, fx: &[String]) -> Vec<String> {
    let mut text = String::new();
    if let Ok(rd) = std::fs::read_dir(dir.join("scripts")) {
        let mut fs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
        fs.sort();
        for f in fs {
            for l in std::fs::read_to_string(&f).unwrap_or_default().lines() {
                if !l.trim_start().starts_with('#') {
                    text.push_str(l);
                    text.push('\n');
                }
            }
        }
    }
    let word = |c: char| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-';
    // `needle` in the text, not followed by more of a path word. A bare
    // file name must stand alone as a word (`run.sh tiny-elf`), not end some
    // other path (`"$OUT/doctor.json"` is an output, not the fixture).
    let names = |needle: &str| {
        let bare = !needle.starts_with("assets/");
        let mut from = 0;
        while let Some(i) = text[from..].find(needle) {
            let at = from + i;
            let before = text[..at].chars().next_back();
            let after = text[at + needle.len()..].chars().next();
            let before_ok = if bare { before.is_none_or(|c| matches!(c, ' ' | '\t' | '"' | '\'' | '=' | '(')) } else { true };
            if before_ok && !after.is_some_and(word) {
                return true;
            }
            from = at + needle.len();
        }
        false
    };
    // The whole folder: `assets` as the last path part, or `assets/.`, `assets/*`.
    let whole = {
        let mut hit = false;
        let mut from = 0;
        while let Some(i) = text[from..].find("assets") {
            let at = from + i;
            let before = text[..at].chars().next_back();
            let rest = &text[at + 6..];
            let path_before = before.is_none_or(|c| c == '/' || c == '"' || c == '\'' || c == ' ' || c == '=');
            let tail_ok = match rest.chars().next() {
                None => true,
                Some('/') => matches!(rest.chars().nth(1), None | Some('.') | Some('*') | Some('"') | Some('\'') | Some(' ') | Some('\n')) && !rest[1..].starts_with(".."),
                Some(c) => !word(c),
            };
            if path_before && tail_ok {
                hit = true;
                break;
            }
            from = at + 6;
        }
        hit
    };
    fx.iter()
        .filter(|r| {
            if whole || names(&format!("assets/{r}")) {
                return true;
            }
            // A folder above it.
            let parts: Vec<&str> = r.split('/').collect();
            if (1..parts.len()).any(|k| names(&format!("assets/{}", parts[..k].join("/")))) {
                return true;
            }
            // Its file name, used from inside the folder (`cd assets; run.sh tiny-elf`).
            let base = parts.last().copied().unwrap_or("");
            base.len() >= 3 && names(base)
        })
        .cloned()
        .collect()
}

/// The skill takes input: its run usage (run.sh's `# usage:` line or the
/// `skillbridge-run` it was proven with) declares a `<placeholder>`.
pub fn takes_input(usage: Option<&str>) -> bool {
    let Some(u) = usage else { return false };
    let mut rest = u;
    while let Some(a) = rest.find('<') {
        let tail = &rest[a + 1..];
        if let Some(b) = tail.find('>') {
            let inner = &tail[..b];
            if !inner.trim().is_empty() && !inner.contains('<') {
                return true;
            }
            rest = &tail[b..];
        } else {
            break;
        }
    }
    false
}

/// The two stubs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stub {
    /// Prints nothing, exits 3.
    Silent,
    /// Prints junk, exits 0.
    Junk,
}

impl Stub {
    pub fn body(self) -> &'static str {
        match self {
            Stub::Silent => "#!/bin/sh\nexit 3\n",
            Stub::Junk => "#!/bin/sh\necho 'dos-discrim: stub output, not the real program'\nexit 0\n",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Stub::Silent => "a stub that prints nothing and exits 3",
            Stub::Junk => "a stub that prints junk and exits 0",
        }
    }
    pub fn tag(self) -> &'static str {
        match self {
            Stub::Silent => "stub-silent",
            Stub::Junk => "stub-junk",
        }
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The verify run (`run`, the plain `timeout ... bash verify.sh` command)
/// with `bins` stubbed on PATH for that command only. The stub dir is made
/// first and removed after; the result is the verify's own exit code, or 97
/// with SETUP_FAILED printed when the stubs couldn't be made. Never `exit`s,
/// so it can sit inside the verify fence (whose cleanup must still run).
pub fn stub_run(run: &str, bins: &[String], stub: Stub) -> String {
    let mut setup = String::from("__DS=$(mktemp -d /tmp/dos-discrim-stub.XXXXXX 2>/dev/null || mktemp -d)");
    for b in bins.iter().filter(|b| bin_name_ok(b)) {
        setup.push_str(&format!(" && printf %s {} > \"$__DS/{b}\" && chmod 755 \"$__DS/{b}\"", sh_quote(stub.body())));
    }
    format!("if {setup}; then env PATH=\"$__DS:$PATH\" {run}; __dsrc=$?; rm -rf \"$__DS\"; (exit $__dsrc); else echo {SETUP_FAILED}; (exit 97); fi")
}

/// Swap the fixtures for junk (the real ones move to FIXTURE_HOLD). Returns
/// how many were swapped; on any error everything is put back.
pub fn swap_fixtures(dir: &Path, fx: &[String]) -> std::io::Result<usize> {
    restore_fixtures(dir);
    let hold = dir.join(FIXTURE_HOLD);
    std::fs::create_dir_all(&hold)?;
    let mut n = 0;
    for r in fx {
        if r.split('/').any(|p| p == ".." || p.is_empty()) {
            continue;
        }
        let from = dir.join("assets").join(r);
        let to = hold.join(r);
        if let Some(p) = to.parent() {
            std::fs::create_dir_all(p)?;
        }
        let res = std::fs::rename(&from, &to).and_then(|_| std::fs::write(&from, JUNK_FIXTURE));
        if let Err(e) = res {
            restore_fixtures(dir);
            return Err(e);
        }
        n += 1;
    }
    Ok(n)
}

/// Put back fixtures a FIXTURE run swapped out (also after an interrupted
/// run: called before every verify). True when something was restored.
pub fn restore_fixtures(dir: &Path) -> bool {
    let hold = dir.join(FIXTURE_HOLD);
    if !hold.is_dir() {
        return false;
    }
    fn walk(base: &Path, d: &Path, assets: &Path) {
        let Ok(rd) = std::fs::read_dir(d) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, assets);
            } else if let Ok(rel) = p.strip_prefix(base) {
                let to = assets.join(rel);
                if let Some(par) = to.parent() {
                    let _ = std::fs::create_dir_all(par);
                }
                let _ = std::fs::remove_file(&to);
                let _ = std::fs::rename(&p, &to);
            }
        }
    }
    walk(&hold, &hold, &dir.join("assets"));
    let _ = std::fs::remove_dir_all(&hold);
    true
}

/// One run of the check, as the gate saw it.
#[derive(Clone, Debug)]
pub struct Probe {
    pub tag: &'static str,
    /// The verify exited 0 (and didn't time out): it did NOT discriminate.
    pub passed: bool,
    /// The run says nothing (box error, setup failure).
    pub inconclusive: Option<String>,
    pub code: Option<i32>,
    pub timed_out: bool,
    pub tail: String,
}

/// What the gate decided for one skill.
#[derive(Clone, Debug, Default)]
pub struct Verdict {
    /// Demote: the reason ("verify does not discriminate: ...").
    pub demote: Option<String>,
    /// Which check demoted it: "stub" or "fixture".
    pub by: Option<&'static str>,
    /// A check couldn't say (box error): keep the pass, cache no proof.
    pub inconclusive: Option<String>,
    /// One line for SKILL.md.
    pub summary: String,
    pub probes: Vec<Probe>,
    pub stub_applies: bool,
    pub fixture_applies: bool,
    pub box_broken: bool,
}

pub fn probe_from(tag: &'static str, res: &std::result::Result<super::ExecResult, String>) -> Probe {
    match res {
        Ok(r) if r.output.contains(SETUP_FAILED) => Probe { tag, passed: false, inconclusive: Some(format!("{tag}: the check's setup failed in the box")), code: r.code, timed_out: r.timed_out, tail: tail_of(&r.output) },
        Ok(r) => Probe { tag, passed: r.code == Some(0) && !r.timed_out, inconclusive: None, code: r.code, timed_out: r.timed_out, tail: tail_of(&r.output) },
        Err(e) => Probe { tag, passed: false, inconclusive: Some(format!("{tag}: {e}")), code: None, timed_out: false, tail: String::new() },
    }
}

fn tail_of(s: &str) -> String {
    let t: Vec<&str> = s.lines().rev().filter(|l| !l.trim().is_empty()).take(2).collect();
    t.into_iter().rev().collect::<Vec<_>>().join(" / ").chars().take(200).collect()
}

pub fn outcome_word(p: &Probe) -> String {
    if let Some(i) = &p.inconclusive {
        return format!("inconclusive ({i})");
    }
    if p.passed {
        return "PASSED (does not discriminate)".into();
    }
    if p.timed_out {
        return "fails (timed out)".into();
    }
    format!("fails (exit {})", p.code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_sh_through_a_function_with_env_unset() {
        // The pattern of a real REA skill (rea-provider-config): a helper
        // function that drops two env vars and runs run.sh, then calls it.
        let v = "#!/bin/bash\nset -euo pipefail\nD=\"$(cd \"$(dirname \"$0\")/..\" && pwd)\"\n# run.sh is a new bash\nRUN(){ env -u GHIDRA_INSTALL_DIR -u BASH_ENV bash \"$D/scripts/run.sh\" \"$@\"; }\nout=$(RUN get FOO)\necho \"$out\" | grep -q FOO\n";
        assert!(runs_run_sh(v));
        // Defined but never called: not a run.
        let v2 = "RUN(){ env -u X bash \"$D/scripts/run.sh\" \"$@\"; }\necho ok\n";
        assert!(!runs_run_sh(v2));
        // Multi-line definitions, a function calling a function.
        let v3 = "run() {\n  bash \"$D/scripts/run.sh\" \"$@\"\n}\nwrap() { run \"$@\"; }\nout=$(wrap a.bin)\n[ -n \"$out\" ]\n";
        assert!(runs_run_sh(v3));
        let v4 = "run()\n{\n  bash \"$D/scripts/run.sh\" \"$@\"\n}\necho \"run is defined\"\n";
        assert!(!runs_run_sh(v4));
        assert!(runs_run_sh("bash \"$D/scripts/run.sh\" x\n"));
        let w = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert_eq!(program_word(&w("env -u A -u B bash x.sh")).map(|p| p.1), Some("bash".into()));
        assert_eq!(program_word(&w("{ env -i PATH=/bin rea x")).map(|p| p.1), Some("rea".into()));
        assert_eq!(program_word(&w("nice -n 19 rea x")).map(|p| p.1), Some("rea".into()));
        assert_eq!(program_word(&w("sudo -u bob rea x")).map(|p| p.1), Some("rea".into()));
        assert_eq!(program_word(&w("env --unset=A rea x")).map(|p| p.1), Some("rea".into()));
        assert_eq!(program_word(&w("env -i rea x")).map(|p| p.1), Some("rea".into()));
    }

    #[test]
    fn run_sh_must_be_a_real_command() {
        // Real calls.
        assert!(runs_run_sh("#!/usr/bin/env bash\nbash \"$D/scripts/run.sh\" a b > /dev/null\n"));
        assert!(runs_run_sh("out=$(bash \"$(dirname \"$0\")/run.sh\" x)\n"));
        assert!(runs_run_sh("\"$S/run.sh\" ghidra > \"$OUT_DIR/f.txt\"\n"));
        assert!(runs_run_sh("set +e; bash \"$D/scripts/run.sh\" \"$D/assets/tiny-elf\" > /dev/null 2>&1; rc=$?; set -e\n"));
        assert!(runs_run_sh("RUN=\"$D/scripts/run.sh\"\nbash \"$RUN\" x\n"));
        assert!(runs_run_sh("r() { bash \"$D/scripts/run.sh\" \"$@\"; }\nr x\n"));
        assert!(runs_run_sh("if ! bash scripts/run.sh x; then exit 1; fi\n"));
        assert!(runs_run_sh("timeout 60 bash ./run.sh x | grep -q ok\n"));
        assert!(runs_run_sh("bash -c 'bash scripts/run.sh x'\n"));
        // A comment, an echo, a string, a heredoc body: not a call.
        assert!(!runs_run_sh("#!/usr/bin/env bash\n# this proves scripts/run.sh\nuname -s | grep -q .\n"));
        assert!(!runs_run_sh("node -e 'x' # run.sh\n"));
        assert!(!runs_run_sh("echo \"bash scripts/run.sh\"\n"));
        assert!(!runs_run_sh("X='bash run.sh'\ngrep -q run.sh SKILL.md\n"));
        assert!(!runs_run_sh("cat > /tmp/x <<'EOF'\nbash scripts/run.sh\nEOF\nnode -e 'process.exit(0)'\n"));
        assert!(!runs_run_sh("test -f scripts/run.sh\n[ -x \"$D/scripts/run.sh\" ]\n"));
    }

    #[test]
    fn program_words_skip_prefixes() {
        let w = |s: &str| commands(s).into_iter().next().and_then(|c| program_word(&c)).map(|x| x.1);
        assert_eq!(w("FOO=1 env BAR=2 timeout -k 5 30 rea scan x").as_deref(), Some("rea"));
        assert_eq!(w("command -v rea").as_deref(), Some("command -v"));
        assert_eq!(w("exec 9>/dev/null").as_deref(), None);
        assert_eq!(w("x=$((1+2))").as_deref(), None);
    }

    #[test]
    fn input_free_and_fixtures() {
        assert!(takes_input(Some("scripts/run.sh <binary> <declarations>")));
        assert!(!takes_input(Some("scripts/run.sh")));
        assert!(!takes_input(Some("scripts/run.sh [--json]")));
        assert!(!takes_input(None));
        let d = std::env::temp_dir().join(format!("discrim-fx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("assets/failed")).unwrap();
        std::fs::create_dir_all(d.join("assets/sub")).unwrap();
        for f in ["verify.log", "verify.ms", "verify.proof", "discrim.log", ".dos-verify-touched", "failed/verify.sh", "in.bin", "sub/b.json"] {
            std::fs::write(d.join("assets").join(f), "x").unwrap();
        }
        assert_eq!(fixtures(&d), vec!["in.bin".to_string(), "sub/b.json".to_string()]);
        // Only what the scripts use is an input.
        std::fs::create_dir_all(d.join("scripts")).unwrap();
        std::fs::create_dir_all(d.join("assets/examples")).unwrap();
        std::fs::write(d.join("assets/examples/result.json"), "{}").unwrap();
        let all = vec!["examples/result.json".to_string(), "in.bin".to_string(), "sub/b.json".to_string()];
        std::fs::write(d.join("scripts/verify.sh"), "# assets/examples/result.json is what it looks like\nbash \"$D/scripts/run.sh\" \"$D/assets/in.bin\"\n").unwrap();
        assert_eq!(fixtures_used(&d, &all), vec!["in.bin".to_string()]);
        std::fs::write(d.join("scripts/verify.sh"), "bash \"$D/scripts/run.sh\" \"$D/assets/sub\"\n").unwrap();
        assert_eq!(fixtures_used(&d, &all), vec!["sub/b.json".to_string()]);
        std::fs::write(d.join("scripts/verify.sh"), "bash \"$D/scripts/run.sh\" x > \"$OUT/result.json\"\n").unwrap();
        assert!(fixtures_used(&d, &all).is_empty(), "an output path with the same file name is not the fixture");
        std::fs::write(d.join("scripts/verify.sh"), "cd \"$T\"\nbash \"$D/scripts/run.sh\" in.bin\n").unwrap();
        assert_eq!(fixtures_used(&d, &all), vec!["in.bin".to_string()], "a bare file name");
        std::fs::write(d.join("scripts/verify.sh"), "cd \"$D/assets\"\nbash ../scripts/run.sh in.bin\n").unwrap();
        assert_eq!(fixtures_used(&d, &all), all, "the whole folder");
        std::fs::write(d.join("scripts/verify.sh"), "cp -r \"$D/assets/.\" \"$T/\"\n").unwrap();
        assert_eq!(fixtures_used(&d, &all).len(), 3);
        std::fs::write(d.join("scripts/verify.sh"), "printf 'x' > \"$T/in\"\nbash \"$D/scripts/run.sh\" \"$T/in\"\n").unwrap();
        assert!(fixtures_used(&d, &all).is_empty(), "inline input: no fixture");
        let _ = std::fs::remove_dir_all(d.join("scripts"));
        let _ = std::fs::remove_dir_all(d.join("assets/examples"));
        // Swap and restore: bytes come back exactly.
        std::fs::write(d.join("assets/in.bin"), [0u8, 1, 2, 255]).unwrap();
        assert_eq!(swap_fixtures(&d, &fixtures(&d)).unwrap(), 2);
        assert_eq!(std::fs::read_to_string(d.join("assets/in.bin")).unwrap(), JUNK_FIXTURE);
        assert!(restore_fixtures(&d));
        assert_eq!(std::fs::read(d.join("assets/in.bin")).unwrap(), vec![0u8, 1, 2, 255]);
        assert_eq!(std::fs::read_to_string(d.join("assets/sub/b.json")).unwrap(), "x");
        assert!(!d.join(FIXTURE_HOLD).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stub_bins_come_from_the_cartridge_declarations() {
        let d = std::env::temp_dir().join(format!("discrim-bins-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".dos/bin")).unwrap();
        std::fs::write(d.join("package.json"), r#"{"name":"@x/tool","bin":{"tool":"cli.js","tool-agents":"cli.js"}}"#).unwrap();
        std::fs::write(d.join(".dos/bin/helper"), "").unwrap();
        assert_eq!(stub_bins(&d, &[]), vec!["tool", "tool-agents", "helper"]);
        assert_eq!(stub_bins(&d, &["only".to_string()]), vec!["only"]);
        std::fs::create_dir_all(d.join("sk/scripts")).unwrap();
        std::fs::write(d.join("sk/scripts/run.sh"), "#!/bin/bash\n# tool is great\nREA=$(command -v tool)\n\"$REA\" x\n").unwrap();
        assert_eq!(bins_used(&d.join("sk"), &stub_bins(&d, &[])), vec!["tool"]);
        std::fs::write(d.join("sk/scripts/run.sh"), "#!/bin/bash\n# tool\necho tool-ish\nnode x.js\n").unwrap();
        assert!(bins_used(&d.join("sk"), &stub_bins(&d, &[])).is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
}
