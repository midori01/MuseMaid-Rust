#!/usr/bin/env bash
# Ensure MuseMaid-Rust is running on the Muse VM. Canonical deploy
# files live in the repo deploy/; copies in ~/musemaid-deploy/ are
# synced from the repo on every run. Python version lives on kix1.
# Output: "OK ..." / "REPAIRED ..." / "STOPPED ..." / "FAIL ...".
set -uo pipefail
REPO="$HOME/workspace/musemaid-rust"
DEPLOY="$HOME/musemaid-deploy"
# ~/musemaid: unit ReadWritePaths target (eat/speedtest data);
# must exist before the hardened unit starts.
mkdir -p "$DEPLOY/data/sum" "$DEPLOY/bin" "$HOME/musemaid/plugins/eat"
exec 9>"$DEPLOY/.ensure.lock"
flock -n 9 || { echo "OK ensure already running"; exit 0; }

# Desired state lives in the deploy dir (untracked); repo ships an
# example only. Trim whitespace/CRLF.
DESIRED="$(tr -d ' \t\r\n' < "$DEPLOY/desired-state" 2>/dev/null || echo stopped)"
if [ "$DESIRED" != "running" ]; then
  systemctl stop musemaid.service sum-inline.service 2>/dev/null || true
  echo "STOPPED desired-state=$DESIRED"
  exit 0
fi
export PATH="$HOME/.cargo/bin:$PATH"
export http_proxy="${http_proxy:-http://hatch-egress-proxy:3128}"
export https_proxy="${https_proxy:-http://hatch-egress-proxy:3128}"
export HTTP_PROXY="${HTTP_PROXY:-$http_proxy}"
export HTTPS_PROXY="${HTTPS_PROXY:-$https_proxy}"
export NO_PROXY="${NO_PROXY:-localhost,127.0.0.1}"
chmod 600 "$DEPLOY/musemaid.toml" "$DEPLOY/data/musemaid.session" "$DEPLOY/data/sum/bot_token" 2>/dev/null || true

# Sync canonical copies repo -> deploy (when repo present).
if [ -d "$REPO/deploy" ]; then
  for f in ensure.sh musemaid.service sum-inline.service sum_inline_bot.py install-toolchain.sh install-deps.sh; do
    # Atomic tmp+mv: ensure.sh overwriting itself in place would
    # corrupt the running bash (it reads the script incrementally);
    # mv swaps the inode, the running copy keeps the old one.
    if ! cmp -s "$REPO/deploy/$f" "$DEPLOY/$f" 2>/dev/null; then
      cp "$REPO/deploy/$f" "$DEPLOY/.$f.tmp.$$" 2>/dev/null \
        && chmod +x "$DEPLOY/.$f.tmp.$$" 2>/dev/null \
        && mv -f "$DEPLOY/.$f.tmp.$$" "$DEPLOY/$f" 2>/dev/null \
        || rm -f "$DEPLOY/.$f.tmp.$$" 2>/dev/null || true
    fi
  done
fi
# Runtime deps (fastfetch/Pillow/fonts) live in the deploy dir and
# are auto-installed if missing; failure degrades -sysinfo/-x/-s
# only, never blocks the daemon. Backoff inside install-deps.sh
# keeps the 60s hook from hammering downloads.
if [ -x "$DEPLOY/install-deps.sh" ]; then
  "$DEPLOY/install-deps.sh" "$DEPLOY" || echo "WARN deps incomplete (see above)"
elif [ -x "$REPO/deploy/install-deps.sh" ]; then
  "$REPO/deploy/install-deps.sh" "$DEPLOY" || echo "WARN deps incomplete (see above)"
fi

REPAIRED=""
# sum-inline: unit from deploy copy; owner id via EnvironmentFile
# outside the repo so canonical unit never clobbers it.
if [ -f "$DEPLOY/data/sum/bot_token" ]; then
  changed=0
  if ! cmp -s "$DEPLOY/sum-inline.service" /etc/systemd/system/sum-inline.service 2>/dev/null; then
    cp "$DEPLOY/sum-inline.service" /etc/systemd/system/sum-inline.service && systemctl daemon-reload && changed=1
  fi
  systemctl enable sum-inline.service >/dev/null 2>&1 || true
  if ! systemctl is-active --quiet sum-inline.service 2>/dev/null; then
    systemctl start sum-inline.service || { echo "FAIL sum-inline start"; exit 1; }
    REPAIRED="$REPAIRED sum-inline-started"
  elif [ "$changed" = 1 ]; then
    systemctl restart sum-inline.service && REPAIRED="$REPAIRED sum-inline-restarted"
  fi
fi

# musemaid unit drift: install even while running (applies on
# next restart; do not bounce the daemon for unit-only changes).
if ! cmp -s "$DEPLOY/musemaid.service" /etc/systemd/system/musemaid.service 2>/dev/null; then
  cp "$DEPLOY/musemaid.service" /etc/systemd/system/musemaid.service && systemctl daemon-reload
fi
if systemctl is-active --quiet musemaid.service 2>/dev/null; then
  if [ -n "$REPAIRED" ]; then echo "REPAIRED musemaid active;$REPAIRED"; else echo "OK musemaid active"; fi
  exit 0
fi

if ! command -v cargo >/dev/null 2>&1; then
  "$DEPLOY/install-toolchain.sh" || { echo "FAIL toolchain install"; exit 1; }
fi
if [ ! -x "$DEPLOY/bin/musemaid" ] || [ ! -x "$DEPLOY/bin/login" ]; then
  mkdir -p "$REPO/target/tmp"
  (cd "$REPO" && TMPDIR="$REPO/target/tmp" cargo build --release --workspace --features musemaid/login) \
    || { echo "FAIL cargo build"; exit 1; }
  cp "$REPO/target/release/musemaid" "$REPO/target/release/login" "$DEPLOY/bin/" \
    || { echo "FAIL binary copy"; exit 1; }
fi
[ -f "$DEPLOY/musemaid.toml" ] || { echo "FAIL $DEPLOY/musemaid.toml missing"; exit 1; }
[ -f "$DEPLOY/data/musemaid.session" ] || { echo "FAIL login pending: session missing"; exit 1; }
systemctl enable musemaid.service >/dev/null 2>&1 || true
if systemctl start musemaid.service; then
  sleep 3
  if systemctl is-active --quiet musemaid.service; then
    echo "REPAIRED musemaid started$REPAIRED"; exit 0
  fi
fi
echo "FAIL musemaid did not stay up: $(systemctl is-active musemaid.service 2>/dev/null)"
exit 1
