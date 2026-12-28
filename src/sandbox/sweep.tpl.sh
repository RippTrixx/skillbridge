#!/usr/bin/env bash
# TEMPORARY: SkillBridge shared-flag sweep (REPLAY `shared_flag_sweep`). Removed with the sweep stage.
# usage: scripts/sweep.sh --shim <dir> | scripts/sweep.sh replay <command> <calls-dir>
# Shared flags (flags most of the program's commands take), proven on this skill's own call.
#   --shim <dir>              writes a `@@BIN@@` wrapper into <dir> that records each @@BIN@@ call
#                             (exit code, working dir, arguments, environment) and passes its
#                             output and exit code through unchanged.
#   replay <command> <dir>    re-runs the first recorded `@@BIN@@ <command>` call once per flag
#                             below, with that flag added, and checks it still exits 0:
#@@FLAGLIST@@
set -euo pipefail
SPECS=(@@SPECS@@)
if [ "${1:-}" = "--shim" ]; then
  [ -n "${2:-}" ] || { echo "usage: scripts/sweep.sh --shim <dir>" >&2; exit 2; }
  REAL=$(command -v @@BIN@@)
  mkdir -p "$2/calls"
  cat > "$2/@@BIN@@" <<SH
#!/usr/bin/env bash
n=\$(date +%s%N)
new=(); i=0
for a in "\$@"; do [ -e "\$a" ] || new+=("\$i"); i=\$((i + 1)); done
set +e
"$REAL" "\$@"
rc=\$?
{ printf '%s\0' "\$rc" "\$PWD" "\$@"; } > "$2/calls/\$n"
env -0 > "$2/calls/\$n.env" 2>/dev/null || true
{ for i in "\${new[@]}"; do [ -e "\${@:\$((i + 1)):1}" ] && printf '%s\n' "\$i"; done; } > "$2/calls/\$n.new" 2>/dev/null || true
exit \$rc
SH
  chmod +x "$2/@@BIN@@"
  exit 0
fi
if [ "${1:-}" != "replay" ] || [ $# -lt 3 ]; then
  echo "usage: scripts/sweep.sh replay <command> <calls-dir>" >&2
  exit 2
fi
read -r -a CW <<< "$2"
DIR=$3; CALLS=$DIR/calls
REAL=$(PATH=$(printf '%s' "$PATH" | tr ':' '\n' | grep -vxF "$DIR" | paste -sd:) command -v @@BIN@@)
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
F=""
for f in $(ls "$CALLS" 2>/dev/null | grep -v '\.env$' | grep -v '\.new$' | sort); do
  mapfile -d '' A < "$CALLS/$f"
  ok=1
  for i in "${!CW[@]}"; do [ "${A[$((i + 2))]:-}" = "${CW[$i]}" ] || ok=0; done
  if [ $ok = 1 ]; then F=$f; break; fi
done
if [ -z "$F" ]; then echo "sweep: no recorded \`@@BIN@@ $2\` call"; exit 1; fi
RC=${A[0]}; CWD=${A[1]}; ARGS=("${A[@]:$((2 + ${#CW[@]}))}")
if [ "$RC" != 0 ]; then echo "sweep: the recorded \`@@BIN@@ $2\` call exited $RC"; exit 1; fi
TO=(); if command -v timeout >/dev/null 2>&1; then TO=(timeout @@SECS@@); fi
# Arguments the call created (paths that didn't exist before it and did after).
NEW=(); if [ -f "$CALLS/$F.new" ]; then mapfile -t NEW < "$CALLS/$F.new"; fi
made() { local i; for i in "${NEW[@]}"; do [ "$i" = "$1" ] && return 0; done; return 1; }
# One replay: the recorded call without the swept flag, plus the flag. A path the call
# created gets a fresh path for every replay.
run() {
  local d k a=()
  d=$(mktemp -d "$W/run.XXXXXX")
  for k in "${!KEEP[@]}"; do
    if made "$((${#CW[@]} + ${KEEPI[$k]}))"; then a+=("$d/$(basename "${KEEP[$k]}")"); else a+=("${KEEP[$k]}"); fi
  done
  set +e
  (
    while IFS= read -r -d '' kv; do
      k=${kv%%=*}
      case $k in BASHOPTS | SHELLOPTS | UID | EUID | PPID | _ | SHLVL | PWD | OLDPWD | BASH_* | FUNCNAME | GROUPS) continue ;; esac
      [[ $k =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] || continue
      export "$kv" 2>/dev/null || true
    done < "$CALLS/$F.env"
    cd "$CWD" && exec "${TO[@]}" "$REAL" "${CW[@]}" "${a[@]}" "$@"
  ) > "$W/o" 2> "$W/e"
  local c=$?
  set -e
  echo "$c"
}
fail=0
for s in "${SPECS[@]}"; do
  read -r -a SP <<< "$s"
  KEEP=(); KEEPI=()
  for ((i = 0; i < ${#ARGS[@]}; i++)); do
    x=${ARGS[$i]}
    if [ "$x" = "${SP[0]}" ]; then [ ${#SP[@]} -gt 1 ] && i=$((i + 1)); continue; fi
    [[ $x = "${SP[0]}="* ]] && continue
    KEEP+=("$x"); KEEPI+=("$i")
  done
  c=$(run "${SP[@]}")
  if [ "$c" = 0 ]; then
    echo "sweep ok: $s"
  else
    echo "sweep FAIL: $s"
    echo "sweep: \`@@BIN@@ $2 ... $s\` exited $c: $(head -c 300 "$W/e" | tr '\n' ' ')"
    fail=1
  fi
done
[ $fail = 0 ] || exit 1
echo "SWEEP OK: @@BIN@@ $2"
