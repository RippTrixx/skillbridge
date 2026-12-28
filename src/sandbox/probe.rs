//! PROBES (spec v4): find a cartridge's executable surface with no model.
//!
//! The help scan only sees what a program prints under a "Commands:" header
//! and its `--long` flags. Probes add what that misses, generically, by
//! language and framework (never by cartridge name):
//! - P1 HTTP routes in source (Go `"METHOD /path"` and router calls, Express,
//!   FastAPI/Flask, Axum/Actix, Next.js `app/**/route.ts`);
//! - P2 entry points and their arguments (Go `main` packages and the `flag`
//!   package / cobra, Cargo bins and clap, package.json `bin` and
//!   commander/yargs, pyproject scripts and argparse/click, shell `case`
//!   flags), plus a Go-aware reading of help output (`  -name type`);
//! - P3 script manifests (package.json scripts at any depth up to 3,
//!   Makefile targets, shell and Python scripts);
//! - P4 config and env schema (`*.example.json` keys, config struct json
//!   tags, env reads in Go/Python/Node/Rust);
//! - P5 MCP tool tables; P6 UI routes (Next.js pages, React Router,
//!   browser extension manifests);
//! - P7 run-and-observe: a server entry point started on 127.0.0.1 with GET
//!   on the public routes only, and an MCP server asked `tools/list`;
//! - P8/P9 strings in prebuilt binaries and API literals in JS sources and
//!   bundles: weak evidence, kept as candidates and never scored.
//!
//! Everything a probe runs runs in a throwaway box through `sandbox.exec`
//! (the scripts below); this module only builds the scripts and parses
//! their text output. Probes never create skills, never write the library,
//! never set a status and never retire an item. Scratch goes to
//! `/tmp/probe`, never `/cartridge` or `/out`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Box scratch folder for every probe.
pub const SCRATCH: &str = "/tmp/probe";
/// Excerpt cap (characters).
pub const EXCERPT_MAX: usize = 200;
/// Most endpoints per gap vein, most config items per gap vein.
pub const ENDPOINTS_PER_VEIN: usize = 12;
pub const CONFIG_PER_VEIN: usize = 15;
pub const UI_PER_VEIN: usize = 12;
/// Re-probe every this many passes (REPLAY `probe_every` default).
pub const DEFAULT_PROBE_EVERY: usize = 2;
/// The kinds probes add (bin, command, flag, script, endpoint, config, mcp-tool, ui).
pub const PROBE_KINDS: &[&str] = &["bin", "script", "endpoint", "config", "mcp-tool", "ui"];

pub const STRONG: &str = "strong";
pub const WEAK: &str = "weak";

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct Evidence {
    pub probe: String,
    pub src: String,
    #[serde(default)]
    pub excerpt: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ProbeItem {
    pub kind: String,
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub group: String,
    pub strength: String,
    pub evidence: Vec<Evidence>,
    /// Endpoints: the source marks the route public (P7 may GET it).
    #[serde(default, skip_serializing_if = "is_false")]
    pub public: bool,
    /// A later probe no longer saw it (kept: the denominator never shrinks).
    #[serde(default, skip_serializing_if = "is_false")]
    pub stale: bool,
}

impl ProbeItem {
    pub fn key(&self) -> String {
        format!("{}:{}", self.kind, self.id)
    }
    pub fn observed(&self) -> bool {
        self.evidence.iter().any(|e| e.probe == "P7" && e.excerpt.starts_with("observed"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ProbeStat {
    pub ok: bool,
    pub items: usize,
    pub ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

/// `surface.probe`: present only when a probe ran (`probe: true`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ProbeBlock {
    pub ran_ms: u64,
    #[serde(default)]
    pub box_image: String,
    #[serde(default)]
    pub probes: BTreeMap<String, ProbeStat>,
    #[serde(default)]
    pub items: Vec<ProbeItem>,
    #[serde(default)]
    pub candidates: Vec<ProbeItem>,
}

// ------------------------------------------------------------------ scrub

/// Secret-looking text, the same rules as the scripts byproduct (spec §4).
pub fn secret_hit(s: &str, keys: &[String]) -> Option<&'static str> {
    for k in keys {
        if k.len() >= 8 && s.contains(k.as_str()) {
            return Some("a key handed to the box");
        }
    }
    let b = s.as_bytes();
    let n = b.len();
    let up_or_digit = |c: u8| c.is_ascii_uppercase() || c.is_ascii_digit();
    let alnum = |c: u8| c.is_ascii_alphanumeric();
    let mut i = 0;
    while i < n {
        if s[i..].starts_with("AKIA") && n - i >= 20 && b[i + 4..i + 20].iter().all(|c| up_or_digit(*c)) {
            return Some("AKIA key");
        }
        if s[i..].starts_with("sk-") && (i == 0 || !alnum(b[i - 1])) && b[i + 3..].iter().take_while(|c| alnum(**c) || **c == b'-' || **c == b'_').count() >= 20 {
            return Some("sk- key");
        }
        for p in ["ghp_", "gho_", "xoxb-", "xoxp-"] {
            if s[i..].starts_with(p) && b[i + p.len()..].iter().take_while(|c| alnum(**c)).count() >= 6 {
                return Some("token prefix");
            }
        }
        if s[i..].starts_with("-----BEGIN") {
            return Some("-----BEGIN block");
        }
        i += 1;
        while i < n && !s.is_char_boundary(i) {
            i += 1;
        }
    }
    let low = s.to_lowercase();
    for w in ["password", "passwd", "secret", "token", "api_key", "api-key", "apikey"] {
        let mut from = 0;
        while let Some(j) = low[from..].find(w) {
            let at = from + j + w.len();
            if low[at..].starts_with('=') {
                let val: String = low[at + 1..].chars().take_while(|c| !c.is_whitespace()).collect();
                let val = val.trim_matches(|c| c == '"' || c == '\'');
                if val.chars().count() >= 6 && !val.starts_with('$') {
                    return Some("password/secret/token/api-key assignment");
                }
            }
            from = from + j + 1;
            while from < low.len() && !low.is_char_boundary(from) {
                from += 1;
            }
        }
    }
    None
}

/// Host paths a frozen script must never hold.
pub fn host_path_hit(s: &str) -> Option<&'static str> {
    ["/root/", "/home/", "/opt/skillbridge", "/var/lib/skillbridge", "/var/backups"].into_iter().find(|p| s.contains(p))
}

/// An evidence excerpt: one line, at most 200 characters, secrets withheld.
pub fn excerpt(s: &str) -> String {
    let one: String = s.trim().replace(['\t', '\r', '\n'], " ");
    if secret_hit(&one, &[]).is_some() {
        return "(excerpt withheld: looks like a secret)".into();
    }
    if one.chars().count() <= EXCERPT_MAX {
        return one;
    }
    let mut t: String = one.chars().take(EXCERPT_MAX - 1).collect();
    t.push('…');
    t
}

// ------------------------------------------------------------------ canonical ids

/// `{id}`, `:id`, `[id]`, `<id>`, `{id...}` -> `{}`; Go's `{$}` dropped;
/// trailing `/` stripped (except the root).
pub fn canon_path(p: &str) -> String {
    let p = p.split(['?', '#']).next().unwrap_or("");
    let mut segs: Vec<String> = vec![];
    for s in p.split('/') {
        if s.is_empty() || s == "{$}" {
            continue;
        }
        let param = (s.starts_with('{') && s.ends_with('}')) || (s.starts_with('[') && s.ends_with(']')) || (s.starts_with('<') && s.ends_with('>')) || (s.starts_with(':') && s.len() > 1);
        segs.push(if param { "{}".into() } else { s.to_string() });
    }
    format!("/{}", segs.join("/"))
}

pub fn endpoint_id(method: &str, path: &str) -> String {
    format!("{} {}", method.to_uppercase(), canon_path(path))
}

/// The gap-vein group of an item: path prefix, env family, UI section, owner.
pub fn group_of(kind: &str, id: &str) -> String {
    match kind {
        "endpoint" => {
            let path = id.split_once(' ').map(|x| x.1).unwrap_or(id);
            let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty() && *s != "{}").take(2).collect();
            format!("/{}", segs.join("/"))
        }
        "config" => {
            if let Some(n) = id.strip_prefix("env:") {
                let parts: Vec<&str> = n.split('_').collect();
                if parts.len() >= 3 {
                    format!("env:{}_{}_", parts[0], parts[1])
                } else {
                    format!("env:{}_", parts[0])
                }
            } else {
                let k = id.strip_prefix("config:").unwrap_or(id);
                format!("config:{}", k.split('.').next().unwrap_or(k))
            }
        }
        "ui" => {
            let r = id.strip_prefix("ui:").unwrap_or(id);
            if r.starts_with("extension") {
                return "ui:extension".into();
            }
            format!("ui:/{}", r.trim_start_matches('/').split('/').next().unwrap_or(""))
        }
        "mcp-tool" | "command" => id.split(' ').next().unwrap_or(id).to_string(),
        "flag" => flag_owner(id).0.to_string(),
        _ => id.to_string(),
    }
}

/// `owner -flag` -> (owner, flag). The owner can hold spaces (`bin cmd`).
pub fn flag_owner(id: &str) -> (&str, &str) {
    match id.rfind(" -") {
        Some(p) => (&id[..p], &id[p + 1..]),
        None => (id, ""),
    }
}

/// `-x` and `--x` are the same flag: the bare name.
pub fn flag_name(f: &str) -> &str {
    f.trim_start_matches('-')
}

// ------------------------------------------------------------------ the box scripts

/// Static gather (no cartridge code runs): grep and find over /cartridge,
/// written to /tmp/probe/static.txt, then split into line-aligned chunks.
/// Prints the chunk names.
pub fn gather_script() -> String {
    r#"set +e; S=/tmp/probe; mkdir -p $S/home $S/bin; rm -f $S/static.txt $S/chunk.*; cd /cartridge || exit 0
XD='--exclude-dir=node_modules --exclude-dir=.git --exclude-dir=vendor --exclude-dir=.dos --exclude-dir=dist --exclude-dir=build --exclude-dir=target --exclude-dir=.next --exclude-dir=testdata --exclude-dir=__pycache__ --exclude-dir=.venv --exclude-dir=venv --exclude-dir=fixtures --exclude-dir=__tests__ --exclude-dir=e2e --exclude-dir=test --exclude-dir=tests --exclude-dir=.cache --exclude-dir=.github --exclude=*_test.go --exclude=*.test.* --exclude=*.spec.* --exclude=test_*.py --exclude=*_test.py --exclude=*.min.js'
g() { grep -rnIZE "$@" $XD; }
PR='( -name node_modules -o -name .git -o -name vendor -o -name .dos -o -name dist -o -name build -o -name target -o -name .next -o -name testdata -o -name __pycache__ -o -name .venv -o -name venv -o -name fixtures -o -name __tests__ -o -name e2e -o -name test -o -name tests -o -name .cache -o -name .github ) -prune -o'
cl() { tr '\000' '\001' | cut -c1-400 | head -n "${1:-4000}"; }
{
echo '@@S mains'; grep -rlIE --include=*.go '^func main\(\)' . $XD | while read -r f; do dirname "$f"; done | sort -u | head -200
echo '@@S rsmains'; find . $PR -type f \( -path '*/src/main.rs' -o -path '*/src/bin/*.rs' \) -print 2>/dev/null | head -100
echo '@@S goflag'; g --include=*.go '\.(String|Bool|Int|Int64|Uint|Uint64|Float64|Duration|Func|BoolFunc|Var|TextVar|StringVar|BoolVar|IntVar|Int64Var|UintVar|Uint64Var|Float64Var|DurationVar|StringP|BoolP|IntP|Int64P|DurationP|StringVarP|BoolVarP|IntVarP|DurationVarP|StringSlice|StringSliceP|StringSliceVar|StringSliceVarP|StringArray|StringArrayP|StringArrayVarP|CountP)\((&[A-Za-z0-9_.]+, *)?"[-A-Za-z0-9]' . | cl
echo '@@S gocobra'; g --include=*.go 'Use: *"[a-z]' . | cl 500
echo '@@S gosub'; g --include=*.go -A14 'switch .*(os\.Args\[1\]|flag\.Arg\(0\)|fs\.Arg\(0\)|args\[0\])' . | cl 2000
echo '@@S pyarg'; g --include=*.py '(add_argument|click\.option|click\.argument|typer\.Option|add_parser)\(' . | cl
echo '@@S rsarg'; g --include=*.rs -A2 '#\[(arg|clap)\(.*long|\.long\("|#\[command\(.*name' . | cl
echo '@@S jsarg'; g --include=*.js --include=*.mjs --include=*.cjs --include=*.ts '\.(command|option|requiredOption)\( *['"'"'"`][-a-zA-Z]' . | cl
echo '@@S shcase'; g --include=*.sh '^[[:space:]]*-[-A-Za-z0-9=*|]*\)' . | cl
echo '@@S route'; g --include=*.go '"(GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS) /|HandleFunc\( *"/|\.(GET|POST|PUT|PATCH|DELETE|Get|Post|Put|Patch|Delete)\( *"/' . | cl 6000
g --include=*.js --include=*.mjs --include=*.cjs --include=*.ts '(app|router|server|fastify|r)\.(get|post|put|patch|delete)\( *['"'"'"`]/' . | cl 3000
g --include=*.py '@[A-Za-z_][A-Za-z0-9_.]*\.(get|post|put|patch|delete|route|api_route)\( *['"'"'"]/' . | cl 3000
g --include=*.rs '\.route\( *"/|#\[(get|post|put|patch|delete)\( *"/' . | cl 3000
echo '@@S nextroute'; find . $PR -type f \( -name route.ts -o -name route.js -o -name route.tsx \) -path '*/app/*' -print 2>/dev/null | head -400 | while read -r f; do grep -nHZE 'export +(async +)?(function|const) +(GET|POST|PUT|PATCH|DELETE)' "$f"; done | cl 2000
echo '@@S env'; g --include=*.go --include=*.py --include=*.js --include=*.mjs --include=*.ts --include=*.tsx --include=*.rs 'Getenv\(|LookupEnv\(|[Ee]nv[A-Za-z0-9]*\( *"[A-Z]|environ(\.get)?[\[(]|getenv\(|process\.env\.|process\.env\[|env::var(_os)?\(' . | cl 6000
echo '@@S cfgtag'; find . $PR -type f -name '*.go' \( -path '*/config/*' -o -path '*/conf/*' -o -path '*/settings/*' \) ! -name '*_test.go' -print 2>/dev/null | head -50 | while read -r f; do grep -nHZE 'json:"[A-Za-z_]' "$f"; done | cl 1000
echo '@@S mcp'; find . $PR -type f \( -name '*.go' -o -name '*.ts' -o -name '*.js' -o -name '*.py' \) -ipath '*mcp*' ! -name '*_test.go' -print 2>/dev/null | head -100 | while read -r f; do grep -nHZE -A2 'Name: *"[a-z][a-z0-9_]+"|\.(tool|registerTool)\( *['"'"'"][a-z]|@[A-Za-z_.]*tool\(' "$f"; done | cl 2000
echo '@@S ui'; find . $PR -type f \( -name 'page.tsx' -o -name 'page.jsx' -o -name 'page.js' -o -name 'page.ts' \) -path '*/app/*' -print 2>/dev/null | head -500
echo '@@S uiroute'; g --include=*.tsx --include=*.jsx --include=*.ts --include=*.js '(<Route[^>]*path=|path: *['"'"'"]/)' . | cl 1000
echo '@@S scripts'; find . -maxdepth 4 $PR -type f \( -name '*.sh' -o -name '*.py' -o -name '*.bat' \) -print 2>/dev/null | sort | head -400 | while read -r f; do
  d=$(echo "$f" | tr -cd / | wc -c); case "$f" in *.sh|*.bat) [ "$d" -le 3 ] || continue;; esac; case "${f##*/}" in test-*|test_*) continue;; esac
  h=0; u=0; a=0; m=0
  grep -qE -- '-h\|--help|--help\)|"--help"|-h\)|usage\(\)|print_usage|show_help' "$f" && h=1
  grep -qiE '^[#[:space:]]*usage:|usage\(\)|cat <<.*USAGE|echo +"?usage' "$f" && u=1
  grep -qE 'argparse|click\.|typer\.|optparse|sys\.argv' "$f" && a=1
  grep -qE '__name__ *== *.__main__.' "$f" && m=1
  echo "$f|$h|$u|$a|$m"; done
echo '@@S strings'; command -v strings >/dev/null 2>&1 && find . $PR -type f \( -name '*.wasm' -o -name '*.jar' -o -perm -u+x \) -size +100k -print 2>/dev/null | head -40 | while read -r f; do head -c 4 "$f" | grep -q 'ELF\|PK\|asm' || continue; strings -n 6 "$f" 2>/dev/null | grep -E '^/api/[A-Za-z0-9/_{}:.-]+$' | sort -u | head -200 | sed "s|^|$f\x01|"; done | cl 3000
echo '@@S bundle'; { grep -rnIZoE --include=*.js --include=*.mjs --include=*.ts --include=*.tsx "['\"\`]/api/[A-Za-z0-9/_{}\$.:-]*" . $XD; for d in dist build .next/static out public; do [ -d "$d" ] && grep -rnIZoE --include=*.js "['\"\`]/api/[A-Za-z0-9/_{}\$.:-]*" "$d"; done; } 2>/dev/null | cl 4000
for f in $(find . -maxdepth 3 $PR -type f \( -name package.json -o -name manifest.json \) -print 2>/dev/null | head -60) $(find . -maxdepth 2 $PR -type f \( -name pyproject.toml -o -name Cargo.toml -o -name Makefile -o -name justfile -o -name Justfile -o -name go.mod -o -name '*.example.json' -o -name 'config.schema.json' -o -name 'config.example.*' \) -print 2>/dev/null | head -60); do echo "@@F $f"; head -c 20000 "$f"; echo; done
} > $S/static.txt 2>/dev/null
cd $S && split -C 60000 -d -a 3 static.txt chunk. && ls chunk.* ; true"#
        .to_string()
}

