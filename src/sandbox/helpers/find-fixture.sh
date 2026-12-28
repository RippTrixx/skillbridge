#!/usr/bin/env bash
# find-fixture <type> [--to <dir>]: copy a real sample file of <type> from SkillBridge's
# read-only fixture bank (/opt/sb-fixtures) and print its path, size and sha256.
# No network, nothing outside the box. With no <type> (or an unknown one) it lists the types.
set -u
BANK=${SB_FIXTURES:-/opt/sb-fixtures}
IDX=/opt/sb-helpers/fixtures-${SB_SLUG:-none}.tsv
TO=.
T=""
while [ $# -gt 0 ]; do
  case "$1" in
    --to) TO=${2:-.}; shift 2 ;;
    --to=*) TO=${1#--to=}; shift ;;
    *) [ -z "$T" ] && T=$(printf '%s' "$1" | tr 'A-Z' 'a-z'); shift ;;
  esac
done
list() {
  echo "fixture types:"
  echo "  elf (the box's /bin/true)  dir (a small folder)"
  [ -f "$IDX" ] && cut -f1 "$IDX" | sort -u | sed 's/^/  /' | tr '\n' ' ' && echo
  [ -d "$BANK" ] && { echo "bank files:"; ls "$BANK" | grep -v '^manifest.json$' | sed 's/^/  /'; }
}
[ -n "$T" ] || { list; exit 0; }
mkdir -p "$TO" || exit 1
show() { f=$1; printf '%s  %s bytes  sha256 %s\n' "$f" "$(stat -c %s "$f")" "$(sha256sum "$f" | cut -d' ' -f1)"; }
case "$T" in
  elf) cp /bin/true "$TO/fixture.elf" && chmod +x "$TO/fixture.elf" && show "$TO/fixture.elf"; exit $? ;;
  dir) mkdir -p "$TO/fixture-dir/sub" && printf 'hello\n' > "$TO/fixture-dir/a.txt" && printf '{"k":1}\n' > "$TO/fixture-dir/sub/b.json" && echo "$TO/fixture-dir (2 files)"; exit 0 ;;
esac
F=""
# 1. the bank's own index (type, file, keywords), written by SkillBridge from manifest.json
if [ -f "$IDX" ]; then
  F=$(awk -F'\t' -v t="$T" '$1==t && $2!="" {print $2; exit}' "$IDX")
  [ -n "$F" ] || F=$(awk -F'\t' -v t="$T" '$2!="" && index(","$3",", ","t",") {print $2; exit}' "$IDX")
fi
# 2. a bank file with that extension
if [ -z "$F" ] && [ -d "$BANK" ]; then
  F=$(ls "$BANK" | grep -i "\.$T\$" | head -n 1)
fi
if [ -z "$F" ] || [ ! -f "$BANK/$F" ]; then
  echo "find-fixture: no '$T' sample in the bank." >&2
  list >&2
  exit 1
fi
cp "$BANK/$F" "$TO/$F" && show "$TO/$F"
