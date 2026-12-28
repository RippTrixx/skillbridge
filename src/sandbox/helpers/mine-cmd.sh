#!/usr/bin/env bash
# mine-cmd <bin> <cmd...>: draft a skill for one CLI command (SkillBridge helper).
# Reads `<bin> <cmd> --help` (and `--schema` when the help lists it) and writes a DRAFT
# /out/skills/<name>/SKILL.md and scripts/verify.sh with TODOs to finish. It never
# overwrites an existing folder and never writes a status: SkillBridge's own verify
# run after the batch sets that.
set -u
if [ $# -lt 2 ]; then
  echo "usage: mine-cmd <bin> <cmd...>   e.g. mine-cmd rea inspect-pe-imports" >&2
  exit 2
fi
BIN=$1; shift
CMD="$*"
OUT=${OUT_DIR:-/out}/skills
# Skill name: <bin>-<cmd>, lowercase, [a-z0-9-], single hyphens, max 64 (compile::skill_name rules).
NAME=$(printf '%s-%s' "$BIN" "$CMD" | tr 'A-Z' 'a-z' | sed -e 's/[^a-z0-9]/-/g' -e 's/--*/-/g' -e 's/^-//' -e 's/-$//' | cut -c1-64 | sed -e 's/-$//')
[ -n "$NAME" ] || { echo "mine-cmd: no usable skill name from '$BIN $CMD'" >&2; exit 2; }
D="$OUT/$NAME"
if [ -e "$D" ]; then
  echo "mine-cmd: $D already exists; not touching it. Pick another name or edit it yourself." >&2
  exit 3
fi
B=$(command -v "$BIN" 2>/dev/null || { [ -x "/cartridge/.dos/bin/$BIN" ] && echo "/cartridge/.dos/bin/$BIN"; })
[ -n "$B" ] || { echo "mine-cmd: '$BIN' is not on PATH or in /cartridge/.dos/bin" >&2; exit 4; }
# shellcheck disable=SC2086
HELP=$(timeout 60 "$B" $CMD --help 2>&1 | head -c 20000)
SCHEMA=""
if printf '%s' "$HELP" | grep -q -- '--schema'; then
  # shellcheck disable=SC2086
  SCHEMA=$(timeout 60 "$B" $CMD --schema 2>&1 | head -c 12000)
fi
FIRST=$(printf '%s\n' "$HELP" | sed -n '/[A-Za-z]/{p;q}' | cut -c1-200 | sed 's/"/\\"/g')
mkdir -p "$D/scripts" "$D/assets" "$D/references"
{
  printf -- '---\n'
  printf 'name: %s\n' "$NAME"
  printf 'description: "TODO: what `%s %s` does (from its help: %s). Use when ... TODO keywords."\n' "$BIN" "$CMD" "$FIRST"
  printf 'metadata:\n  skillbridge-vein: "%s %s"\n' "$BIN" "$CMD"
  printf -- '---\n\n'
  printf '# %s\n\n' "$NAME"
  printf '## When to use\nTODO\n\n## Setup\nTODO (what it needs)\n\n## Steps\n1. `%s %s <input> TODO`\n\n## Inputs\nTODO\n\n## Outputs\nTODO\n\n## Example\nTODO\n\n## Edge cases\nTODO\n' "$BIN" "$CMD"
} > "$D/SKILL.md"
printf '%s\n' "$HELP" > "$D/references/help.txt"
[ -n "$SCHEMA" ] && printf '%s\n' "$SCHEMA" > "$D/references/schema.txt"
cat > "$D/scripts/verify.sh" <<VERIFY
#!/usr/bin/env bash
# DRAFT from mine-cmd: finish every TODO, then delete the two TODO lines below.
# Standard: run the REAL command on a fixture in ../assets, check the exit code, and check
# the output is tied to the input (its sha256, size or name), not just non-empty.
set -euo pipefail
echo "TODO: verify.sh is still the mine-cmd draft" >&2
exit 2
S=\$(cd "\$(dirname "\$0")" && pwd)
D=\$(cd "\$S/.." && pwd)
T=\$(mktemp -d); trap 'rm -rf "\$T"' EXIT
cp -r "\$D/assets/." "\$T/"
cd "\$T"
IN=TODO_fixture_file          # e.g. from: find-fixture <type> --to "\$D/assets"
B=\$(command -v $BIN 2>/dev/null || echo /cartridge/.dos/bin/$BIN)
"\$B" $CMD "\$IN" > "\$T/out.txt"
sha=\$(sha256sum "\$IN" | cut -d' ' -f1)
grep -q "\$sha" "\$T/out.txt" || grep -q "\$(basename "\$IN")" "\$T/out.txt" || { echo "output not tied to the input" >&2; exit 1; }
echo OK
VERIFY
chmod +x "$D/scripts/verify.sh"
echo "drafted $D"
echo "  SKILL.md        TODO: description + Use when, Steps, Inputs, Outputs, Example, Edge cases"
echo "  scripts/verify.sh TODO: fixture, real arguments, the input tie; remove the two TODO lines"
echo "  references/help.txt (the --help text)${SCHEMA:+, references/schema.txt}"
echo "Help (head):"
printf '%s\n' "$HELP" | head -n 40