pub fn read_chunk_script(name: &str) -> String {
    if !name.starts_with("chunk.") || !name[6..].chars().all(|c| c.is_ascii_digit()) {
        return "true".into();
    }
    format!("cat {SCRATCH}/{name}")
}

// ------------------------------------------------------------------ parsing the gather

#[derive(Debug, Default, Clone)]
pub struct Gather {
    pub sections: BTreeMap<String, Vec<String>>,
    /// `@@F <path>` dumps.
    pub files: Vec<(String, String)>,
}

pub fn parse_gather(text: &str) -> Gather {
    let mut g = Gather::default();
    enum Cur {
        None,
        S(String),
        F(usize),
    }
    let mut cur = Cur::None;
    for l in text.lines() {
        if let Some(n) = l.strip_prefix("@@S ") {
            cur = Cur::S(n.trim().to_string());
            g.sections.entry(n.trim().to_string()).or_default();
            continue;
        }
        if let Some(p) = l.strip_prefix("@@F ") {
            g.files.push((rel(p.trim()), String::new()));
            cur = Cur::F(g.files.len() - 1);
            continue;
        }
        match &cur {
            Cur::S(n) => g.sections.entry(n.clone()).or_default().push(l.to_string()),
            Cur::F(i) => {
                let f = &mut g.files[*i].1;
                f.push_str(l);
                f.push('\n');
            }
            Cur::None => {}
        }
    }
    g
}

/// `./a/b` -> `a/b`.
pub fn rel(p: &str) -> String {
    p.trim().trim_start_matches("./").to_string()
}

/// A grep line `path\x01N:content` (match) or `path\x01N-content` (context).
pub fn grep_line(l: &str) -> Option<(String, usize, bool, String)> {
    let (p, rest) = l.split_once('\u{1}')?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let n: usize = digits.parse().ok()?;
    let tail = &rest[digits.len()..];
    let (m, content) = match tail.chars().next()? {
        ':' => (true, &tail[1..]),
        '-' => (false, &tail[1..]),
        _ => return None,
    };
    Some((rel(p), n, m, content.to_string()))
}

/// Every quoted literal on a line ('…', "…", `…`), in order.
pub fn literals(s: &str) -> Vec<String> {
    let mut v = vec![];
    let mut it = s.char_indices().peekable();
    while let Some((_, c)) = it.next() {
        if c == '"' || c == '\'' || c == '`' {
            let mut lit = String::new();
            let mut closed = false;
            let mut esc = false;
            for (_, d) in it.by_ref() {
                if esc {
                    lit.push(d);
                    esc = false;
                    continue;
                }
                if d == '\\' {
                    esc = true;
                    continue;
                }
                if d == c {
                    closed = true;
                    break;
                }
                lit.push(d);
            }
            if closed {
                v.push(lit);
            }
        }
    }
    v
}

fn name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 64 && n.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// Go `flag`/pflag/cobra registration -> the flag name.
pub fn go_flag_name(content: &str) -> Option<String> {
    const M: &[&str] = &[
        "String", "Bool", "Int", "Int64", "Uint", "Uint64", "Float64", "Duration", "Func", "BoolFunc", "Var", "TextVar", "StringVar", "BoolVar", "IntVar", "Int64Var", "UintVar", "Uint64Var", "Float64Var", "DurationVar", "StringP", "BoolP", "IntP", "Int64P", "DurationP", "StringVarP", "BoolVarP", "IntVarP", "DurationVarP", "StringSlice", "StringSliceP", "StringSliceVar", "StringSliceVarP", "StringArray", "StringArrayP", "StringArrayVarP", "CountP",
    ];
    if content.trim_start().starts_with("//") {
        return None;
    }
    let bytes = content.as_bytes();
    for (paren, _) in content.match_indices('(') {
        let id_start = content[..paren].rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).map(|i| i + 1).unwrap_or(0);
        let meth = &content[id_start..paren];
        if !M.contains(&meth) || id_start == 0 || bytes[id_start - 1] != b'.' {
            continue;
        }
        let r = &content[..id_start - 1];
        let recv: String = if r.ends_with(')') { r.rsplit('.').next().unwrap_or("").to_string() } else { r.chars().rev().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect::<Vec<_>>().into_iter().rev().collect() };
        let rl = recv.to_ascii_lowercase();
        let recv_ok = rl == "flag" || rl.contains("flag") || rl == "fs" || rl.ends_with("fs") || rl == "set" || rl == "f";
        if !recv_ok {
            continue;
        }
        let after = content[paren + 1..].trim_start();
        let after = if after.starts_with('&') { after.split_once(',').map(|x| x.1.trim_start()).unwrap_or("") } else { after };
        let Some(lit) = after.strip_prefix('"').and_then(|a| a.split('"').next()) else { continue };
        if name_ok(lit) {
            return Some(lit.to_string());
        }
    }
    None
}

