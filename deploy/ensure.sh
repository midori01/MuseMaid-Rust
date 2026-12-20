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
export http_proxy="${http_proxy:-http://hatch-egress-proxy:3128}"
export https_proxy="${https_proxy:-http://hatch-egress-proxy:3128}"
export HTTP_PROXY="${HTTP_PROXY:-$http_proxy}"
export HTTPS_PROXY="${HTTPS_PROXY:-$https_proxy}"
export NO_PROXY="${NO_PROXY:-localhost,127.0.0.1}"
chmod 600 "$DEPLOY/musemaid.toml" "$DEPLOY/data/musemaid.session" "$DEPLOY/data/sum/bot_token" 2>/dev/null || true

# Sync canonical copies repo -> deploy (when repo present).
if [ -d "$REPO/deploy" ]; then
  for f in ensure.sh musemaid.service sum-inline.service sum_inline_bot.py install-deps.sh; do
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

# Binaries come from GitHub releases only (same path as -update);
# never compile locally. Fetch the latest release tarball, verify
# sha256, smoke-test, then atomically swap into bin/.
fetch_release_binaries() {
  local arch tag asset base tmp pkg rc
  case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) echo "unsupported arch $(uname -m)" >&2; return 1 ;;
  esac
  tmp="$(mktemp -d "$DEPLOY/.release-fetch.XXXXXX")" || return 1
  tag="$(curl -fsSL -m 30 -H 'Accept: application/vnd.github+json' \
    https://api.github.com/repos/midori01/MuseMaid-Rust/releases/latest \
    | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -1)"
  asset="musemaid-rust-$tag-linux-$arch.tar.gz"
  base="https://github.com/midori01/MuseMaid-Rust/releases/download/$tag"
  pkg="$tmp/musemaid-rust-$tag-linux-$arch"
  # --no-same-owner: keepalive may run as root without CAP_CHOWN,
  # where GNU tar defaults to preserving the tarball's uid/gid.
  [ -n "$tag" ] \
    && curl -fsSL -m 180 -o "$tmp/$asset" "$base/$asset" \
    && curl -fsSL -m 60 -o "$tmp/$asset.sha256" "$base/$asset.sha256" \
    && (cd "$tmp" && sha256sum -c "$asset.sha256" >/dev/null) \
    && tar --no-same-owner -xzf "$tmp/$asset" -C "$tmp" \
    && chmod +x "$pkg/musemaid" "$pkg/login" \
    && "$pkg/musemaid" --version >/dev/null \
    && cp "$pkg/musemaid" "$DEPLOY/bin/.musemaid.new" \
    && cp "$pkg/login" "$DEPLOY/bin/.login.new" \
    && chmod 755 "$DEPLOY/bin/.musemaid.new" "$DEPLOY/bin/.login.new" \
    && mv -f "$DEPLOY/bin/.musemaid.new" "$DEPLOY/bin/musemaid" \
    && mv -f "$DEPLOY/bin/.login.new" "$DEPLOY/bin/login"
  rc=$?
  rm -rf "$tmp"
  [ "$rc" = 0 ] && echo "fetched $tag release binaries"
  return "$rc"
}
if [ ! -x "$DEPLOY/bin/musemaid" ] || [ ! -x "$DEPLOY/bin/login" ]; then
  # Backoff: ensure runs every 60s; don't hammer the GitHub API
  # (unauthenticated rate limit) while a fetch keeps failing.
  stamp="$DEPLOY/.release-fetch-attempt"
  now="$(date +%s)"; last="$(cat "$stamp" 2>/dev/null || echo 0)"
  case "$last" in *[!0-9]*) last=0 ;; esac
  if [ $((now - last)) -lt 600 ]; then
    echo "FAIL binaries missing; release fetch backoff"
    exit 1
  fi
  echo "$now" > "$stamp"
  fetch_release_binaries || { echo "FAIL release fetch"; exit 1; }
  rm -f "$stamp"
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
