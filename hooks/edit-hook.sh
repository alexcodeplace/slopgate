#!/usr/bin/env bash
# Slopgate PostToolUse hook — single-file scan after Edit/Write.
# Exit 2 returns either policy findings or an incomplete check to the agent.
# Project configuration, not this hook, owns file and language selection.
HERE="${BASH_SOURCE[0]%/*}"
[ -d "$HERE" ] || HERE=.
. "$HERE/payload.sh"
. "$HERE/runtime.sh"
slopgate_read_payload
# Most edits are outside every slopgate project, so that answer must not cost a process.
if slopgate_payload_target; then
  FILE="$TARGET"
  slopgate_project_root "${FILE%/*}/" || exit 0
else
  RUNTIME="$(slopgate_runtime_or_warn edit-hook)" || exit 0
  FILE=$("$RUNTIME" -e "
let d='';process.stdin.on('data',c=>d+=c).on('end',()=>{try{process.stdout.write(JSON.parse(d).tool_input?.file_path||'')}catch{process.stdout.write('')}});" <<< "$PAYLOAD" 2>/dev/null) || exit 0
  [ -n "$FILE" ] || exit 0
  ROOT=$(git -C "$(dirname "$FILE")" rev-parse --show-toplevel 2>/dev/null) || exit 0
fi
# Skip fixture files — they are intentional violation examples for slopgate self-test.
case "$FILE" in */.slopgate/fixtures/*|*/slopgate/*/fixtures/*) exit 0 ;; esac

CONFIG="$ROOT/.slopgate/config.toml"
[ -f "$CONFIG" ] || exit 0

slopgate_engine edit-hook "$HERE/.." || exit 0
OUT=$("${ENGINE[@]}" --file "$FILE" --config "$CONFIG" 2>&1)
STATUS=$?
if [ "$STATUS" -ne 0 ]; then echo "$OUT" >&2; exit 2; fi
exit 0