/// Flags on a help's option rows, single or double dash (Go prints
/// `  -addr string`; nmap-style tools print `  -sT`). Owner-agnostic.
pub fn help_flags(help: &str) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    for l in help.lines() {
        let t = l.trim_start();
        let indent = l.len() - t.len();
        if indent == 0 || indent > 8 || !t.starts_with('-') {
            continue;
        }
        // The flag column ends at two spaces or a tab.
        let col = t.split("  ").next().unwrap_or(t).split('\t').next().unwrap_or(t);
        for w in col.split(|c: char| c.is_whitespace() || c == ',' || c == '=' || c == '[' || c == '<') {
            let n = w.trim_start_matches('-');
            let dashes = w.len() - n.len();
            if !(1..=2).contains(&dashes) || !name_ok(n) || n.len() > 40 {
                continue;
            }
            let f = format!("{}{}", "-".repeat(dashes), n);
            if ["h", "help", "version"].contains(&n) || v.iter().any(|x| flag_name(x) == n) {
                continue;
            }
            v.push(f);
        }
    }
    v
}

/// argparse / click literals that are flags.
pub fn py_flags(content: &str) -> Vec<String> {
    literals(content).into_iter().filter(|l| l.starts_with('-') && name_ok(flag_name(l)) && !["-h", "--help"].contains(&l.as_str())).collect()
}

/// commander/yargs: `.option('-o, --out <dir>')` -> `--out` (or `-o`).
pub fn js_option_flag(content: &str) -> Option<String> {
    let at = content.find(".option(").or_else(|| content.find(".requiredOption("))?;
    let lit = literals(&content[at..]).into_iter().next()?;
    let toks: Vec<&str> = lit.split([',', ' ', '|']).filter(|w| w.starts_with('-')).collect();
    let pick = toks.iter().find(|w| w.starts_with("--")).or(toks.first())?;
    let n = flag_name(pick);
    name_ok(n).then(|| pick.to_string())
}

pub fn js_command(content: &str) -> Option<String> {
    let at = content.find(".command(")?;
    let lit = literals(&content[at..]).into_iter().next()?;
    let n = lit.split_whitespace().next()?.to_string();
    (name_ok(&n) && !n.starts_with('-') && n != "*").then_some(n)
}

/// clap: `#[arg(long = "x")]`, `#[arg(short, long)]` + the field on a
/// following line, `.long("x")`.
pub fn rust_long(content: &str, next: &[&str]) -> Option<String> {
    if let Some(at) = content.find(".long(") {
        let lit = literals(&content[at..]).into_iter().next()?;
        return name_ok(&lit).then(|| format!("--{lit}"));
    }
    if let Some(at) = content.find("long") {
        let rest = content[at + 4..].trim_start();
        if let Some(r) = rest.strip_prefix('=') {
            let lit = literals(r).into_iter().next()?;
            return name_ok(&lit).then(|| format!("--{lit}"));
        }
        for l in next {
            let t = l.trim();
            if t.starts_with("#[") || t.starts_with("///") || t.is_empty() {
                continue;
            }
            let t = t.strip_prefix("pub ").unwrap_or(t);
            let field = t.split(':').next()?.trim();
            if !field.is_empty() && field.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Some(format!("--{}", field.replace('_', "-")));
            }
            return None;
        }
    }
    None
}

/// Shell `case` labels: `  -o|--out)` -> [-o, --out].
pub fn sh_case_flags(content: &str) -> Vec<String> {
    let t = content.trim();
    let Some(lab) = t.split(')').next() else { return vec![] };
    lab.split('|')
        .map(|w| w.trim().trim_end_matches("=*").trim_end_matches('*').to_string())
        .filter(|w| w.starts_with('-') && name_ok(flag_name(w)) && !["-h", "--help", "-", "--"].contains(&w.as_str()))
        .collect()
}

const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

/// Routes a source line registers: (METHOD or ANY, raw path).
pub fn routes_in(content: &str) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = vec![];
    let t = content.trim_start();
    if t.starts_with("//") || t.starts_with('#') && !t.starts_with("#[") {
        return v;
    }
    // Go 1.22 mux patterns: "GET /path".
    for lit in literals(content) {
        if let Some((m, p)) = lit.split_once(' ') {
            if METHODS.contains(&m) && p.starts_with('/') && !p.contains(' ') {
                v.push((m.to_string(), p.to_string()));
            }
        }
    }
    if !v.is_empty() {
        return v;
    }
    // Router calls: .GET("/x", r.get('/x', @app.get("/x"), #[get("/x")].
    let low = content.to_ascii_lowercase();
    for m in METHODS {
        let ml = m.to_lowercase();
        for pat in [format!(".{ml}("), format!("#[{ml}(")] {
            let mut from = 0;
            while let Some(i) = low[from..].find(&pat) {
                let at = from + i + pat.len();
                if let Some(p) = literals(&content[at..]).into_iter().next().filter(|p| p.starts_with('/')) {
                    let lead = content[at..].trim_start().chars().next();
                    if matches!(lead, Some('"') | Some('\'') | Some('`')) {
                        v.push((m.to_string(), p));
                    }
                }
                from = at;
            }
        }
    }
    // Flask @app.route("/x", methods=[...]) / FastAPI api_route.
    if (low.contains(".route(") || low.contains(".api_route(") || low.contains("handlefunc(")) && v.is_empty() {
        let lits = literals(content);
        if let Some(p) = lits.iter().find(|p| p.starts_with('/')) {
            if low.contains("handlefunc(") && !low.contains(".route(") {
                v.push(("ANY".into(), p.clone()));
            } else if content.contains(".route(") && (low.contains("get(") || low.contains("post(") || low.contains("put(") || low.contains("delete(") || low.contains("patch(")) && !low.contains("methods") {
                // Axum: .route("/x", get(a).post(b))
                for m in METHODS {
                    let ml = m.to_lowercase();
                    let after = &low[low.find(".route(").unwrap_or(0)..];
                    if after.contains(&format!("{ml}(")) && after.find(&format!("{ml}(")).is_some_and(|i| i == 0 || !after.as_bytes()[i - 1].is_ascii_alphanumeric()) {
                        v.push((m.to_string(), p.clone()));
                    }
                }
            } else {
                let ms: Vec<String> = lits.iter().filter(|x| METHODS.contains(&x.to_ascii_uppercase().as_str())).map(|x| x.to_ascii_uppercase()).collect();
                if ms.is_empty() {
                    v.push(("GET".into(), p.clone()));
                } else {
                    v.extend(ms.into_iter().map(|m| (m, p.clone())));
                }
            }
        }
    }
    v
}

/// A Next.js app-router file path -> its route (`(group)` dropped,
/// `[x]`/`[...x]` -> `{}`), the part after the last `app/`.
pub fn next_route(path: &str) -> Option<String> {
    let p = path.trim_start_matches("./");
    let at = p.rfind("app/").filter(|i| *i == 0 || p.as_bytes()[i - 1] == b'/')?;
    let rest = &p[at + 4..];
    let mut segs: Vec<&str> = rest.split('/').collect();
    segs.pop();
    let segs: Vec<String> = segs.into_iter().filter(|s| !(s.starts_with('(') && s.ends_with(')')) && !s.starts_with('@') && !s.is_empty()).map(|s| if s.starts_with('[') { "{}".to_string() } else { s.to_string() }).collect();
    Some(format!("/{}", segs.join("/")))
}

/// Env names a source line reads.
pub fn env_names(content: &str) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    let mut push = |n: &str| {
        let ok = n.len() >= 3 && n.len() <= 64 && n.chars().next().is_some_and(|c| c.is_ascii_uppercase()) && n.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if ok && !v.iter().any(|x| x == n) {
            v.push(n.to_string());
        }
    };
    let t = content.trim_start();
    if t.starts_with("//") || t.starts_with('#') {
        return v;
    }
    let first_lit = |s: &str| -> Option<String> {
        let s = s.trim_start();
        if s.starts_with(['"', '\'', '`']) { literals(s).into_iter().next() } else { None }
    };
    for (i, _) in content.match_indices("process.env.") {
        let n: String = content[i + 12..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        push(&n);
    }
    for key in ["process.env[", "environ["] {
        for (i, _) in content.match_indices(key) {
            if let Some(l) = first_lit(&content[i + key.len()..]) {
                push(&l);
            }
        }
    }
    // Any call whose name holds "env" (Getenv, LookupEnv, envBool, env_int),
    // os.environ.get(...), env::var(...).
    for (paren, _) in content.match_indices('(') {
        let id_start = content[..paren].rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).map(|i| i + 1).unwrap_or(0);
        let id = content[id_start..paren].to_ascii_lowercase();
        let pre = &content[..id_start];
        let is_env = id.contains("env") || ((id == "var" || id == "var_os") && pre.ends_with("env::")) || (id == "get" && pre.ends_with("environ."));
        if is_env {
            if let Some(l) = first_lit(&content[paren + 1..]) {
                push(&l);
            }
        }
    }
    v.sort();
    v
}

/// Env names no operator sets (tests) or the OS owns.
pub fn env_noise(n: &str) -> bool {
    const SYS: &[&str] = &["HOME", "PATH", "USER", "TMPDIR", "PWD", "SHELL", "TERM", "LANG", "CI", "TMP", "TEMP", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "HOSTNAME", "NODE_ENV", "DEBUG", "PORT", "HOST", "GOPATH", "GOROOT", "GOOS", "GOARCH"];
    SYS.contains(&n) || n.starts_with("TEST_") || n.contains("_TEST_") || n.ends_with("_TEST") || n.contains("E2E") || n.ends_with("_TEST_IMAGE")
}

/// Dotted leaf keys of a JSON document (`_comment` style keys skipped).
pub fn json_keys(doc: &serde_json::Value) -> Vec<String> {
    fn go(prefix: &str, v: &serde_json::Value, out: &mut Vec<String>) {
        if let serde_json::Value::Object(m) = v {
            for (k, x) in m {
                if k.starts_with('_') || k.starts_with('$') {
                    continue;
                }
                let p = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                match x {
                    serde_json::Value::Object(o) if !o.is_empty() => go(&p, x, out),
                    _ => out.push(p),
                }
            }
        }
    }
    let mut out = vec![];
    go("", doc, &mut out);
    out
}

/// npm scripts worth a skill (tests, lint, format, checks and hooks dropped).
pub fn npm_script_kept(k: &str) -> bool {
    !["test", "lint", "format", "check", "pre", "post", "prepare", "typecheck", "type-check", "fmt"].iter().any(|p| k.starts_with(p))
}

/// Makefile / justfile targets.
pub fn make_targets(text: &str) -> Vec<String> {
    let mut v = vec![];
    for l in text.lines() {
        if l.starts_with([' ', '\t', '#', '.']) {
            continue;
        }
        let Some((t, rest)) = l.split_once(':') else { continue };
        if rest.starts_with('=') || t.contains('=') || t.contains('$') || t.contains('%') {
            continue;
        }
        for name in t.split_whitespace() {
            if name_ok(name) && !v.iter().any(|x: &String| x == name) {
                v.push(name.to_string());
            }
        }
    }
    v
}

/// Never executed by a probe, whatever they hold (spec: dangerous scripts).
pub fn never_run(name: &str) -> bool {
    let b = name.rsplit('/').next().unwrap_or(name).to_lowercase();
    ["install", "update", "uninstall", "reset-password", "reset_password", "rotate-secrets", "rotate_secrets", "start", "setup", "upgrade", "migrate", "clean", "destroy", "teardown", "bootstrap"].iter().any(|p| b.starts_with(p)) || b.contains("deploy") || b.contains("release") || b.contains("publish")
}

// ------------------------------------------------------------------ building items

