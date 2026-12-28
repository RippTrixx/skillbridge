#!/usr/bin/env bash
# usage: scripts/flags.sh --shim <dir> | scripts/flags.sh <command> <calls-dir>
# The program's global output flags, proven on this skill's own call.
#   --shim <dir>        writes a `@@BIN@@` wrapper into <dir> that records each @@BIN@@ call
#                       (working dir, arguments, exit code, the program's own
#                       environment: @@ENVKEEP_LIST@@) under <dir>/calls/ and passes its output and exit
#                       code through unchanged.
#   <command> <dir>     replays the first recorded `@@BIN@@ <command>` call with:
#@@FLAGLIST@@
#                       and checks each output; exits non-zero when one is wrong.
set -euo pipefail
if [ "${1:-}" = "--shim" ]; then
  [ -n "${2:-}" ] || { echo "usage: scripts/flags.sh --shim <dir>" >&2; exit 2; }
  REAL=$(command -v @@BIN@@)
  mkdir -p "$2/calls"
  cat > "$2/@@BIN@@" <<SH
#!/usr/bin/env bash
n=\$(date +%s%N)
set +e
"$REAL" "\$@"
rc=\$?
{ printf '%s\0' "\$rc" "\$PWD" "\$@"; } > "$2/calls/\$n"
env | grep -E '^(@@ENVKEEP@@)=' > "$2/calls/\$n.env" || true
exit \$rc
SH
  chmod +x "$2/@@BIN@@"
  exit 0
fi
if [ $# -lt 2 ]; then
  echo "usage: scripts/flags.sh <command> <calls-dir>" >&2
  exit 2
fi
CMD=$1; CALLS=$2/calls
PROG=$(PATH=$(printf '%s' "$PATH" | tr ':' '\n' | grep -vxF "$2" | paste -sd:) command -v @@BIN@@)
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
#@@REPLAY_START@@
# The first recorded call of this command, without its own output flags. Paths the call
# wrote (an output option's value, or a positional path created by the call) get a fresh
# path for every replay (a program may refuse to overwrite an output).
node -e '
const fs=require("fs"),path=require("path");
const [dir,cmd,out]=process.argv.slice(1);
const drop1=new Set(@@DROP1@@);
const drop2=new Set(@@DROP2@@);
for(const f of fs.readdirSync(dir).sort()){
  const a=fs.readFileSync(path.join(dir,f),"utf8").split("\0").slice(0,-1);
  if(f.endsWith(".env")||a[2]!==cmd)continue;
  const t0=Number(BigInt(f)/1000000n);
  const keep=[],outs=[];const outopt=/@@OUTOPT@@/;
  for(let i=3;i<a.length;i++){
    const x=a[i],k=x.split("=")[0];
    if(drop1.has(x))continue;
    if(drop2.has(k)){if(!x.includes("="))i++;continue}
    const prev=a[i-1]||"";let made=false;
    if(!x.startsWith("-")){try{made=fs.statSync(path.resolve(a[1],x)).mtimeMs>=t0}catch(e){}}
    if(outopt.test(prev)&&!x.startsWith("-")||made&&!prev.startsWith("--"))outs.push(keep.length);
    keep.push(x);
  }
  fs.writeFileSync(out,JSON.stringify({rc:+a[0],cwd:a[1],args:keep,outs,env:path.join(dir,f+".env")}));
  process.exit(0);
}
console.error("flags: no recorded `@@BIN@@ "+cmd+"` call in "+dir);process.exit(1);
' "$CALLS" "$CMD" "$W/call.json"
mapfile -d '' ARGS < <(node -e 'const c=require(process.argv[1]);for(const a of c.args)process.stdout.write(a+"\0")' "$W/call.json")
RC=$(node -p 'require(process.argv[1]).rc' "$W/call.json")
read -r -a OUTS <<< "$(node -p 'require(process.argv[1]).outs.join(" ")' "$W/call.json")"
ENVF=$(node -p 'require(process.argv[1]).env' "$W/call.json")
if [ -f "$ENVF" ]; then while IFS= read -r l; do export "$l"; done < "$ENVF"; fi
cd "$(node -p 'require(process.argv[1]).cwd' "$W/call.json")"
r() { local a=("${ARGS[@]}") i d; d=$(mktemp -d "$W/run.XXXXXX"); for i in "${OUTS[@]}"; do a[$i]="$d/$(basename "${ARGS[$i]}")"; done
  set +e; "$PROG" "$CMD" "${a[@]}" "$@" > "$W/o" 2> "$W/e"; local c=$?; set -e; echo "$c"; }
#@@REPLAY_END@@
RC=${RC:-0}
check() { node -e "$1" "$W" "$CMD" "$RC" || { echo "flags: $2 failed" >&2; cat "$W/o" | head -c 600 >&2; exit 1; }; echo "flags ok: $2"; }
#@@STATIC@@
#@@R1@@
#@@R2@@
#@@R3@@
echo "FLAGS OK: @@BIN@@ $CMD"
