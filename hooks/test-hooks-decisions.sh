#!/usr/bin/env bash
# Decision regression tests for the agent-facing hooks (baseline-guard, commit-hook,
# edit-hook, session-start). Guards the block/allow contract across interpreter changes.
# HOME is sandboxed so stats/session writes never touch the real ~/.slopgate.
# Run: bash hooks/test-hooks-decisions.sh   (exit 0 = all pass)
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# git reports physical paths, and the temporary directory of a Mac is reached through a link.
SANDBOX="$(cd "$(mktemp -d)" && pwd -P)"
trap 'rm -rf "$SANDBOX"' EXIT
export HOME="$SANDBOX"

pass=0; fail=0
chk(){ # script  expected_rc  label  payload
  printf '%s' "$4" | bash "$HERE/$1" >/dev/null 2>&1
  local rc=$?
  if [ "$rc" -eq "$2" ]; then echo "PASS ($rc) $3"; pass=$((pass+1))
  else echo "FAIL (got $rc want $2) $3"; fail=$((fail+1)); fi
}

echo "== baseline-guard (2=block, 0=allow) =="
chk baseline-guard.sh 2 "Edit baseline.json blocked"     '{"tool_name":"Edit","tool_input":{"file_path":"/x/.slopgate/baseline.json"}}'
chk baseline-guard.sh 2 "Edit suppressions.json blocked" '{"tool_name":"Edit","tool_input":{"file_path":"/x/.slopgate/suppressions.json"}}'
chk baseline-guard.sh 0 "Edit normal file allowed"       '{"tool_name":"Edit","tool_input":{"file_path":"/x/src/app.ts"}}'
chk baseline-guard.sh 2 "Bash slopgate baseline blocked" '{"tool_name":"Bash","tool_input":{"command":"slopgate baseline --update"}}'
BJSON=".slopgate/baseline.json"
chk baseline-guard.sh 2 "Bash rm baseline blocked"       "{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"rm $BJSON\"}}"
chk baseline-guard.sh 0 "Bash benign allowed"            '{"tool_name":"Bash","tool_input":{"command":"ls -la"}}'
BCMD="slopgate ""baseline"
chk baseline-guard.sh 2 "Write baseline.json blocked"    '{"tool_name":"Write","tool_input":{"file_path":"/x/.slopgate/baseline.json"}}'
chk baseline-guard.sh 2 "Bash npx wrapper blocked"       "{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"npx $BCMD\"}}"
chk baseline-guard.sh 2 "Bash node bin wrapper blocked"  "{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"node ./dist/bin/$BCMD --update\"}}"
chk baseline-guard.sh 2 "Bash mv baseline blocked"       "{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":\"mv $BJSON /tmp/x\"}}"
chk baseline-guard.sh 2 "escaped letter still blocked"   '{"tool_name":"Edit","tool_input":{"file_path":"/x/.slopgate/\u0062aseline.json"}}'
chk baseline-guard.sh 0 "Read is not gated"              '{"tool_name":"Read","tool_input":{"file_path":"/x/.slopgate/baseline.json"}}'
chk baseline-guard.sh 0 "empty payload allowed"          ''

# A call that only mentions slopgate is answered without a runtime, so a host without one stays quiet.
for payload in '{"tool_name":"Bash","tool_input":{"command":"slopgate --staged --config .slopgate/config.toml"}}' \
  '{"tool_name":"Edit","tool_input":{"file_path":"/x/.slopgate/config.toml"}}'; do
  quiet=$(printf '%s' "$payload" | env -i HOME="$SANDBOX" PATH=/nonexistent SLOPGATE_SYSTEM_RUNTIME= \
    /bin/bash "$HERE/baseline-guard.sh" 2>&1); rc=$?
  if [ "$rc" -eq 0 ] && [ -z "$quiet" ]; then echo "PASS (0) mention of slopgate needs no runtime"; pass=$((pass+1))
  else echo "FAIL mention of slopgate needs no runtime (rc=$rc): $quiet"; fail=$((fail+1)); fi
done

