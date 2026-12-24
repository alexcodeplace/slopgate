#!/usr/bin/env bash
# Fast-path launcher: every trigger pattern in baseline-guard.mjs requires the literal
# "slopgate" and also "baseline" or "suppressions" (.slopgate/ files, `slopgate baseline`
# commands). A payload without them is answered in pure bash, without a runtime start
# (measured: ~67ms runtime boot -> ~5ms). JSON may also write a letter as an escape, so a
# payload with one falls through to the real guard like every other, verdict unchanged.
HERE="${BASH_SOURCE[0]%/*}"
[ -d "$HERE" ] || HERE=.
. "$HERE/payload.sh"
slopgate_read_payload
case "$PAYLOAD" in
  *slopgate*) ;;
  *) exit 0 ;;
esac
case "$PAYLOAD" in
  *baseline* | *suppressions* | *'\u00'[4-7]*) ;;
  *) exit 0 ;;
esac
. "$HERE/runtime.sh"
RUNTIME="$(slopgate_runtime_or_warn baseline-guard)" || exit 0
printf '%s' "$PAYLOAD" | "$RUNTIME" "$HERE/baseline-guard.mjs"
