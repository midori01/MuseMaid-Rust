#!/usr/bin/env bash
set -euo pipefail
source "$HATCH_HOOK_RUNTIME"

# Watchdog for MuseMaid-Rust on Muse's VM (60s poll): repairs
# unit/process after VM replacement or a crash systemd Restart did
# not cover. Python userbot lives on kix1 only. ensure.sh also
# restores sum-inline.service + fastfetch.
out="$("$HOME/musemaid-deploy/ensure.sh" 2>&1)" && rc=0 || rc=$?
detail="$(printf '%s' "$out" | jq -R -s '{detail: .}')"
if [ "$rc" -ne 0 ]; then
  log "musemaid_ensure_failed" "$detail"
  wake "musemaid ensure failed (rc=$rc)" "$detail"
elif [[ "$out" == REPAIRED* ]]; then
  log "musemaid_repaired" "$detail"
  wake "musemaid was down and has been restarted" "$detail"
else
  silent "musemaid ok" "$detail"
fi
