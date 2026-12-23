#!/usr/bin/env bash
# Slopgate PreToolUse hook — runs --staged before a git commit. Exit 1 → report shown, commit
# not blocked. Exit 2 would block it, and is the engine's code for a check that could not
# finish (a missing compiler, a bad config), which says nothing about the commit itself.
HERE="${BASH_SOURCE[0]%/*}"
[ -d "$HERE" ] || HERE=.
. "$HERE/payload.sh"
slopgate_read_payload
# A git commit carries both words in this order, so most Bash calls end here.
case "$PAYLOAD" in *git*commit*) ;; *) exit 0 ;; esac
. "$HERE/runtime.sh"
slopgate_payload_commits
COMMITS=$?
[ "$COMMITS" -ne 1 ] || exit 0
slopgate_project_root "$PWD" || exit 0
CONFIG="$ROOT/.slopgate/config.toml"
[ -f "$CONFIG" ] || exit 0

if [ "$COMMITS" -ne 0 ]; then
  RUNTIME="$(slopgate_runtime_or_warn commit-hook)" || exit 0
  CMD=$("$RUNTIME" -e "
let d='';process.stdin.on('data',c=>d+=c).on('end',()=>{try{process.stdout.write(JSON.parse(d).tool_input?.command||'')}catch{process.stdout.write('')}});" <<< "$PAYLOAD" 2>/dev/null)
  echo "$CMD" | grep -qE 'git[[:space:]]+commit' || exit 0
fi

slopgate_engine commit-hook "$HERE/.." || exit 0
"${ENGINE[@]}" --staged --config "$CONFIG" || exit 1