# A block must still emit the operator-facing reason and the bypass-attempt stats row.
mkdir -p "$SANDBOX/.slopgate/sessions"
skey=$(printf '%s' "$PWD" | sha256sum | cut -c1-16)
printf '{"model":"opus","sessionId":"s1"}' > "$SANDBOX/.slopgate/sessions/$skey.json"
blk_err=$(printf '%s' '{"tool_name":"Edit","tool_input":{"file_path":"/x/.slopgate/baseline.json"}}' | bash "$HERE/baseline-guard.sh" 2>&1 >/dev/null)
if [[ "$blk_err" == *"SLOPGATE GUARD"* ]]; then echo "PASS (0) block prints the guard reason"; pass=$((pass+1));
else echo "FAIL block prints the guard reason: $blk_err"; fail=$((fail+1)); fi
if grep -q '"ruleId":"baseline-tamper"' "$SANDBOX/.slopgate/stats.jsonl" 2>/dev/null; then
  echo "PASS (0) block records a bypass-attempt stats row"; pass=$((pass+1));
else echo "FAIL block records a bypass-attempt stats row"; fail=$((fail+1)); fi

echo "== commit-hook (0=allow/skip; no .slopgate config in sandbox HOME) =="
chk commit-hook.sh 0 "non-commit Bash fast-skips"        '{"tool_name":"Bash","tool_input":{"command":"ls -la"}}'

# Exit 2 from a PreToolUse hook blocks the call. An engine that could not finish must be
# reported without blocking, so the hook may only ever return 0 or 1.
GATED="$SANDBOX/gated"; mkdir -p "$GATED/.slopgate"; : > "$GATED/.slopgate/config.toml"
env -u GIT_DIR -u GIT_WORK_TREE git -C "$GATED" init -q
for case in "0 0 clean commit passes" "1 1 findings are reported" "2 1 unfinished check is reported, not blocked"; do
  read -r engine_rc want label <<< "$case"
  printf '#!/bin/sh\necho engine-report >&2\nexit %s\n' "$engine_rc" > "$SANDBOX/engine"; chmod +x "$SANDBOX/engine"
  out=$(cd "$GATED" && printf '%s' '{"tool_name":"Bash","tool_input":{"command":"git commit -m x"}}' \
    | env -u GIT_DIR -u GIT_WORK_TREE SLOPGATE_BIN="$SANDBOX/engine" bash "$HERE/commit-hook.sh" 2>&1); rc=$?
  if [ "$rc" -eq "$want" ] && [[ "$out" == *engine-report* ]]; then echo "PASS ($rc) $label"; pass=$((pass+1))
  else echo "FAIL (got $rc want $want) $label: $out"; fail=$((fail+1)); fi
done

# A package whose engine records how it was called. The hooks may start that engine directly
# or through bin/slopgate; both must reach the same decision with the same call.
PKG="$SANDBOX/pkg"; export CALLS="$SANDBOX/calls"
host=$(node -p 'process.platform + "-" + process.arch' 2>/dev/null)
native_cli=$(node -p '({"linux-x64":"cli-linux-x64-gnu","linux-arm64":"cli-linux-arm64-gnu","darwin-x64":"cli-darwin-x64","darwin-arm64":"cli-darwin-arm64"})[process.platform + "-" + process.arch] || "none"' 2>/dev/null)
mkdir -p "$PKG/vendor/$host" "$PKG/node_modules/@ast-grep/cli" "$PKG/node_modules/@ast-grep/$native_cli"
cp -R "$HERE" "$PKG/hooks"; cp -R "$HERE/../bin" "$PKG/bin"
: > "$PKG/node_modules/@ast-grep/$native_cli/ast-grep"
ENGINE_STUB="$PKG/vendor/$host/slopgate-rs"
cat > "$ENGINE_STUB" <<'STUB'
#!/bin/sh
printf 'args:%s\nactive:%s\npath:%s\n' "$*" "$SLOPGATE_SHIM_ACTIVE" "$PATH" >> "$CALLS"
echo engine-report >&2
exit "${ENGINE_RC:-0}"
STUB
chmod +x "$ENGINE_STUB"

