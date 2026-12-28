# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately, not in a public issue: use GitHub's
"Report a vulnerability" (Security > Advisories) on this repository. Include the version
(`skillbridge --version`), your OS, container engine (`skillbridge doctor`), and steps or a
skill folder that reproduces the problem. We aim to acknowledge reports within 7 days.

## What SkillBridge defends against

SkillBridge runs code it did not write: the programs you mine, the commands Claude issues
while mining, and every skill's `scripts/verify.sh` / `scripts/run.sh`. Its boundaries:

- **Container isolation.** Every box is a fresh Podman or Docker container with all Linux
  capabilities dropped, `no-new-privileges`, CPU, memory and pid limits, only a copy of the
  cartridge (`/cartridge`) and an output folder (`/out`) mounted, and no network unless the
  cartridge's recipe asks for it. Without a container engine SkillBridge refuses to mine,
  prove or run unless you set `SKILLBRIDGE_SANDBOX=local` (no isolation; not recommended).
- **Secrets.** Keys are read from your environment only and never written to disk. A box
  receives a secret (for example `HF_TOKEN`) only when both its recipe and its run config
  declare it; it is passed as an environment variable and redacted from captured output.
- **Skill safety scan.** Before a skill is proved or served, a static scan and a
  prompt-injection scan quarantine skills that try to reach outside the box, read host
  secrets, or steer the agent that loads them.
- **MCP server.** `skillbridge serve` speaks MCP on stdio only (no network listener) and
  serves proven skills only.

## Out of scope / known limits

- A container is not a VM: a kernel or container-runtime escape is outside what SkillBridge
  can prevent. Keep your engine up to date; prefer rootless Podman.
- On Linux with rootful Docker, files a box writes into its output folder may be owned by
  root on the host.
- A skill marked "proven" passed its own check in a sandbox; review a skill before running
  it on real data, as you would any script.