#[derive(Default)]
pub struct Builder {
    pub items: Vec<ProbeItem>,
    pub candidates: Vec<ProbeItem>,
}

impl Builder {
    pub fn add(&mut self, kind: &str, id: &str, title: &str, probe: &str, src: &str, ex: &str) -> &mut ProbeItem {
        let key = format!("{kind}:{id}");
        let ev = Evidence { probe: probe.into(), src: src.into(), excerpt: excerpt(ex) };
        let i = match self.items.iter().position(|x| x.key() == key) {
            Some(i) => i,
            None => {
                self.items.push(ProbeItem { kind: kind.into(), id: id.into(), title: title.into(), group: group_of(kind, id), strength: STRONG.into(), evidence: vec![], public: false, stale: false });
                self.items.len() - 1
            }
        };
        let it = &mut self.items[i];
        if it.title.is_empty() && !title.is_empty() {
            it.title = title.into();
        }
        if !it.evidence.iter().any(|e| e.probe == ev.probe && e.src == ev.src) && it.evidence.len() < 8 {
            it.evidence.push(ev);
        }
        it
    }

    /// Weak evidence: corroborates a strong item, or becomes a candidate.
    pub fn weak(&mut self, kind: &str, id: &str, probe: &str, src: &str, ex: &str) {
        let key = format!("{kind}:{id}");
        let ev = Evidence { probe: probe.into(), src: src.into(), excerpt: excerpt(ex) };
        if let Some(it) = self.items.iter_mut().find(|x| x.key() == key) {
            if !it.evidence.iter().any(|e| e.probe == probe) && it.evidence.len() < 8 {
                it.evidence.push(ev);
            }
            return;
        }
        match self.candidates.iter_mut().find(|x| x.key() == key) {
            Some(c) => {
                if c.evidence.len() < 4 && !c.evidence.iter().any(|e| e.src == ev.src) {
                    c.evidence.push(ev);
                }
            }
            None => self.candidates.push(ProbeItem { kind: kind.into(), id: id.into(), title: String::new(), group: group_of(kind, id), strength: WEAK.into(), evidence: vec![ev], public: false, stale: false }),
        }
    }
}

/// Entry points and owners found in the static gather.
#[derive(Debug, Default, Clone)]
pub struct Entries {
    /// Go main package dir -> bin name.
    pub go_mains: BTreeMap<String, String>,
    /// package dir -> its bin names (package.json `bin`).
    pub npm_bins: BTreeMap<String, Vec<String>>,
    /// Shell / Python scripts: path -> (handles help, usage, argparse, main).
    pub scripts: BTreeMap<String, (bool, bool, bool, bool)>,
    pub bins: Vec<String>,
}

fn dir_of(p: &str) -> String {
    match p.rfind('/') {
        Some(i) => p[..i].to_string(),
        None => ".".into(),
    }
}

fn base(p: &str) -> String {
    p.rsplit('/').next().unwrap_or(p).to_string()
}

impl Entries {
    /// The Go bin a file's flags belong to.
    pub fn go_owner(&self, file: &str) -> Option<String> {
        let d = dir_of(file);
        if let Some(b) = self.go_mains.get(&d) {
            return Some(b.clone());
        }
        if self.go_mains.len() == 1 {
            return self.go_mains.values().next().cloned();
        }
        None
    }
    pub fn npm_owner(&self, file: &str) -> Option<String> {
        let mut d = dir_of(file);
        loop {
            if let Some(b) = self.npm_bins.get(&d).and_then(|v| v.first()) {
                return Some(b.clone());
            }
            if d == "." || d.is_empty() {
                return None;
            }
            d = dir_of(&d);
        }
    }
}