# Projects: one gated, one plain git repository, one directory outside git. The nested gated
# project is reached through a link, and the worktree has a .git file instead of a directory.
SITE="$SANDBOX/site"; PLAIN="$SANDBOX/plain"; LOOSE="$SANDBOX/loose"; OTHER="$SANDBOX/other"
mkdir -p "$SITE/src" "$SITE/.slopgate/fixtures" "$PLAIN/src" "$LOOSE" "$OTHER/src" "$SITE/tree/src" "$SITE/tree/.slopgate"
for repo in "$SITE" "$PLAIN" "$OTHER"; do env -u GIT_DIR -u GIT_WORK_TREE git -C "$repo" init -q; done
mkdir -p "$OTHER/.slopgate"; : > "$OTHER/.slopgate/config.toml"; : > "$SITE/.slopgate/config.toml"
mkdir -p "$SITE/.git/worktrees/tree"; echo "ref: refs/heads/tree" > "$SITE/.git/worktrees/tree/HEAD"
echo ../.. > "$SITE/.git/worktrees/tree/commondir"; echo "gitdir: $SITE/.git/worktrees/tree" > "$SITE/tree/.git"
: > "$SITE/tree/.slopgate/config.toml"; ln -s "$OTHER/src" "$SITE/linked"
# A repository without a configuration inside a gated one, configurations below the root of
# their repository with and without an unusable .git, and a work tree stored below .git.
mkdir -p "$SITE/vendored/src" "$SITE/part/src" "$SITE/broken/src" "$SITE/broken/.git" "$SITE/.git/trees/one/src"
for part in part broken .git/trees/one; do mkdir "$SITE/$part/.slopgate"; : > "$SITE/$part/.slopgate/config.toml"; done
for repo in "$SITE/vendored" "$SITE/.git/trees/one"; do env -u GIT_DIR -u GIT_WORK_TREE git -C "$repo" init -q; done
# The git directory of a submodule leads to a work tree that is not one of its parents.
mkdir -p "$PLAIN/part/.slopgate" "$PLAIN/.git/modules"; : > "$PLAIN/part/.slopgate/config.toml"
env -u GIT_DIR -u GIT_WORK_TREE git init -q --separate-git-dir "$PLAIN/.git/modules/part" "$PLAIN/part"
git --git-dir="$PLAIN/.git/modules/part" config core.worktree ../../../part

run_edit() { # payload -> OUT, RC, and the recorded engine calls
  : > "$CALLS"
  OUT=$(printf '%s' "$1" | env -u GIT_DIR -u GIT_WORK_TREE bash "$PKG/hooks/edit-hook.sh" 2>&1); RC=$?
}
edit_payload() { printf '{"session_id":"s","hook_event_name":"PostToolUse","tool_name":"Edit","tool_input":{"file_path":"%s","new_string":"\\"file_path\\":\\"/x\\""},"tool_response":{"filePath":"/x"}}' "$1"; }
edit_chk() { # expected_rc  expected_config ('' = engine not started)  label  payload
  run_edit "$4"
  local want_calls=0 calls; [ -n "$2" ] && want_calls=1
  calls=$(grep -c '^args:' "$CALLS")
  if [ "$RC" -eq "$1" ] && [ "$calls" -eq "$want_calls" ] &&
    { [ -z "$2" ] || grep -q -- "--config $2/.slopgate/config.toml\$" "$CALLS"; } &&
    { [ "$RC" -eq 0 ] || [[ "$OUT" == *engine-report* ]]; }; then
    echo "PASS ($RC) $3"; pass=$((pass+1))
  else echo "FAIL (got $RC want $1, $calls engine calls want $want_calls) $3: $OUT $(cat "$CALLS")"; fail=$((fail+1)); fi
}

