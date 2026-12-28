<p align="center">
  <img src="assets/logo.png" width="200" alt="SkillBridge badger logo">
</p>

<p align="center">
  <img src="assets/terminal.png" alt="The skillbridge terminal banner: the badger beside the SKILLBRIDGE wordmark">
</p>

# SkillBridge

**Mine any program into proven, sandboxed agent skills, and hand them to your own Claude Code.**

SkillBridge is a local, terminal-only tool. Point it at a git repo or a folder; it uses
*your* Claude Code (headless, with your own login) to read the program and write skills in
the open Agent Skills format (`SKILL.md` + scripts), then runs
every skill's own `scripts/verify.sh` itself, in a throwaway Podman or Docker box, and only
calls a skill **proven** when that real run passes and the check discriminates (it fails
when the program is stubbed out or its input changed). Your agent then connects back over
MCP to search, load and run the proven skills.

- Runs on your machine. No server, no account, no telemetry, no web UI.
- Your library is a plain folder you own (default `~/.skillbridge/library`).
- It starts with an empty library: every skill in it is one you mined, or a package you chose to install.

## Install

Requirements: stable Rust to build (tested with 1.100), git, [Podman](https://podman.io) (recommended) or
Docker, and [Claude Code](https://docs.anthropic.com/en/docs/claude-code) signed in
(`claude` on your PATH) for mining.

```bash
cargo install --git https://github.com/RippTrixx/skillbridge    # or: git clone ... && cargo install --path .
skillbridge init      # creates ~/.skillbridge with an empty library
skillbridge doctor    # checks claude, podman/docker, git and the library
```

## Quickstart with Claude Code

```bash
claude mcp add skillbridge -- skillbridge serve
```

Mine a program (below), then just ask Claude Code for something one of its proven skills
does ("what flags does some-cli have?", "convert this pdf to markdown"). It calls three tools:

| tool     | what it does |
|----------|--------------|
| `search` | ranked search of proven skills by the user's ask, in their own words |
| `load`   | a skill's `SKILL.md`, status, run usage and files (or one file) |
| `run`    | runs a proven skill's `scripts/run.sh` in a fresh, throwaway box and returns its output and files |

From the terminal:

```bash
skillbridge mine https://github.com/someone/some-cli   # or a local path
skillbridge list                    # proven skills (--all: every skill)
skillbridge search convert a pdf to markdown
skillbridge show <skill>
skillbridge prove <skill> | --all | --cartridge <slug>  # re-verify, no model calls (--fix: let Claude repair)
skillbridge package <slug>          # <library>/packages/<slug>/ for any agent
skillbridge install <path|git-url> [--with-cartridge]  # add a package (+ its program and box recipe)
```

Global options: `--lib <path>` (or `SKILLBRIDGE_LIB`, or `library = ...` in
`~/.skillbridge/config.toml`), `--home <path>` (or `SKILLBRIDGE_HOME`), `--json`.

## How mining and proving work

1. **Import.** The repo or folder becomes a *cartridge* under `~/.skillbridge/cartridges/<slug>/`
   (with a box recipe: image, CPU/memory caps, network on/off, setup step).
2. **Prospect.** SkillBridge finds the program's *veins*: commands, flags, docs and source areas.
3. **Mine.** For each batch of veins it spawns your local `claude -p` headless. Claude works
   inside a box of the program (it can only run commands there) and writes *wet* skills (how
   to drive the program, with `scripts/run.sh` and `scripts/verify.sh`) and *dry* skills (the
   prompts a user types, mapped onto wet skills).
4. **Verify.** SkillBridge, not the model, runs each `verify.sh` in the box and sets the
   status from the exit code: `pass` (proven), `fail`, `needs` (needs gear the box lacks:
   GPU, a token, a device), or `quarantined` (the safety scan flagged it).
5. **Discriminate.** A passing verify is re-run with the program replaced by a stub and with
   its input fixture changed; a check that still passes proves nothing and is failed.
6. **Proof.** A pass records `assets/verify.proof`: a hash of `SKILL.md` (minus the status
   lines a verify writes) and every file in `scripts/`, plus the box pin.
7. **Index.** Asks (`intents.md`, or a skill's `## Prompts`), names, descriptions and tags are
   indexed for search (BM25-style weighting, word variants, dry/wet ask sharing).

Mining uses your Claude Code subscription or API usage; proving and serving make no model
calls. Optional bring-your-own keys are read from the environment only: `OPENROUTER_API_KEY`
(alternative mining backend), `RUNPOD_API_KEY` (optional GPU lane), `HF_TOKEN` (handed to a
box only when its recipe and run config both declare it). Nothing is stored.

## Library format

```text
library/
  index.json                 search index (rebuilt by SkillBridge)
  skills/<name>/
    SKILL.md                 Agent Skills front matter + instructions; metadata keys skillbridge-*
    intents.md               optional: the asks this skill answers (one per line or "- " bullet)
    scripts/run.sh           the job, no model needed (wet skills and proven dry ones)
    scripts/verify.sh        the check SkillBridge runs
    assets/                  fixtures, verify.log, discrim.log, verify.proof
  packages/<slug>/           PURPOSE.md, USAGE.md, manifest.json (sha256 of every file), skills/
```

**Editing rule.** Edit anything you like, it is your folder. Editing `SKILL.md` or anything in
`scripts/` makes that skill **unproven** (it is no longer served or searched) until
`skillbridge prove <name>` passes it again. Editing `intents.md` never does: asks are not part
of the proof. Skills written by earlier builds with `domain-os-*` keys are read and upgraded
in place; the rename does not change their proof hash.

## Packages

`skillbridge package <slug>` writes `<library>/packages/<slug>/`: the proven skills of one
program with `PURPOSE.md`, `USAGE.md` and a `manifest.json` holding the sha256 of every file.
Share that folder (or a git repo holding it) and someone else adds it with
`skillbridge install <path|git-url>`; every file is checked against the manifest first, and
skills already in their library are kept unless `--force`. `--with-cartridge` also fetches
the program the skills drive and puts its box recipe in place, so `skillbridge prove` can
re-verify them on the new machine. SkillBridge ships no packages of its own.

## Safety and dual use

- **Everything untrusted runs in a box.** Mined programs, Claude's commands while mining,
  `verify.sh` and `run.sh` all run in a throwaway container with all capabilities dropped,
  `no-new-privileges`, CPU/memory/pid caps, only the cartridge copy and an output folder
  mounted, and the network off unless the recipe turns it on. Without Podman or Docker,
  SkillBridge refuses to mine, prove or run (`SKILLBRIDGE_SANDBOX=local` overrides that and
  runs unisolated: do not use it with code you don't trust).
- A static safety and prompt-injection scan quarantines skills that try to escape the box,
  exfiltrate secrets or steer an agent, before they are ever proved or served.
- Mining can turn **any** program into ready-to-run agent tools, including dual-use ones
  (model-modification tools, security tools, scrapers). Only mine software you
  are allowed to use, follow its license, and do not use skills to harm people or to break
  laws or terms of service. "Proven" means the skill does what it says in a sandbox; it is not
  a judgment that a given use is appropriate.
- See [SECURITY.md](SECURITY.md) to report a vulnerability.

## Contributing

Issues and pull requests are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). The engine is
universal: no code may name a specific cartridge; per-program needs go in that program's box
recipe or run config.

## License

Apache-2.0 (see [LICENSE](LICENSE) and [NOTICE](NOTICE)).
