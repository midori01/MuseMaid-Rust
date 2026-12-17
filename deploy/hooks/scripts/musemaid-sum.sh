#!/usr/bin/env bash
set -uo pipefail
source "$HATCH_HOOK_RUNTIME"

# Wake when a -sum request from the MuseMaid sum plugin is pending.
# Requests: ~/musemaid-deploy/data/sum/<id>.request.json
# Worker writes <id>.result.json and deletes the request.
# Re-wake the same id at most every 450s (daemon timeout is
# 420s; earlier re-wake would duplicate subagent work).
SUM_DIR="$HOME/musemaid-deploy/data/sum"
STATE_FILE="$HOME/hooks/state/musemaid-sum.last"
mkdir -p "$SUM_DIR" "$(dirname "$STATE_FILE")"
# Orphan sweep: stale IPC files older than 1h (keep token/username/log).
find "$SUM_DIR" -maxdepth 1 -type f \( -name "*.request.json" -o -name "*.result.json" -o -name "*.jpg" -o -name "*.rich.html" -o -name "*.tmp" \) -mmin +60 -delete 2>/dev/null || true

now=$(date +%s)
pending=""
for f in "$SUM_DIR"/*.request.json; do
  [ -e "$f" ] || continue
  id=$(basename "$f" .request.json)
  # Skip requests whose result already exists.
  [ -e "$SUM_DIR/$id.result.json" ] && continue
  pending="$pending $id"
done

if [ -z "$pending" ]; then
  silent "no sum request" '{}'
  exit 0
fi

# Dedupe: remember id:last_wake pairs.
last=""
[ -f "$STATE_FILE" ] && last=$(cat "$STATE_FILE")
wake_ids=""
new_state=""
for id in $pending; do
  prev=$(printf '%s' "$last" | tr ',' '\n' | awk -F: -v k="$id" '$1==k{print $2; exit}')
  case "$prev" in *[!0-9]*|"") prev=0 ;; esac
  if [ $((now - prev)) -ge 450 ]; then
    wake_ids="$wake_ids $id"
    new_state="${new_state:+$new_state,}$id:$now"
  else
    new_state="${new_state:+$new_state,}$id:$prev"
  fi
done
printf '%s' "$new_state" > "$STATE_FILE.tmp" && mv "$STATE_FILE.tmp" "$STATE_FILE"

if [ -n "$wake_ids" ]; then
  ids_json=$(printf '%s\n' $wake_ids | jq -R . | jq -s -c .)
  wake "MuseMaid -sum summary requested" "{\"request_ids\": $ids_json}"
else
  silent "sum request already woken" '{}'
fi