/// Static probes P1-P6, P8, P9 from the gather; `help` is the help scan
/// (`@@BIN` sections) for Go-aware flag evidence.
pub fn build_static(g: &Gather, help: &str) -> (Builder, Entries, BTreeMap<String, ProbeStat>) {
    let mut b = Builder::default();
    let mut e = Entries::default();
    let mut stats: BTreeMap<String, ProbeStat> = BTreeMap::new();
    let sec = |n: &str| -> Vec<String> { g.sections.get(n).cloned().unwrap_or_default() };
    let file = |p: &str| -> Option<&String> { g.files.iter().find(|(x, _)| x == p).map(|(_, t)| t) };
    let count = |b: &Builder| b.items.len();

    // ---- P2 entry points
    let n0 = count(&b);
    let module_name = file("go.mod").and_then(|t| t.lines().find_map(|l| l.strip_prefix("module ")).map(|m| base(m.trim()))).unwrap_or_default();
    for d in sec("mains") {
        let d = rel(&d);
        let d = if d.is_empty() { ".".to_string() } else { d };
        let name = if d == "." { module_name.clone() } else { base(&d) };
        if name_ok(&name) {
            e.go_mains.insert(d.clone(), name.clone());
            b.add("bin", &name, "Go main package", "P2", format!("{}/main.go", if d == "." { "" } else { &d }).trim_start_matches('/'), "func main()");
        }
    }
    for (p, t) in &g.files {
        let pdir = dir_of(p);
        match base(p).as_str() {
            "package.json" => {
                let Ok(j) = serde_json::from_str::<serde_json::Value>(t) else { continue };
                let mut bins = vec![];
                match &j["bin"] {
                    serde_json::Value::String(_) => bins.push(base(j["name"].as_str().unwrap_or(""))),
                    serde_json::Value::Object(m) => bins.extend(m.keys().cloned()),
                    _ => {}
                }
                bins.retain(|x| name_ok(x));
                for x in &bins {
                    b.add("bin", x, "package.json bin", "P2", p, &format!("\"bin\": {x}"));
                }
                if !bins.is_empty() {
                    e.npm_bins.insert(pdir.clone(), bins);
                }
                if let Some(m) = j["scripts"].as_object() {
                    for (k, v) in m {
                        if npm_script_kept(k) && name_ok(k.split(':').next().unwrap_or(k)) {
                            let id = format!("npm run {k}@{pdir}");
                            b.add("script", &id, v.as_str().unwrap_or(""), "P3", p, &format!("\"{k}\": {}", v.as_str().unwrap_or("")));
                        }
                    }
                }
            }
            "pyproject.toml" => {
                if let Ok(v) = t.parse::<toml::Table>() {
                    if let Some(s) = v.get("project").and_then(|p| p.get("scripts")).and_then(|s| s.as_table()) {
                        for k in s.keys().filter(|k| name_ok(k)) {
                            b.add("bin", k, "pyproject script", "P2", p, &format!("{k} = {}", s[k]));
                        }
                    }
                }
            }
            "Cargo.toml" => {
                if let Ok(v) = t.parse::<toml::Table>() {
                    if let Some(bs) = v.get("bin").and_then(|x| x.as_array()) {
                        for x in bs {
                            if let Some(n) = x.get("name").and_then(|n| n.as_str()).filter(|n| name_ok(n)) {
                                b.add("bin", n, "Cargo [[bin]]", "P2", p, &format!("[[bin]] name = \"{n}\""));
                            }
                        }
                    }
                    let main_rs = format!("{}src/main.rs", if pdir == "." { String::new() } else { format!("{pdir}/") });
                    if sec("rsmains").iter().any(|m| rel(m) == main_rs) {
                        if let Some(n) = v.get("package").and_then(|x| x.get("name")).and_then(|n| n.as_str()).filter(|n| name_ok(n)) {
                            b.add("bin", n, "Cargo package with src/main.rs", "P2", &main_rs, "fn main()");
                        }
                    }
                }
            }
            "Makefile" | "justfile" | "Justfile" => {
                for tg in make_targets(t) {
                    let id = if pdir == "." { format!("make {tg}") } else { format!("make {tg}@{pdir}") };
                    b.add("script", &id, "", "P3", p, &format!("{tg}:"));
                }
            }
            "manifest.json" if t.contains("\"manifest_version\"") => {
                b.add("ui", &format!("ui:extension:{pdir}"), "browser extension", "P6", p, "manifest_version");
            }
            _ => {}
        }
    }
    e.bins = b.items.iter().filter(|i| i.kind == "bin").map(|i| i.id.clone()).collect();

    // ---- P2 arguments (static)
    for l in sec("goflag") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        let (Some(owner), Some(f)) = (e.go_owner(&p), go_flag_name(&c)) else { continue };
        b.add("flag", &format!("{owner} -{f}"), "", "P2", &format!("{p}:{n}"), &c);
    }
    for l in sec("gocobra") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        let Some(owner) = e.go_owner(&p) else { continue };
        if let Some(u) = literals(&c).into_iter().next() {
            let cmd = u.split_whitespace().next().unwrap_or("").to_string();
            if name_ok(&cmd) && cmd != owner {
                b.add("command", &format!("{owner} {cmd}"), "", "P2", &format!("{p}:{n}"), &c);
            }
        }
    }
    {
        // switch os.Args[1] { case "list": … } in a main package.
        let mut cur: Option<String> = None;
        for l in sec("gosub") {
            let Some((p, n, m, c)) = grep_line(&l) else {
                cur = None;
                continue;
            };
            if m {
                cur = e.go_mains.get(&dir_of(&p)).cloned();
            }
            let Some(owner) = &cur else { continue };
            let t = c.trim();
            if let Some(r) = t.strip_prefix("case ") {
                for lit in literals(r) {
                    if name_ok(&lit) && !lit.starts_with('-') {
                        b.add("command", &format!("{owner} {lit}"), "", "P2", &format!("{p}:{n}"), t);
                    }
                }
            }
        }
    }
    for l in sec("pyarg") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        if c.contains("add_parser(") {
            if let Some(sub) = literals(&c[c.find("add_parser(").unwrap_or(0)..]).into_iter().next().filter(|s| name_ok(s)) {
                b.add("command", &format!("{p} {sub}"), "", "P2", &format!("{p}:{n}"), &c);
            }
            continue;
        }
        for f in py_flags(&c) {
            b.add("flag", &format!("{p} {f}"), "", "P2", &format!("{p}:{n}"), &c);
        }
    }
    {
        let lines: Vec<String> = sec("rsarg");
        // Owner: the crate's bin when there is exactly one.
        let rs_bins: Vec<String> = b.items.iter().filter(|i| i.kind == "bin" && i.evidence.iter().any(|ev| ev.src.ends_with(".rs") || ev.src.ends_with("Cargo.toml"))).map(|i| i.id.clone()).collect();
        for (i, l) in lines.iter().enumerate() {
            let Some((p, n, true, c)) = grep_line(l) else { continue };
            let next: Vec<String> = lines[i + 1..].iter().take(2).filter_map(|x| grep_line(x)).filter(|x| x.0 == p && !x.2).map(|x| x.3).collect();
            let next_ref: Vec<&str> = next.iter().map(String::as_str).collect();
            let Some(owner) = (if rs_bins.len() == 1 { Some(rs_bins[0].clone()) } else { None }) else { continue };
            if let Some(f) = rust_long(&c, &next_ref) {
                b.add("flag", &format!("{owner} {f}"), "", "P2", &format!("{p}:{n}"), &c);
            }
        }
    }
    for l in sec("jsarg") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        let Some(owner) = e.npm_owner(&p) else { continue };
        if let Some(f) = js_option_flag(&c) {
            b.add("flag", &format!("{owner} {f}"), "", "P2", &format!("{p}:{n}"), &c);
        } else if let Some(cmd) = js_command(&c) {
            b.add("command", &format!("{owner} {cmd}"), "", "P2", &format!("{p}:{n}"), &c);
        }
    }
    // Go-aware help: every `@@BIN` section of the help scan whose bin is a
    // probe bin (the legacy parser keeps only `--long` rows).
    for (bin, h) in help_sections(help) {
        if !e.bins.contains(&bin) {
            continue;
        }
        for f in help_flags(&h) {
            let id = format!("{bin} {f}");
            let alt = format!("{bin} {}", if f.starts_with("--") { f[1..].to_string() } else { format!("-{f}") });
            let id = if b.items.iter().any(|i| i.kind == "flag" && i.id == alt) { alt } else { id };
            b.add("flag", &id, "", "P2", &format!("help:{bin}"), h.lines().find(|l| l.contains(f.as_str())).unwrap_or(""));
        }
    }
    stats.insert("P2".into(), ProbeStat { ok: true, items: count(&b) - n0, ..Default::default() });

    // ---- P3 scripts
    let n0 = count(&b);
    for l in sec("scripts") {
        let parts: Vec<&str> = l.split('|').collect();
        if parts.len() != 5 {
            continue;
        }
        let p = rel(parts[0]);
        let f = |i: usize| parts[i] == "1";
        let is_py = p.ends_with(".py");
        if is_py && !f(3) {
            continue;
        }
        e.scripts.insert(p.clone(), (f(1), f(2), f(3), f(4)));
        let what = if is_py { "Python script (argparse/click)" } else if p.ends_with(".bat") { "batch script" } else { "shell script" };
        b.add("script", &p, what, "P3", &p, if f(2) { "usage block" } else { what });
    }
    for l in sec("shcase") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        if !e.scripts.contains_key(&p) {
            continue;
        }
        for f in sh_case_flags(&c) {
            b.add("flag", &format!("{p} {f}"), "", "P3", &format!("{p}:{n}"), &c);
        }
    }
    stats.insert("P3".into(), ProbeStat { ok: true, items: count(&b) - n0, ..Default::default() });

    // ---- P1 routes
    let n0 = count(&b);
    for l in sec("route") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        let public = { let low = c.to_lowercase(); low.contains("public") || low.contains("allowanonymous") || low.contains("noauth") || low.contains("no_auth") };
        for (m, path) in routes_in(&c) {
            let id = endpoint_id(&m, &path);
            let it = b.add("endpoint", &id, "", "P1", &format!("{p}:{n}"), &c);
            it.public |= public;
        }
    }
    for l in sec("nextroute") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        let Some(route) = next_route(&p) else { continue };
        for m in METHODS {
            if c.contains(&format!("function {m}")) || c.contains(&format!("const {m}")) {
                b.add("endpoint", &endpoint_id(m, &route), "", "P1", &format!("{p}:{n}"), &c);
            }
        }
    }
    stats.insert("P1".into(), ProbeStat { ok: true, items: count(&b) - n0, ..Default::default() });

    // ---- P4 config / env
    let n0 = count(&b);
    for l in sec("env") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        for name in env_names(&c) {
            if !env_noise(&name) {
                b.add("config", &format!("env:{name}"), "", "P4", &format!("{p}:{n}"), &c);
            }
        }
    }
    let mut cfg_keys: Vec<String> = vec![];
    for (p, t) in &g.files {
        let bn = base(p);
        if bn.ends_with(".example.json") || bn == "config.schema.json" || (bn.starts_with("config.example.") && bn.ends_with(".json")) {
            if let Ok(j) = serde_json::from_str::<serde_json::Value>(t) {
                let schema = bn == "config.schema.json";
                let keys = if schema { j.get("properties").map(|x| json_keys(&schema_props(x))).unwrap_or_default() } else { json_keys(&j) };
                for k in keys {
                    cfg_keys.push(k.clone());
                    b.add("config", &format!("config:{k}"), "", "P4", p, &k);
                }
            }
        }
    }
    for l in sec("cfgtag") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        let Some(at) = c.find("json:\"") else { continue };
        let tag: String = c[at + 6..].chars().take_while(|x| x.is_ascii_alphanumeric() || *x == '_').collect();
        if tag.is_empty() || tag == "-" {
            continue;
        }
        // A tag that is the last segment of an example key joins that key.
        let id = cfg_keys.iter().find(|k| k.rsplit('.').next() == Some(tag.as_str()) || k.as_str() == tag).cloned().unwrap_or(tag.clone());
        if cfg_keys.iter().any(|k| k.starts_with(&format!("{tag}."))) {
            continue; // a struct holder (`database`), its leaves are the items
        }
        b.add("config", &format!("config:{id}"), "", "P4", &format!("{p}:{n}"), &c);
    }
    stats.insert("P4".into(), ProbeStat { ok: true, items: count(&b) - n0, ..Default::default() });

    // ---- P5 MCP tools (static)
    let n0 = count(&b);
    {
        let lines = sec("mcp");
        for (i, l) in lines.iter().enumerate() {
            let Some((p, n, true, c)) = grep_line(l) else { continue };
            let owner = e.go_mains.get(&dir_of(&p)).cloned().or_else(|| e.npm_owner(&p)).unwrap_or_else(|| dir_of(&p));
            let t = c.trim();
            let tt = t.trim_start_matches(['{', ' ', '\t']);
            let name = if t.starts_with('@') {
                lines[i + 1..].iter().take(2).filter_map(|x| grep_line(x)).find_map(|x| x.3.trim().strip_prefix("def ").or(x.3.trim().strip_prefix("async def ")).map(|d| d.split('(').next().unwrap_or("").to_string()))
            } else if tt.starts_with("Name:") {
                // Only a tool table's name, not a field of its input schema.
                let near: String = lines[i.saturating_sub(2)..(i + 3).min(lines.len())].iter().filter_map(|x| grep_line(x)).map(|x| x.3).collect::<Vec<_>>().join(" ");
                if near.contains("Description") || near.contains("InputSchema") || near.contains("Handler") {
                    literals(tt).into_iter().next()
                } else {
                    None
                }
            } else {
                literals(&t[t.find('(').unwrap_or(0)..]).into_iter().next()
            };
            if let Some(nm) = name.filter(|x| name_ok(x) && x.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')) {
                b.add("mcp-tool", &format!("{owner} {nm}"), "", "P5", &format!("{p}:{n}"), t);
            }
        }
    }
    stats.insert("P5".into(), ProbeStat { ok: true, items: count(&b) - n0, ..Default::default() });

    // ---- P6 UI routes
    let n0 = count(&b);
    for p in sec("ui") {
        let p = rel(&p);
        if let Some(r) = next_route(&p) {
            b.add("ui", &format!("ui:{r}"), "", "P6", &p, "page");
        }
    }
    for l in sec("uiroute") {
        let Some((p, n, true, c)) = grep_line(&l) else { continue };
        if let Some(r) = literals(&c).into_iter().find(|x| x.starts_with('/')) {
            b.add("ui", &format!("ui:{}", canon_path(&r)), "", "P6", &format!("{p}:{n}"), &c);
        }
    }
    stats.insert("P6".into(), ProbeStat { ok: true, items: count(&b) - n0, ..Default::default() });

    // ---- P8 / P9 weak evidence
    let c0 = b.candidates.len();
    for l in sec("strings") {
        let Some((p, s)) = l.split_once('\u{1}') else { continue };
        let id = endpoint_id("GET", s);
        let any = b.items.iter().find(|i| i.kind == "endpoint" && i.id.split_once(' ').map(|x| x.1) == Some(canon_path(s).as_str())).map(|i| i.id.clone());
        b.weak("endpoint", &any.unwrap_or(id), "P8", &format!("strings:{}", rel(p)), s);
    }
    let p8 = b.candidates.len() - c0;
    let c0 = b.candidates.len();
    for l in sec("bundle") {
        let Some((p, n, _, c)) = grep_line(&l) else { continue };
        let lit = c.trim_matches(|x| x == '\'' || x == '"' || x == '`');
        if lit.contains('$') && !lit.contains("${") {
            continue;
        }
        let path = lit.replace("${", "{");
        let cp = canon_path(&path);
        if cp == "/api" {
            continue;
        }
        let any = b.items.iter().find(|i| i.kind == "endpoint" && i.id.split_once(' ').map(|x| x.1) == Some(cp.as_str())).map(|i| i.id.clone());
        b.weak("endpoint", &any.unwrap_or(format!("ANY {cp}")), "P9", &format!("{p}:{n}"), lit);
    }
    stats.insert("P8".into(), ProbeStat { ok: true, items: p8, note: "weak: candidates only".into(), ..Default::default() });
    stats.insert("P9".into(), ProbeStat { ok: true, items: b.candidates.len() - c0, note: "weak: corroborates or candidates".into(), ..Default::default() });
    (b, e, stats)
}

fn schema_props(props: &serde_json::Value) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(m) = props.as_object() {
        for (k, v) in m {
            out.insert(k.clone(), v.get("properties").map(schema_props).unwrap_or(serde_json::Value::Null));
        }
    }
    serde_json::Value::Object(out)
}

/// `@@BIN <bin>` sections of the help scan.
pub fn help_sections(help: &str) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = vec![];
    for l in help.lines() {
        if let Some(b) = l.strip_prefix("@@BIN ") {
            v.push((b.trim().to_string(), String::new()));
        } else if l.starts_with("@@GEAR ") {
            v.push((String::new(), String::new()));
        } else if let Some(last) = v.last_mut() {
            last.1.push_str(l);
            last.1.push('\n');
        }
    }
    v.retain(|(b, _)| !b.is_empty());
    v
}

// ------------------------------------------------------------------ P2c build + help crawl

/// Go main packages whose bin isn't on the box's PATH yet: build them into
/// /tmp/probe/bin (only when `go` is there; 300 s). Never writes /cartridge.
pub fn go_build_script(mains: &BTreeMap<String, String>) -> Option<String> {
    let pkgs: Vec<String> = mains.iter().filter(|(d, b)| name_ok(b) && (d.as_str() == "." || d.split('/').all(name_ok))).map(|(d, b)| format!("{b}={d}")).collect();
    if pkgs.is_empty() {
        return None;
    }
    Some(format!(
        "set +e; command -v go >/dev/null 2>&1 || {{ echo '@@NOGO'; exit 0; }}; mkdir -p {SCRATCH}/bin {SCRATCH}/go-build; cd /cartridge; for x in {}; do b=${{x%%=*}}; d=${{x#*=}}; command -v \"$b\" >/dev/null 2>&1 && continue; GOCACHE={SCRATCH}/go-build GOFLAGS=-buildvcs=false CGO_ENABLED=0 timeout 300 go build -o {SCRATCH}/bin/$b ./$d >/dev/null 2>&1 && echo \"@@BUILT $b\" || echo \"@@BUILDFAIL $b\"; done; true",
        pkgs.join(" ")
    ))
}

/// Help crawl for bins built into /tmp/probe/bin (`-h`) and scripts that
/// visibly handle help (`--help`). Never a deny-listed name; stdin closed,
/// 8 s each, an empty HOME.
pub fn help_script(built: &[String], scripts: &[String]) -> String {
    let mut s = format!("set +e; mkdir -p {SCRATCH}/home; cd {SCRATCH}/home; ");
    for b in built.iter().filter(|b| name_ok(b) && !never_run(b)) {
        s.push_str(&format!("echo '@@HELP {b}'; HOME={SCRATCH}/home timeout 8 {SCRATCH}/bin/{b} -h </dev/null 2>&1 | head -200; "));
    }
    for p in scripts.iter().filter(|p| !never_run(p) && p.split('/').all(name_ok) && !p.contains("..")) {
        let run = if p.ends_with(".py") { format!("python3 /cartridge/{p}") } else { format!("bash /cartridge/{p}") };
        s.push_str(&format!("echo '@@HELP {p}'; HOME={SCRATCH}/home timeout 8 {run} --help </dev/null 2>&1 | head -120; "));
    }
    s.push_str("true");
    s
}