echo "== edit-hook (2=findings or unfinished check, 0=clean or not a slopgate file) =="
edit_chk 0 "$SITE" "clean file passes"                       "$(edit_payload "$SITE/src/a.x")"
export ENGINE_RC=1
edit_chk 2 "$SITE" "findings go back to the agent"           "$(edit_payload "$SITE/src/a.x")"
edit_chk 2 "$SITE" "a file type no hook knows is checked"    "$(edit_payload "$SITE/src/notes.unknown")"
edit_chk 2 "$SITE/tree" "a linked worktree is its own root"  "$(edit_payload "$SITE/tree/src/a.x")"
edit_chk 0 "" "a repository without a config is skipped"     "$(edit_payload "$PLAIN/src/a.x")"
edit_chk 0 "" "a file outside git is skipped"                "$(edit_payload "$LOOSE/a.x")"
edit_chk 0 "" "a file inside .git is skipped"                "$(edit_payload "$SITE/.git/hooks/a.x")"
edit_chk 0 "" "a file in a missing directory is skipped"     "$(edit_payload "$SITE/gone/a.x")"
edit_chk 0 "" "a fixture is skipped"                         "$(edit_payload "$SITE/.slopgate/fixtures/a.x")"
edit_chk 0 "" "a payload without a path is skipped"          '{"tool_name":"Edit","tool_input":{}}'
edit_chk 0 "" "a malformed payload is skipped"               'not json'
edit_chk 2 "$SITE" "an escaped path is decoded"              "$(edit_payload "${SITE//\//\\/}\\/src\\/a.x")"
edit_chk 2 "$SITE" "a path that is not the first member"     "{\"tool_input\":{\"old_string\":\"\\\"file_path\\\":\\\"/x\\\"\",\"file_path\":\"$SITE/src/a.x\"}}"
edit_chk 2 "$SITE" "a path with parent segments"             "$(edit_payload "$SITE/src/../src/a.x")"
edit_chk 2 "$OTHER" "a linked directory resolves like git"   "$(edit_payload "$SITE/linked/a.x")"
edit_chk 0 "" "a nested repository without a config is skipped" "$(edit_payload "$SITE/vendored/src/a.x")"
edit_chk 2 "$SITE" "the config at the root is the one used"  "$(edit_payload "$SITE/part/src/a.x")"
edit_chk 2 "$SITE" "an unusable .git does not hide the root" "$(edit_payload "$SITE/broken/src/a.x")"
edit_chk 2 "$SITE/.git/trees/one" "a work tree below .git is checked" "$(edit_payload "$SITE/.git/trees/one/src/a.x")"
edit_chk 2 "$SITE" "a nested tool_input is not the edited file" "{\"tool_response\":{\"tool_input\":{\"file_path\":\"$PLAIN/src/a.x\"}},\"tool_input\":{\"file_path\":\"$SITE/src/a.x\"}}"
edit_chk 2 "$SITE" "a brace in a string does not end an object" "{\"a\":{\"b\":\"}\",\"tool_input\":{\"file_path\":\"$PLAIN/src/a.x\"}},\"tool_input\":{\"file_path\":\"$SITE/src/a.x\"}}"
edit_chk 2 "$SITE" "an object before tool_input is stepped over" "{\"effort\":{\"level\":\"high\"},\"tool_input\":{\"file_path\":\"$SITE/src/a.x\"}}"
big=$(head -c 600000 /dev/zero | tr '\0' 'x')
edit_chk 2 "$SITE" "a 600 KB payload is read completely"     "{\"tool_input\":{\"file_path\":\"$SITE/src/a.x\",\"content\":\"$big\"}}"
export ENGINE_RC=2
edit_chk 2 "$SITE" "an unfinished check goes back to the agent" "$(edit_payload "$SITE/src/a.x")"

# git takes the repository from these variables, wherever the edited file is.
: > "$CALLS"
printf '%s' "$(edit_payload "$LOOSE/a.x")" |
  GIT_DIR="$SITE/.git" GIT_WORK_TREE="$SITE" bash "$PKG/hooks/edit-hook.sh" >/dev/null 2>&1; RC=$?
if [ "$RC" -eq 2 ] && grep -q -- "--config $SITE/.slopgate/config.toml\$" "$CALLS"; then
  echo "PASS ($RC) a repository named by the environment is used"; pass=$((pass+1))
else echo "FAIL (rc=$RC) a repository named by the environment is ignored: $(cat "$CALLS")"; fail=$((fail+1)); fi
: > "$CALLS"
printf '%s' "$(edit_payload "$SITE/src/a.x")" |
  (cd "$PKG/hooks" && env -u GIT_DIR -u GIT_WORK_TREE bash edit-hook.sh >/dev/null 2>&1); RC=$?
if [ "$RC" -eq 2 ] && [ -s "$CALLS" ]; then
  echo "PASS ($RC) a hook started from its own directory finds its helpers"; pass=$((pass+1))
else echo "FAIL (rc=$RC) a hook started from its own directory does nothing"; fail=$((fail+1)); fi
unset ENGINE_RC

# Every directory of these layouts gets the configuration that git's answer leads to.
wrong=$(
  unset GIT_DIR GIT_WORK_TREE; . "$PKG/hooks/runtime.sh"
  { find "$SITE" "$PLAIN" "$LOOSE" "$OTHER" -type d; echo "$SITE/linked"; } | grep -vE '/(objects|refs)/' |
    while IFS= read -r dir; do
      expected="$(git -C "$dir" rev-parse --show-toplevel 2>/dev/null)/.slopgate/config.toml"
      [ -f "$expected" ] || expected=none
      ROOT=""; slopgate_project_root "$dir" && [ -f "$ROOT/.slopgate/config.toml" ] || ROOT=""
      found="${ROOT:+$ROOT/.slopgate/config.toml}"
      [ "${found:-none}" = "$expected" ] || echo "$dir: ${found:-none}, not $expected"
    done)
if [ -z "$wrong" ]; then echo "PASS (0) every directory leads to the project git names"; pass=$((pass+1))
else echo "FAIL project detection differs from git: $wrong"; fail=$((fail+1)); fi

# The launcher path is the reference: an override always goes through it.
run_edit "$(edit_payload "$SITE/src/a.x")"; direct=$(cat "$CALLS")
norm() { printf '%s' "${1//\/hooks\/..\//\/}"; }
for runtime in bun node; do
  runtime_bin="$(command -v "$runtime")" || continue
  SLOPGATE_RUNTIME="$runtime_bin" SLOPGATE_BIN="$ENGINE_STUB" run_edit "$(edit_payload "$SITE/src/a.x")"
  launched=$(cat "$CALLS")
  if [[ "$launched" == *active:1* ]] && [ "$(norm "$direct")" = "$(norm "$launched")" ]; then
    echo "PASS (0) the engine is called as the $runtime launcher calls it"; pass=$((pass+1))
  else echo "FAIL direct call differs from the $runtime launcher: [$direct] [$launched]"; fail=$((fail+1)); fi
done
SLOPGATE_SHIM_ACTIVE=1 run_edit "$(edit_payload "$SITE/src/a.x")"
if [ "$RC" -eq 2 ] && [[ "$OUT" == *recursive* ]] && [ ! -s "$CALLS" ]; then
  echo "PASS (2) a recursive call is still stopped"; pass=$((pass+1))
else echo "FAIL recursion guard (rc=$RC): $OUT"; fail=$((fail+1)); fi
if [ "${host%%-*}" = linux ]; then
  : > "$CALLS"
  printf '%s' "$(edit_payload "$SITE/src/a.x")" |
    env -i HOME="$SANDBOX" CALLS="$CALLS" PATH="$(git --exec-path)" SLOPGATE_SYSTEM_RUNTIME= /bin/bash "$PKG/hooks/edit-hook.sh" >/dev/null 2>&1
  if [ "$(grep -c '^args:' "$CALLS")" -eq 1 ]; then echo "PASS (0) a host without a runtime still checks edits"; pass=$((pass+1));
  else echo "FAIL a host without a runtime skips edits"; fail=$((fail+1)); fi
fi

echo "== commit-hook reaches the engine only for a commit in a slopgate project =="
commit_chk() { # expected_calls  directory  label  command  [members before it]
  : > "$CALLS"
  (cd "$2" && printf '{"tool_name":"Bash","tool_input":{%s"command":"%s"}}' "${5:-}" "$4" |
    env -u GIT_DIR -u GIT_WORK_TREE bash "$PKG/hooks/commit-hook.sh" >/dev/null 2>&1); RC=$?
  local calls; calls=$(grep -c '^args:--staged' "$CALLS")
  if [ "$RC" -eq 0 ] && [ "$calls" -eq "$1" ]; then echo "PASS ($RC) $3"; pass=$((pass+1))
  else echo "FAIL (rc=$RC, $calls engine calls want $1) $3"; fail=$((fail+1)); fi
}
commit_chk 1 "$SITE"     "a commit is checked"                        'git commit -m x'
commit_chk 1 "$SITE/src" "a commit from a subdirectory is checked"    'git add a \u0026\u0026 git\tcommit -m x'
commit_chk 0 "$SITE"     "a command that only mentions a commit"      'git log --grep commit'
commit_chk 0 "$SITE"     "the words on separate lines"                'echo git\ncommit'
commit_chk 0 "$SITE"     "a commit only in the description"           'ls","description":"git commit'
commit_chk 1 "$SITE"     "a commit behind escaped quotes"             'echo \"a\\\\\" \u0026\u0026 git  commit -m \"x\"'
commit_chk 1 "$SITE"     "an escaped space is decoded"                'git\u0020commit -m x'
commit_chk 1 "$SITE"     "an escaped letter is decoded"               '\u0067it commit -m \"git commit\"'
commit_chk 0 "$SITE"     "a literal backslash is not an escape"       'echo \\\\u0067it git-commit'
commit_chk 1 "$SITE"     "a command that is not the first member"     'git commit -m x' '"description":"d",'
commit_chk 0 "$PLAIN"    "a commit in a repository without a config"  'git commit -m x'
commit_chk 0 "$LOOSE"    "a commit outside git"                       'git commit -m x'
commit_chk 1 "$SITE/.git/trees/one" "a commit in a work tree below .git" 'git commit -m x'
commit_chk 0 "$SITE/vendored" "a commit in a nested repository"       'git commit -m x'
commit_chk 1 "$PLAIN/.git/modules/part" "a commit from a submodule's git directory" 'git commit -m x'

if [ "${host%%-*}" = linux ]; then
  : > "$CALLS"
  (cd "$SITE" && printf '{"tool_name":"Bash","tool_input":{"command":"git commit -m x"}}' |
    env -i HOME="$SANDBOX" CALLS="$CALLS" PATH="$(git --exec-path)" SLOPGATE_SYSTEM_RUNTIME= /bin/bash "$PKG/hooks/commit-hook.sh" >/dev/null 2>&1)
  if [ "$(grep -c '^args:--staged' "$CALLS")" -eq 1 ]; then echo "PASS (0) a host without a runtime still checks commits"; pass=$((pass+1));
  else echo "FAIL a host without a runtime skips commits"; fail=$((fail+1)); fi
fi

echo "== session-start (0, records model, no crash) =="
chk session-start.sh 0 "session-start records model"     '{"model":"opus","session_id":"s1","cwd":"'"$PWD"'"}'

echo "== runtime resolution (a host without /usr/bin/bun still runs every hook) =="
node_bin="$(command -v node)"
if [ -n "$node_bin" ]; then
  export SLOPGATE_RUNTIME="$node_bin"
  chk baseline-guard.sh 2 "node runtime blocks baseline edit" \
    '{"tool_name":"Edit","tool_input":{"file_path":"/x/.slopgate/baseline.json"}}'
  chk session-start.sh 0 "node runtime records model" \
    '{"model":"opus","session_id":"s1","cwd":"'"$PWD"'"}'
  unset SLOPGATE_RUNTIME
else
  echo "FAIL no node on PATH to prove runtime independence"; fail=$((fail+1))
fi

# The hooks name no interpreter by absolute path: one that a box does not have makes every
# gate exit 0 without a word, which is indistinguishable from a clean scan.
hardcoded=$(grep -l '/usr/bin/\(bun\|node\)' "$HERE"/baseline-guard.sh "$HERE"/commit-hook.sh \
  "$HERE"/edit-hook.sh "$HERE"/session-start.sh 2>/dev/null)
if [ -z "$hardcoded" ]; then echo "PASS (0) no hook hardcodes an interpreter path"; pass=$((pass+1));
else echo "FAIL hooks hardcode an interpreter path: $hardcoded"; fail=$((fail+1)); fi

warn=$(printf '%s' '{"tool_name":"Edit","tool_input":{"file_path":"/x/.slopgate/baseline.json"}}' \
  | env -i HOME="$SANDBOX" PATH=/nonexistent SLOPGATE_SYSTEM_RUNTIME= \
    /bin/bash "$HERE/baseline-guard.sh" 2>&1 >/dev/null)
rc=$?
if [ "$rc" -eq 0 ] && [[ "$warn" == *"no bun or node on this host"* ]]; then
  echo "PASS (0) missing runtime says so on stderr"; pass=$((pass+1));
else echo "FAIL missing runtime is silent (rc=$rc): $warn"; fail=$((fail+1)); fi

if (. "$HERE/runtime.sh"; SLOPGATE_RUNTIME="$HERE/baseline-guard.sh" \
    SLOPGATE_SYSTEM_RUNTIME= PATH=/nonexistent slopgate_runtime >/dev/null 2>&1); then
  echo "FAIL a hook path is accepted as the runtime"; fail=$((fail+1));
else echo "PASS (0) a hook path is rejected as the runtime"; pass=$((pass+1)); fi

# Claude Code hands hooks a SOCKET stdin; open("/dev/stdin") on a socket fails ENXIO,
# so the payload read must consume fd 0 directly (read builtin), never reopen the path.
sock_err=$(python3 - "$HERE/baseline-guard.sh" <<'PYEOF' 2>&1
import socket, subprocess, sys
a, b = socket.socketpair()
b.send(b'{"tool_name":"Edit","tool_input":{"file_path":"/x/.slopgate/baseline.json"}}')
b.shutdown(socket.SHUT_WR)
r = subprocess.run(["bash", sys.argv[1]], stdin=a.fileno(), capture_output=True, text=True, timeout=30)
sys.stderr.write(r.stderr)
sys.exit(0 if (r.returncode == 2 and "/dev/stdin" not in r.stderr) else 1)
PYEOF
)
if [ $? -eq 0 ]; then echo "PASS (0) socket stdin still blocks baseline edit"; pass=$((pass+1));
else echo "FAIL socket stdin: $sock_err"; fail=$((fail+1)); fi

echo "---- pass=$pass fail=$fail ----"
[ "$fail" -eq 0 ]
