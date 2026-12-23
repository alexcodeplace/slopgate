#!/usr/bin/env bash
# Resolves the JS runtime the hooks exec. /usr/bin/bun is the workstation's real binary and
# is tried first so the hot hooks skip the PATH bun wrapper; a host without it (buildboxes)
# reaches bun or node through PATH, and every hook payload runs on either. A candidate must
# be named bun or node: a runtime pointed back at a hook would re-enter it on every exec.
# SLOPGATE_RUNTIME pins one explicitly; SLOPGATE_SYSTEM_RUNTIME overrides the absolute
# fast-path candidate (set empty to force PATH resolution).
slopgate_runtime() { # -> path to bun or node on stdout, 1 when neither resolves
  local c
  for c in "${SLOPGATE_RUNTIME:-}" "${SLOPGATE_SYSTEM_RUNTIME-/usr/bin/bun}"; do
    case "${c##*/}" in bun | node) ;; *) continue ;; esac
    [ -x "$c" ] || continue
    printf '%s\n' "$c"
    return 0
  done
  c="$(command -v bun || command -v node)" || return 1
  [ -n "$c" ] || return 1
  printf '%s\n' "$c"
}

slopgate_runtime_or_warn() { # hook-name -> runtime on stdout; warns once, never blocks
  local rt
  rt="$(slopgate_runtime)" || {
    echo "slopgate $1: no bun or node on this host — hook did nothing" >&2
    return 1
  }
  printf '%s\n' "$rt"
}

# The functions below answer the common hook call with bash builtins alone. Each one either
# decides exactly what the JS and git path would decide, or returns 1 so the caller takes it.

# Sets TARGET to tool_input.file_path. Accepts only a normalized absolute path without JSON
# escapes in the first member of a top-level tool_input; JSON.parse has to read every other
# payload. Only its start is searched, so the cost does not grow with the edited file.
slopgate_payload_target() {
  # Bytes are enough here, and matching them is twice as fast as matching characters.
  local LC_ALL=C
  local head="${PAYLOAD:0:4096}"
  # Steps over flat objects before tool_input whose strings hold neither braces nor escapes.
  local before='^[[:space:]]*\{[^{}]*(\{[^{}"\\]*("[^{}"\\]*"[^{}"\\]*)*\}[^{}]*)*'
  local member='"tool_input"[[:space:]]*:[[:space:]]*\{[[:space:]]*"file_path"[[:space:]]*:[[:space:]]*"(/[^"\\]*)"'
  [[ "$head" =~ $before$member ]] || return 1
  # shellcheck disable=SC2034 # the hook that sources this file reads it
  TARGET="${BASH_REMATCH[3]}"
  case "$TARGET" in *//* | */./* | */../*) return 1 ;; esac
}

# Decides whether one line of tool_input.command has `git commit` with any white space between
# the words. Returns 0 for yes, 1 for no, and 2 when only JSON.parse can tell. The command is
# searched as JSON text, where a line break is \n and only a quote ends the string.
slopgate_payload_commits() {
  local LC_ALL=C
  local before='^[[:space:]]*\{[^{}]*(\{[^{}"\\]*("[^{}"\\]*"[^{}"\\]*)*\}[^{}]*)*'
  local member='"tool_input"[[:space:]]*:[[:space:]]*\{[[:space:]]*"command"[[:space:]]*:[[:space:]]*"'
  local inside='^([^"\\]|\\.)*' space=' |\\[trf]' head="${PAYLOAD:0:4096}" text
  local commits="${inside}git($space)+commit"
  # Other escapes and characters outside ASCII can be white space too, and an escaped
  # letter, which no JSON writer produces, could belong to one of the words.
  local may_commit="${inside}(git($space|\\\\u[0-9a-fA-F]{4}|[^ -~])+commit|\\\\u00[4-7])"
  [[ "$head" =~ $before$member ]] || return 2
  text="${PAYLOAD:${#BASH_REMATCH[0]}}"
  ((${#text} <= 65536)) || return 2
  [[ "$text" =~ $commits ]] && return 0
  [[ "$text" =~ $may_commit ]] && return 2
  return 1
}

# Sets ROOT to the work tree of an absolute directory, as `git rev-parse --show-toplevel`
# reports it. Returns 1 when there is none, and also when no parent directory has a slopgate
# configuration: git names one of them, so its answer would change nothing.
# shellcheck disable=SC2034 # the hook that sources this file reads ROOT
slopgate_project_root() { # directory
  local dir="${1%/}"
  [ -d "$dir/" ] || return 1
  # These variables, a linked directory or a git directory can lead to one that is not a parent.
  if [ -z "${GIT_DIR:-}${GIT_WORK_TREE:-}" ]; then
    until [ -f "$dir/.slopgate/config.toml" ] || [ -L "$dir" ] || [ -f "$dir/HEAD" ]; do
      [ -n "$dir" ] || return 1
      dir="${dir%/*}"
    done
  fi
  ROOT="$(git -C "$1" rev-parse --show-toplevel 2>/dev/null)"
}

# Sets ENGINE to the command that runs slopgate for a hook: the packaged native binary when
# bin/slopgate would only have passed the call on to it, otherwise bin/slopgate itself.
# Returns 1, after the usual warning, when that needs a runtime this host does not have.
slopgate_engine() { # hook-name package-root
  local package="$2" platform native scope stat runtime
  case "$OSTYPE/$HOSTTYPE" in
    linux*/x86_64) platform=linux-x64 native=cli-linux-x64-gnu ;;
    linux*/aarch64) platform=linux-arm64 native=cli-linux-arm64-gnu ;;
    *) platform="" ;;
  esac
  ENGINE=("$package/vendor/$platform/slopgate-rs")
  # The launcher also honours an override, stops recursion and lowers a raised priority.
  # Field 19 of /proc/<pid>/stat is the nice value; the command name before it may hold spaces.
  if [ -n "$platform" ] && [ -f "${ENGINE[0]}" ] && [ -x "${ENGINE[0]}" ] &&
    [ -z "${SLOPGATE_BIN:-}${SLOPGATE_SHIM_ACTIVE:-}" ] &&
    IFS= read -r stat 2>/dev/null <"/proc/$$/stat"; then
    # shellcheck disable=SC2206 # numbers and one state letter, split on purpose
    stat=(${stat##*) })
    if [ "${stat[16]}" -ge 0 ] 2>/dev/null; then
      export SLOPGATE_SHIM_ACTIVE=1
      PATH="$package/node_modules/.bin:$PATH"
      if [ -d "$package/node_modules/@ast-grep/cli" ]; then
        scope="$(cd -P -- "$package/node_modules/@ast-grep/cli" && cd .. && pwd -P)"
        [ -e "$scope/$native/ast-grep" ] && PATH="$scope/$native:$PATH"
      fi
      return 0
    fi
  fi
  runtime="$(slopgate_runtime_or_warn "$1")" || return 1
  ENGINE=("$runtime" "$package/bin/slopgate")
}