/// Scripts a probe may run with `--help`: they handle help themselves (or
/// use argparse/click) and are not on the deny list.
pub fn helpable_scripts(e: &Entries) -> Vec<String> {
    e.scripts.iter().filter(|(p, (h, _, a, _))| (*h || (*a && p.ends_with(".py"))) && !p.ends_with(".bat") && !never_run(p)).map(|(p, _)| p.clone()).collect()
}

pub fn parse_sections_at(out: &str, tag: &str) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = vec![];
    for l in out.lines() {
        if let Some(k) = l.strip_prefix(tag) {
            v.push((k.trim().to_string(), String::new()));
        } else if let Some(last) = v.last_mut() {
            last.1.push_str(l);
            last.1.push('\n');
        }
    }
    v
}

pub fn add_help(b: &mut Builder, helps: &[(String, String)]) -> usize {
    let n0 = b.items.len();
    for (owner, h) in helps {
        for f in help_flags(h) {
            let alt = format!("{owner} {}", if f.starts_with("--") { f[1..].to_string() } else { format!("-{f}") });
            let id = if b.items.iter().any(|i| i.kind == "flag" && i.id == alt) { alt } else { format!("{owner} {f}") };
            b.add("flag", &id, "", "P2", &format!("help:{owner}"), h.lines().find(|l| l.contains(f.as_str())).unwrap_or(""));
        }
    }
    b.items.len() - n0
}

// ------------------------------------------------------------------ P7 run-and-observe

const ADDR_FLAGS: &[&str] = &["addr", "listen", "bind", "http", "http-addr", "listen-addr", "address", "http-listen"];
const PORT_FLAGS: &[&str] = &["port", "http-port"];
const DATA_FLAGS: &[&str] = &["data", "data-dir", "datadir", "state-dir", "db-path", "workdir"];

/// A server entry point: a bin with a listen-address (or port) flag. The
/// args bind it to 127.0.0.1 and point its data at /tmp/probe.
pub fn server_args(bin: &str, flags: &[String], port: u16) -> Option<Vec<String>> {
    if never_run(bin) {
        return None;
    }
    let pick = |names: &[&str]| flags.iter().find(|f| names.contains(&flag_name(f))).cloned();
    let mut a = vec![];
    if let Some(f) = pick(ADDR_FLAGS) {
        a.push(f);
        a.push(format!("127.0.0.1:{port}"));
    } else {
        a.push(pick(PORT_FLAGS)?);
        a.push(port.to_string());
    }
    if let Some(f) = pick(DATA_FLAGS) {
        a.push(f);
        a.push(format!("{SCRATCH}/data/{bin}"));
    }
    Some(a)
}

fn url_path_ok(p: &str) -> bool {
    p.starts_with('/') && !p.contains("{}") && p.chars().all(|c| c.is_ascii_alphanumeric() || "/_.-".contains(c))
}

