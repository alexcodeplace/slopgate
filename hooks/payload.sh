#!/usr/bin/env bash
# Kept apart from runtime.sh because every tool call loads it: most hook calls end right after
# this read, and parsing the rest of the helpers would cost as much as the decision.

# Reads the hook payload into PAYLOAD. The agent may hand the hook a socket, so this consumes
# fd 0 and never reopens /dev/stdin. `read -d ''` makes one system call per byte on a pipe or
# socket (80 ms for a 200 KB payload); `read -N` reads blocks, but bash 3 does not have it.
# shellcheck disable=SC2034 # the hook that sources this file reads PAYLOAD
slopgate_read_payload() {
  PAYLOAD=""
  if ((BASH_VERSINFO[0] >= 5)); then
    IFS= read -rN 268435456 PAYLOAD || true
  else
    IFS= read -rd '' PAYLOAD || true
  fi
}