/// Start one server on 127.0.0.1 (a copy of the binary under /tmp/probe, so
/// nothing lands next to the cartridge's binary), wait for it to answer,
/// GET the public routes only, stop it. 25 s for the run.
pub fn observe_script(bin: &str, args: &[String], port: u16, get_paths: &[String]) -> String {
    let argv: Vec<String> = args.iter().filter(|a| a.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:/=".contains(c))).cloned().collect();
    let paths: Vec<&String> = get_paths.iter().filter(|p| url_path_ok(p)).take(40).collect();
    let mut s = format!(
        "set +e; S={SCRATCH}; B=$(command -v {bin} 2>/dev/null || ls $S/bin/{bin} 2>/dev/null); [ -n \"$B\" ] || {{ echo '@@OBSFAIL {bin} not found'; exit 0; }}; \
mkdir -p $S/srv/{bin} $S/data/{bin} $S/home; cp \"$B\" $S/srv/{bin}/{bin}; cd $S/srv/{bin}; \
get() {{ if command -v curl >/dev/null 2>&1; then curl -s -o /dev/null -m 3 -w '%{{http_code}}' \"http://127.0.0.1:{port}$1\" 2>/dev/null; elif command -v wget >/dev/null 2>&1; then wget -q -S -O /dev/null -T 3 \"http://127.0.0.1:{port}$1\" 2>&1 | awk '/HTTP\\//{{c=$2}} END{{print c+0}}'; else echo 0; fi; }}; \
HOME=$S/home timeout 25 ./{bin} {} </dev/null > log 2>&1 & pid=$!; up=0; \
for i in $(seq 1 40); do kill -0 $pid 2>/dev/null || break; c=$(get /); case \"$c\" in 000|0|'') sleep 0.5;; *) up=1; break;; esac; done; \
if [ $up = 1 ]; then echo '@@OBSUP {bin}'; ",
        argv.join(" ")
    );
    for p in paths {
        s.push_str(&format!("echo \"@@OBS GET {p} $(get {p})\"; "));
    }
    s.push_str(&format!("else echo '@@OBSFAIL {bin}'; tail -n 4 log | cut -c1-200; fi; kill $pid 2>/dev/null; sleep 0.3; kill -9 $pid 2>/dev/null; rm -rf $S/srv/{bin}/{bin}; true"));
    s
}

/// What an observe run saw: (up, [(method path, code)], failure tail).
pub fn parse_observe(out: &str) -> (bool, Vec<(String, String)>, String) {
    let up = out.lines().any(|l| l.starts_with("@@OBSUP "));
    let mut seen = vec![];
    let mut fail = String::new();
    let mut in_fail = false;
    for l in out.lines() {
        if let Some(r) = l.strip_prefix("@@OBS GET ") {
            if let Some((p, c)) = r.rsplit_once(' ') {
                seen.push((format!("GET {p}"), c.trim().to_string()));
            }
        } else if l.starts_with("@@OBSFAIL") {
            in_fail = true;
            fail = l.trim_start_matches("@@OBSFAIL").trim().to_string();
        } else if in_fail {
            if !fail.is_empty() {
                fail.push_str(" / ");
            }
            fail.push_str(l.trim());
        }
    }
    (up, seen, fail)
}

/// Why a start failed, in words (PostgreSQL, a missing key, a port).
pub fn start_hint(tail: &str) -> String {
    let l = tail.to_lowercase();
    if l.contains("postgres") || l.contains("pgx") || l.contains("5432") || l.contains("5433") {
        format!("start failed: needs PostgreSQL ({})", excerpt(tail))
    } else if l.contains("redis") {
        format!("start failed: needs Redis ({})", excerpt(tail))
    } else if l.contains("address already in use") {
        "start failed: port in use".into()
    } else {
        format!("start failed: {}", excerpt(tail))
    }
}

/// MCP stdio: `initialize` then `tools/list`, 25 s.
pub fn mcp_observe_script(bin: &str) -> String {
    format!(
        "set +e; S={SCRATCH}; B=$(command -v {bin} 2>/dev/null || ls $S/bin/{bin} 2>/dev/null); [ -n \"$B\" ] || exit 0; mkdir -p $S/home; cd $S/home; \
printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{{}},\"clientInfo\":{{\"name\":\"skillbridge-probe\",\"version\":\"1\"}}}}}}' '{{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}' '{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}}' | HOME=$S/home timeout 25 \"$B\" 2>/dev/null | head -c 60000; true"
    )
}

/// Tool names a `tools/list` reply holds.
pub fn parse_tools_list(out: &str) -> Vec<String> {
    let mut v = vec![];
    for l in out.lines() {
        let Ok(j) = serde_json::from_str::<serde_json::Value>(l.trim()) else { continue };
        if let Some(ts) = j.get("result").and_then(|r| r.get("tools")).and_then(|t| t.as_array()) {
            for t in ts {
                if let Some(n) = t.get("name").and_then(|n| n.as_str()) {
                    v.push(n.to_string());
                }
            }
        }
    }
    v
}

// ------------------------------------------------------------------ re-probe

/// A later probe: new items join (open, 0 tries); items it no longer sees
/// stay, flagged stale; evidence merges.
pub fn merge_reprobe(old: &mut ProbeBlock, new: ProbeBlock) -> (usize, usize) {
    let new_keys: BTreeSet<String> = new.items.iter().map(|i| i.key()).collect();
    let mut stale = 0;
    for it in old.items.iter_mut() {
        it.stale = !new_keys.contains(&it.key());
        stale += it.stale as usize;
    }
    let mut added = 0;
    for it in new.items {
        match old.items.iter_mut().find(|x| x.key() == it.key()) {
            Some(o) => {
                for e in it.evidence {
                    if !o.evidence.iter().any(|x| x.probe == e.probe && x.src == e.src) && o.evidence.len() < 8 {
                        o.evidence.push(e);
                    }
                }
                o.public |= it.public;
            }
            None => {
                old.items.push(it);
                added += 1;
            }
        }
    }
    for c in new.candidates {
        if !old.candidates.iter().any(|x| x.key() == c.key()) && !old.items.iter().any(|x| x.key() == c.key()) {
            old.candidates.push(c);
        }
    }
    old.ran_ms = new.ran_ms;
    old.probes = new.probes;
    (added, stale)
}

/// A readable probe report (`<slug>.probe.md`).
pub fn report_md(slug: &str, p: &ProbeBlock, legacy_total: usize) -> String {
    let mut by: BTreeMap<&str, usize> = BTreeMap::new();
    for i in &p.items {
        *by.entry(i.kind.as_str()).or_default() += 1;
    }
    let mut m = format!(
        "# Probe: {slug}\n\nBox image `{}`. {} strong probe item(s) over {} help-scan item(s); {} weak candidate(s), not scored. {} stale.\n\n| probe | ok | items | ms | note |\n|---|---|---|---|---|\n",
        p.box_image,
        p.items.len(),
        legacy_total,
        p.candidates.len(),
        p.items.iter().filter(|i| i.stale).count()
    );
    for (k, s) in &p.probes {
        m.push_str(&format!("| {k} | {} | {} | {} | {} |\n", s.ok, s.items, s.ms, s.note.replace('|', "/")));
    }
    m.push_str("\n| kind | items |\n|---|---|\n");
    for (k, n) in &by {
        m.push_str(&format!("| {k} | {n} |\n"));
    }
    m.push_str("\n## Items\n\n| kind | id | evidence |\n|---|---|---|\n");
    for i in &p.items {
        let ev: Vec<String> = i.evidence.iter().take(3).map(|e| format!("{} {}", e.probe, e.src)).collect();
        m.push_str(&format!("| {} | `{}`{} | {} |\n", i.kind, i.id.replace('|', "/"), if i.stale { " (stale)" } else { "" }, ev.join("; ").replace('|', "/")));
    }
    m.push_str(&format!("\n## Candidates (weak, not scored: {})\n\n| kind | id | evidence |\n|---|---|---|\n", p.candidates.len()));
    for i in p.candidates.iter().take(500) {
        let ev: Vec<String> = i.evidence.iter().take(2).map(|e| format!("{} {}", e.probe, e.src)).collect();
        m.push_str(&format!("| {} | `{}` | {} |\n", i.kind, i.id.replace('|', "/"), ev.join("; ").replace('|', "/")));
    }
    m
}

// ------------------------------------------------------------------ sha256 (no new crate)

pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

// ------------------------------------------------------------------ scripts byproduct (verify run only)

/// `2026-12-14T17:43:00Z` from unix ms (UTC; no clock crate).
pub fn iso_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = (secs / 86400, secs % 86400);
    // civil from days (Howard Hinnant)
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

pub const BYPRODUCT_TAG: &str = "# SkillBridge proven script: ";

/// The byproduct's file name for a skill (`run`/`verify` get `-proven`),
/// by run.sh's shebang. None: an interpreter the header can't comment in.
pub fn byproduct_name(skill: &str, run_sh: &str) -> Option<String> {
    let first = run_sh.lines().next().unwrap_or("");
    let ext = if !first.starts_with("#!") || first.contains("bash") || first.ends_with("/sh") || first.contains("/sh ") || first.contains(" sh") {
        "sh"
    } else if first.contains("python") {
        "py"
    } else {
        return None;
    };
    let stem = if skill == "run" || skill == "verify" { format!("{skill}-proven") } else { skill.to_string() };
    Some(format!("{stem}.{ext}"))
}

/// The byproduct body: run.sh's shebang (if any), the header, then the rest
/// of run.sh byte for byte. Removing the header lines gives run.sh back.
pub fn byproduct(skill: &str, slug: &str, run_sh: &str, verify_log: &str, proved: &str) -> String {
    let header = format!(
        "{BYPRODUCT_TAG}{skill} ({slug}) · proved {proved} · verify.log sha256 {} · run.sh sha256 {}\n# generated by the verify run, do not edit; runs inside a SkillBridge box (/cartridge, $OUT_DIR)\n",
        sha256_hex(verify_log.as_bytes()),
        sha256_hex(run_sh.as_bytes())
    );
    if run_sh.starts_with("#!") {
        let cut = run_sh.find('\n').map(|i| i + 1).unwrap_or(run_sh.len());
        format!("{}{}{}", &run_sh[..cut], if run_sh[..cut].ends_with('\n') { "" } else { "\n" }, header) + &run_sh[cut..]
    } else {
        header + run_sh
    }
}

/// run.sh as it was frozen in a byproduct (header lines removed).
pub fn byproduct_body(content: &str) -> Option<String> {
    let mut out = String::new();
    let mut lines = content.split_inclusive('\n');
    let mut header = 0;
    let first = lines.next()?;
    if first.starts_with(BYPRODUCT_TAG) {
        header += 1;
    } else {
        out.push_str(first);
    }
    for l in lines {
        if header == 0 && l.starts_with(BYPRODUCT_TAG) {
            header = 1;
            continue;
        }
        if header == 1 && l.starts_with("# generated by the verify run, do not edit") {
            header = 2;
            continue;
        }
        out.push_str(l);
    }
    (header == 2).then_some(out)
}

/// A byproduct is valid when its header names the sha of its own body.
pub fn byproduct_valid(content: &str) -> bool {
    let Some(body) = byproduct_body(content) else { return false };
    content.lines().any(|l| l.starts_with(BYPRODUCT_TAG) && l.contains(&format!("run.sh sha256 {}", sha256_hex(body.as_bytes()))))
}

/// Why a frozen script must be withheld (never redacted-and-written).
pub fn withhold_reason(run_sh: &str, keys: &[String]) -> Option<String> {
    if let Some(r) = secret_hit(run_sh, keys) {
        return Some(r.to_string());
    }
    host_path_hit(run_sh).map(|p| format!("host path {p}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gl(p: &str, n: usize, c: &str) -> String {
        format!("./{p}\u{1}{n}:{c}")
    }

    #[test]
    fn sha256_known_values() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(sha256_hex(&[b'a'; 1000]), "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3");
    }

    #[test]
    fn go_flags_from_source_and_help() {
        assert_eq!(go_flag_name(r#"	addr    = flag.String("addr", "127.0.0.1:8787", "HTTP listen address")"#).as_deref(), Some("addr"));
        assert_eq!(go_flag_name(r#"fs.BoolVar(&dry, "dry-run", false, "x")"#).as_deref(), Some("dry-run"));
        assert_eq!(go_flag_name(r#"cmd.Flags().StringP("output", "o", "", "out")"#).as_deref(), Some("output"));
        assert_eq!(go_flag_name(r#"b.String("hello")"#), None);
        assert_eq!(go_flag_name(r#"// flag.String("x", "", "")"#), None);
        let h = "Usage of srv:\n  -addr string\n    \tHTTP listen address (default \"127.0.0.1:8787\")\n  -data string\n    \tdata dir\n  -v\tverbose\n  -h  help\n  -sT  TCP connect scan\n      --max-rate <n>  rate\nnot -a flag\n";
        assert_eq!(help_flags(h), vec!["-addr", "-data", "-v", "-sT", "--max-rate"]);
    }

    #[test]
    fn argparse_clap_commander_cobra_and_shell() {
        assert_eq!(py_flags(r#"p.add_argument("-m", "--model", default="x", help="Model to use")"#), vec!["-m", "--model"]);
        assert_eq!(py_flags(r#"@click.option('--out', '-o')"#), vec!["--out", "-o"]);
        assert_eq!(rust_long("#[arg(short, long)]", &["    /// doc", "    pub max_rate: u32,"]).as_deref(), Some("--max-rate"));
        assert_eq!(rust_long(r#"#[arg(long = "out-dir")]"#, &[]).as_deref(), Some("--out-dir"));
        assert_eq!(rust_long(r#"Arg::new("x").long("verbose")"#, &[]).as_deref(), Some("--verbose"));
        assert_eq!(js_option_flag(r#"  .option('-o, --output <dir>', 'where')"#).as_deref(), Some("--output"));
        assert_eq!(js_command(r#"program.command('scan <file>')"#).as_deref(), Some("scan"));
        assert_eq!(sh_case_flags("    -n|--dry-run)"), vec!["-n", "--dry-run"]);
        assert_eq!(sh_case_flags("  --out=*)"), vec!["--out"]);
        assert!(sh_case_flags("  -h|--help)").is_empty());
        // cobra and Go subcommands through the builder
        let g = parse_gather(&format!(
            "@@S mains\n./cmd/tool\n./cmd/bridge\n@@S gocobra\n{}\n@@S gosub\n{}\n./cmd/bridge/main.go\u{1}13-\tcase \"list\":\n./cmd/bridge/main.go\u{1}15-\tcase \"call\", \"invoke\":\n",
            gl("cmd/tool/root.go", 9, r#"	Use:   "sync [dir]","#),
            gl("cmd/bridge/main.go", 12, "\tswitch os.Args[1] {")
        ));
        let (b, e, _) = build_static(&g, "");
        let ids: Vec<&str> = b.items.iter().map(|i| i.id.as_str()).collect();
        assert!(ids.contains(&"tool") && ids.contains(&"bridge"), "{ids:?}");
        assert!(ids.contains(&"tool sync") && ids.contains(&"bridge list") && ids.contains(&"bridge call") && ids.contains(&"bridge invoke"), "{ids:?}");
        assert_eq!(e.go_mains.len(), 2);
    }

    #[test]
    fn routes_by_framework_and_next_paths() {
        assert_eq!(routes_in(r#"	s.handle(mux, "POST /api/tasks/{id}/run", perm.Authenticated, s.x)"#), vec![("POST".to_string(), "/api/tasks/{id}/run".to_string())]);
        assert_eq!(routes_in(r#"r.GET("/v1/items/:id", h)"#), vec![("GET".to_string(), "/v1/items/:id".to_string())]);
        assert_eq!(routes_in(r#"app.delete('/users/:id', del)"#), vec![("DELETE".to_string(), "/users/:id".to_string())]);
        assert_eq!(routes_in(r#"@router.get("/health")"#), vec![("GET".to_string(), "/health".to_string())]);
        assert_eq!(routes_in(r#"@app.route("/x", methods=["POST", "PUT"])"#), vec![("POST".to_string(), "/x".to_string()), ("PUT".to_string(), "/x".to_string())]);
        assert_eq!(routes_in(r#"@app.route("/y")"#), vec![("GET".to_string(), "/y".to_string())]);
        assert_eq!(routes_in(r#".route("/api/a/{id}", get(show).delete(rm))"#), vec![("GET".to_string(), "/api/a/{id}".to_string()), ("DELETE".to_string(), "/api/a/{id}".to_string())]);
        assert_eq!(routes_in(r#"#[get("/hello/{name}")]"#), vec![("GET".to_string(), "/hello/{name}".to_string())]);
        assert_eq!(routes_in(r#"http.HandleFunc("/metrics", m)"#), vec![("ANY".to_string(), "/metrics".to_string())]);
        assert!(routes_in(r#"// mux.Handle("GET /old", x)"#).is_empty());
        assert_eq!(endpoint_id("get", "/api/tasks/{id}/"), "GET /api/tasks/{}");
        assert_eq!(endpoint_id("GET", "/u/:id/[slug]/<x>/{rest...}"), "GET /u/{}/{}/{}/{}");
        assert_eq!(endpoint_id("GET", "/{$}"), "GET /");
        assert_eq!(next_route("./web/src/app/(main)/function/tasks/[id]/page.tsx").as_deref(), Some("/function/tasks/{}"));
        assert_eq!(next_route("app/api/items/route.ts").as_deref(), Some("/api/items"));
        assert_eq!(group_of("endpoint", "GET /api/tasks/{}/run"), "/api/tasks");
        assert_eq!(group_of("config", "env:APP_PG_DSN"), "env:APP_PG_");
        assert_eq!(group_of("config", "env:DEBUGX"), "env:DEBUGX_");
        assert_eq!(group_of("ui", "ui:/function/tasks"), "ui:/function");
    }

    #[test]
    fn env_and_config_schema() {
        assert_eq!(env_names(r#"dsn := os.Getenv("APP_PG_DSN")"#), vec!["APP_PG_DSN"]);
        assert_eq!(env_names(r#"x = envBool("APP_SHARED", false)"#), vec!["APP_SHARED"]);
        assert_eq!(env_names(r#"os.environ.get('MODEL_KEY') or os.environ["OTHER"]"#), vec!["MODEL_KEY", "OTHER"]);
        assert_eq!(env_names("const u = process.env.NEXT_PUBLIC_API_URL"), vec!["NEXT_PUBLIC_API_URL"]);
        assert_eq!(env_names(r#"std::env::var("RUST_LOG")"#), vec!["RUST_LOG"]);
        assert!(env_noise("HOME") && env_noise("APP_TEST_DB") && env_noise("RUN_E2E_X") && !env_noise("APP_PG_DSN"));
        let j: serde_json::Value = serde_json::from_str(r#"{"_comment":"x","database":{"host":"h","port":1},"skill_dir":"s","task_user_agents":{}}"#).unwrap();
        assert_eq!(json_keys(&j), vec!["database.host", "database.port", "skill_dir", "task_user_agents"]);
        assert!(npm_script_kept("build:static") && !npm_script_kept("test:e2e") && !npm_script_kept("prepare"));
        assert_eq!(make_targets(".PHONY: all\nall: build\nbuild:\n\tgo build\nX = 1\n%.o: %.c\n"), vec!["all", "build"]);
    }

    fn sample_gather() -> Gather {
        let routes = [
            gl("server/server.go", 855, r#"	s.handle(mux, "GET /api/health", perm.Public, s.health)"#),
            gl("server/server.go", 863, r#"	s.handle(mux, "POST /api/tasks", perm.Authenticated, s.createTask)"#),
            gl("server/server.go", 864, r#"	s.handle(mux, "GET /api/tasks/{id}", perm.Authenticated, s.getTask)"#),
        ];
        let text = format!(
            "@@S mains\n./cmd/srv\n./cmd/srv-mcp\n@@S goflag\n{}\n{}\n@@S route\n{}\n@@S env\n{}\n{}\n@@S cfgtag\n{}\n{}\n@@S scripts\n./scripts/backup.sh|1|1|0|0\n./install.sh|1|1|0|0\n./scripts/bench.py|0|0|1|1\n./lib/util.py|0|0|0|0\n@@S shcase\n{}\n@@S ui\n./web/src/app/(main)/function/tasks/page.tsx\n@@S mcp\n{}\n{}\n@@S bundle\n./web/src/lib/api.ts\u{1}10:'/api/tasks/${{id}}'\n./web/src/lib/api.ts\u{1}11:'/api/debug'\n@@F ./web/package.json\n{{\"scripts\":{{\"dev\":\"next dev\",\"build:static\":\"x\",\"test\":\"vitest\",\"lint\":\"eslint\"}}}}\n@@F ./config.example.json\n{{\"_comment\":\"c\",\"database\":{{\"dsn\":\"\",\"port\":5433}},\"skill_dir\":\"\"}}\n",
            gl("cmd/srv/main.go", 113, r#"	addr = flag.String("addr", "127.0.0.1:8787", "HTTP listen address")"#),
            gl("cmd/srv/main.go", 114, r#"	dataDir = flag.String("data", "d", "data")"#),
            routes.join("\n"),
            gl("cmd/srv/main.go", 40, r#"os.Getenv("APP_PG_DSN")"#),
            gl("cmd/srv/main.go", 41, r#"os.Getenv("APP_TEST_ONLY")"#),
            gl("config/config.go", 22, r#"	DSN      string `json:"dsn"`"#),
            gl("config/config.go", 30, r#"	Database Database `json:"database"`"#),
            gl("scripts/backup.sh", 12, "  -o|--out)"),
            gl("cmd/srv-mcp/tools.go", 20, r#"	{Name: "srv_create_task","#),
            "./cmd/srv-mcp/tools.go\u{1}21-\t Description: \"Create a task\",",
        );
        parse_gather(&text)
    }

    #[test]
    fn build_static_items_with_evidence_and_weak_candidates() {
        let help = "@@BIN srv\nUsage of srv:\n  -addr string\n    \tlisten\n  -proxy string\n    \tproxy\n@@BIN other\n  -zz  x\n";
        let (b, e, stats) = build_static(&sample_gather(), help);
        let ids: Vec<String> = b.items.iter().map(|i| i.key()).collect();
        for want in [
            "bin:srv", "bin:srv-mcp", "flag:srv -addr", "flag:srv -data", "flag:srv -proxy", "endpoint:GET /api/health", "endpoint:POST /api/tasks", "endpoint:GET /api/tasks/{}", "config:env:APP_PG_DSN", "config:config:database.dsn", "config:config:database.port", "config:config:skill_dir",
            "script:scripts/backup.sh", "script:install.sh", "script:scripts/bench.py", "script:npm run dev@web", "script:npm run build:static@web", "flag:scripts/backup.sh -o", "flag:scripts/backup.sh --out", "ui:ui:/function/tasks", "mcp-tool:srv-mcp srv_create_task",
        ] {
            assert!(ids.contains(&want.to_string()), "missing {want}: {ids:?}");
        }
        for not in ["config:env:APP_TEST_ONLY", "script:lib/util.py", "script:npm run test@web", "flag:other -zz", "config:config:database"] {
            assert!(!ids.contains(&not.to_string()), "unexpected {not}");
        }
        // every item carries evidence; the -addr flag has source and help evidence
        assert!(b.items.iter().all(|i| !i.evidence.is_empty() && i.strength == STRONG));
        let addr = b.items.iter().find(|i| i.id == "srv -addr").unwrap();
        assert_eq!(addr.evidence[0].src, "cmd/srv/main.go:113");
        assert!(addr.evidence.iter().any(|e| e.src == "help:srv"));
        assert!(b.items.iter().find(|i| i.id == "GET /api/health").unwrap().public);
        assert!(!b.items.iter().find(|i| i.id == "POST /api/tasks").unwrap().public);
        // weak: the bundle literal for a known route corroborates it; an unknown one is a candidate
        assert!(b.items.iter().find(|i| i.id == "GET /api/tasks/{}").unwrap().evidence.iter().any(|e| e.probe == "P9"));
        assert_eq!(b.candidates.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec!["ANY /api/debug"]);
        assert!(b.candidates.iter().all(|c| c.strength == WEAK));
        assert_eq!(stats["P1"].items, 3);
        // scripts that may run --help: handles help, not deny-listed
        assert_eq!(helpable_scripts(&e), vec!["scripts/backup.sh", "scripts/bench.py"]);
    }

    #[test]
    fn dangerous_scripts_are_never_executed() {
        for n in ["install.sh", "scripts/update.sh", "reset-password.sh", "scripts/rotate-secrets.sh", "deploy/x-deploy.sh", "start.sh", "uninstall.sh"] {
            assert!(never_run(n), "{n}");
            assert!(!help_script(&[], &[n.to_string()]).contains(n), "{n}");
        }
        assert!(!never_run("scripts/backup.sh"));
        let s = help_script(&["srv".into(), "install".into()], &["scripts/backup.sh".into(), "../x.sh".into(), "a;rm.sh".into()]);
        assert!(s.contains("timeout 8 /tmp/probe/bin/srv -h </dev/null") && s.contains("bash /cartridge/scripts/backup.sh --help </dev/null"));
        assert!(!s.contains("bin/install") && !s.contains("../x.sh") && !s.contains("rm.sh"));
        assert!(s.contains("HOME=/tmp/probe/home"));
        assert!(!gather_script().contains("bash /cartridge") && !gather_script().contains("python3 /cartridge"), "the static gather runs nothing");
        // servers: loopback only, data under /tmp/probe, never a deny-listed bin
        let a = server_args("srv", &["-addr".into(), "-data".into()], 18701).unwrap();
        assert_eq!(a, vec!["-addr", "127.0.0.1:18701", "-data", "/tmp/probe/data/srv"]);
        assert!(server_args("install-x", &["-addr".into()], 1).is_none());
        assert!(server_args("tool", &["-v".into()], 1).is_none());
        let o = observe_script("srv", &a, 18701, &["/api/health".into(), "/api/tasks/{}".into(), "/x;rm".into()]);
        assert!(o.contains("http://127.0.0.1:18701") && o.contains("GET /api/health") && !o.contains("{}") && !o.contains("rm -rf /") && !o.contains("x;rm"));
        assert!(!o.contains("-X POST") && !o.contains("--data"));
        let (up, seen, _) = parse_observe("@@OBSUP srv\n@@OBS GET /api/health 200\n");
        assert!(up && seen == vec![("GET /api/health".to_string(), "200".to_string())]);
        let (up, _, fail) = parse_observe("@@OBSFAIL srv\nfailed to connect to `host=127.0.0.1 port=5433`: dial tcp: connection refused (pgx)\n");
        assert!(!up && start_hint(&fail).starts_with("start failed: needs PostgreSQL"));
    }

    #[test]
    fn scrub_withholds_secrets_and_host_paths() {
        assert!(secret_hit("export K=AKIAABCDEFGHIJKLMNOP", &[]).is_some()); // gitleaks:allow (fake test key)
        assert!(secret_hit("curl -H 'x: sk-abcdefghijklmnopqrstuvwx'", &[]).is_some());
        assert!(secret_hit("token=abcdef123", &[]).is_some());
        assert!(secret_hit("password=$PASS", &[]).is_none());
        assert!(secret_hit("-----BEGIN RSA PRIVATE KEY-----", &[]).is_some());
        assert!(secret_hit("use hunter2hunter2 here", &["hunter2hunter2".into()]).is_some());
        assert!(secret_hit("ask-me-anything-about-this-flag", &[]).is_none());
        assert!(host_path_hit("cat /root/x").is_some() && host_path_hit("cat /cartridge/x $OUT_DIR").is_none());
        assert!(withhold_reason("ls /var/lib/skillbridge/x", &[]).is_some());
        assert_eq!(excerpt("api_key=supersecretvalue"), "(excerpt withheld: looks like a secret)");
        assert_eq!(excerpt(&"x".repeat(300)).chars().count(), EXCERPT_MAX);
    }

    #[test]
    fn byproduct_round_trips_and_detects_plants() {
        let run = "#!/usr/bin/env bash\nset -e\nsrv -addr 127.0.0.1:1 > \"$OUT_DIR/x\"\n";
        assert_eq!(byproduct_name("start-srv", run).as_deref(), Some("start-srv.sh"));
        assert_eq!(byproduct_name("run", run).as_deref(), Some("run-proven.sh"));
        assert_eq!(byproduct_name("p", "#!/usr/bin/env python3\nprint(1)\n").as_deref(), Some("p.py"));
        assert_eq!(byproduct_name("n", "#!/usr/bin/env node\n"), None);
        let b = byproduct("start-srv", "demo", run, "ok\n", "2026-12-14T10:43:00-07:00");
        assert!(b.starts_with("#!/usr/bin/env bash\n# SkillBridge proven script: start-srv (demo)"));
        assert_eq!(byproduct_body(&b).as_deref(), Some(run));
        assert!(byproduct_valid(&b));
        assert!(b.contains(&sha256_hex(run.as_bytes())));
        // tampered body or a plain planted file: not valid
        assert!(!byproduct_valid(&b.replace("127.0.0.1:1", "127.0.0.1:2")));
        assert!(!byproduct_valid("#!/bin/bash\necho planted\n"));
        let nb = byproduct("x", "demo", "echo hi\n", "", "t");
        assert_eq!(byproduct_body(&nb).as_deref(), Some("echo hi\n"));
    }

    #[test]
    fn iso_utc_dates() {
        assert_eq!(iso_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_utc(1_797_200_000_000), "2026-12-13T22:13:20Z");
        assert_eq!(iso_utc(951_782_400_000), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn reprobe_adds_and_flags_stale() {
        let it = |id: &str| ProbeItem { kind: "endpoint".into(), id: id.into(), strength: STRONG.into(), evidence: vec![Evidence { probe: "P1".into(), src: "a:1".into(), excerpt: String::new() }], ..Default::default() };
        let mut old = ProbeBlock { items: vec![it("GET /a"), it("GET /b")], ..Default::default() };
        let new = ProbeBlock { items: vec![it("GET /a"), it("GET /c")], ran_ms: 9, ..Default::default() };
        assert_eq!(merge_reprobe(&mut old, new), (1, 1));
        assert_eq!(old.items.len(), 3, "items never leave the surface");
        assert!(old.items.iter().find(|i| i.id == "GET /b").unwrap().stale);
        assert!(!old.items.iter().find(|i| i.id == "GET /c").unwrap().stale);
        let j = serde_json::to_string(&old).unwrap();
        let back: ProbeBlock = serde_json::from_str(&j).unwrap();
        assert_eq!(back, old);
    }

    #[test]
    fn tools_list_and_help_sections() {
        let out = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"a_b\"},{\"name\":\"c\"}]}}\n";
        assert_eq!(parse_tools_list(out), vec!["a_b", "c"]);
        let hs = help_sections("@@BIN a\nx\n@@GEAR g\n@@BIN b\ny\n");
        assert_eq!(hs, vec![("a".to_string(), "x\n".to_string()), ("b".to_string(), "y\n".to_string())]);
        assert_eq!(grep_line("./a-b/c.go\u{1}12:x := 1"), Some(("a-b/c.go".to_string(), 12, true, "x := 1".to_string())));
        assert_eq!(grep_line("./a-b/c.go\u{1}13-ctx"), Some(("a-b/c.go".to_string(), 13, false, "ctx".to_string())));
    }
}
