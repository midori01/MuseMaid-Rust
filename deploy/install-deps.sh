#!/usr/bin/env bash
# Install what MuseMaid-Rust runs into the deploy dir, which survives VM
# replacement: fastfetch (-sysinfo), Pillow (-s, -x) and DejaVu fonts (-s).
# Missing system tools come from apt-get. After a failed download, wait an
# hour before trying again.
# Usage: install-deps.sh [deploy-dir]
set -uo pipefail
DEPLOY="${1:-$HOME/musemaid-deploy}"
mkdir -p "$DEPLOY/bin" "$DEPLOY/fonts"
export http_proxy="${http_proxy:-http://hatch-egress-proxy:3128}"
export https_proxy="${https_proxy:-http://hatch-egress-proxy:3128}"
export HTTP_PROXY="${HTTP_PROXY:-$http_proxy}"
export HTTPS_PROXY="${HTTPS_PROXY:-$https_proxy}"
export NO_PROXY="${NO_PROXY:-localhost,127.0.0.1}"
# Only the Muse VM has this proxy.
if ! getent hosts hatch-egress-proxy >/dev/null 2>&1; then
  unset http_proxy https_proxy HTTP_PROXY HTTPS_PROXY
fi

FAIL=0
note() { echo "deps: $*"; }

download() { # url dest
  curl -fsSL --max-time 120 -o "$2" "$1"
}

sha256_ok() { # file expected
  echo "$2  $1" | sha256sum -c - >/dev/null 2>&1
}

STAMP="$DEPLOY/.deps-failed-at"
backoff_active() {
  [ -f "$STAMP" ] || return 1
  local at now
  at="$(cat "$STAMP" 2>/dev/null || echo 0)"
  now="$(date +%s 2>/dev/null || echo 0)"
  [ $((now - at)) -lt 3600 ] 2>/dev/null
}
mark_failed() { date +%s > "$STAMP" 2>/dev/null || true; FAIL=1; }

# --- system tools ---------------------------------------------------
missing=""
for tool in curl python3 timeout date sh; do
  command -v "$tool" >/dev/null 2>&1 || missing="$missing $tool"
done
if [ -n "$missing" ]; then
  pkgs=""
  case "$missing" in *curl*) pkgs="$pkgs curl" ;; esac
  case "$missing" in *python3*) pkgs="$pkgs python3 python3-pip" ;; esac
  case "$missing" in *timeout*|*date*) pkgs="$pkgs coreutils" ;; esac
  if command -v apt-get >/dev/null 2>&1 && [ -n "$pkgs" ]; then
    if [ "$(id -u)" = 0 ]; then SUDO=""; elif sudo -n true 2>/dev/null; then SUDO="sudo -n"; else SUDO="none"; fi
    if [ "$SUDO" != none ]; then
      note "apt-get install$pkgs (missing:$missing)"
      $SUDO apt-get update -qq && $SUDO apt-get install -y -qq $pkgs \
        || { note "apt-get failed"; mark_failed; }
    else
      note "missing system tools:$missing (install:$pkgs)"; FAIL=1
    fi
  else
    note "missing system tools:$missing"; FAIL=1
  fi
fi

# --- fastfetch ------------------------------------------------------
FASTFETCH_VERSION="2.72.0"
if [ -x "$DEPLOY/bin/fastfetch" ] && "$DEPLOY/bin/fastfetch" --version >/dev/null 2>&1; then
  :
elif command -v fastfetch >/dev/null 2>&1 && fastfetch --version >/dev/null 2>&1; then
  cp "$(command -v fastfetch)" "$DEPLOY/bin/fastfetch" 2>/dev/null \
    && chmod 755 "$DEPLOY/bin/fastfetch" && note "fastfetch copied from PATH"
elif backoff_active; then
  note "fastfetch missing (download backoff)"; FAIL=1
else
  case "$(uname -m)" in
    x86_64|amd64) arch=amd64; sha=bb18afe171c65e12fed88ee0f5e5b26031412d6b9c21d6d65d6ebee15ef8e083 ;;
    aarch64|arm64) arch=aarch64; sha=18302635aea6e4cd91a6d82cda4da8f740c54daea37699a275dce5ccff952dd4 ;;
    *) arch=""; sha="" ;;
  esac
  if [ -z "$arch" ]; then
    note "fastfetch: unsupported arch $(uname -m), install manually"; FAIL=1
  else
    tmp="$(mktemp -d)"
    url="https://github.com/fastfetch-cli/fastfetch/releases/download/$FASTFETCH_VERSION/fastfetch-linux-$arch.tar.gz"
    if download "$url" "$tmp/ff.tar.gz" && sha256_ok "$tmp/ff.tar.gz" "$sha" \
       && tar --no-same-owner -xzf "$tmp/ff.tar.gz" -C "$tmp" 2>/dev/null; then
      src="$(find "$tmp" -path '*/usr/bin/fastfetch' -type f | head -1)"
      if [ -n "$src" ] && cp "$src" "$DEPLOY/bin/.fastfetch.tmp" \
         && chmod 755 "$DEPLOY/bin/.fastfetch.tmp" \
         && "$DEPLOY/bin/.fastfetch.tmp" --version >/dev/null 2>&1; then
        mv "$DEPLOY/bin/.fastfetch.tmp" "$DEPLOY/bin/fastfetch"
        note "fastfetch $FASTFETCH_VERSION installed"
      else
        note "fastfetch extract/verify failed"; mark_failed
      fi
    else
      note "fastfetch download/sha256 failed"; mark_failed
    fi
    rm -rf "$tmp"
  fi
fi
# --- Pillow ---------------------------------------------------------
pillow_ok() {
  PYTHONPATH="$DEPLOY/python-packages${PYTHONPATH:+:$PYTHONPATH}" \
    python3 -c 'import PIL.Image, PIL.ImageDraw, PIL.ImageFont' >/dev/null 2>&1
}
if pillow_ok; then
  :
elif backoff_active; then
  note "Pillow missing (download backoff)"; FAIL=1
elif command -v python3 >/dev/null 2>&1; then
  note "installing Pillow into $DEPLOY/python-packages"
  mkdir -p "$DEPLOY/python-packages"
  if python3 -m pip install -q --target "$DEPLOY/python-packages" \
       --upgrade 'Pillow>=10,<12' 2>/dev/null && pillow_ok; then
    note "Pillow installed"
  else
    note "Pillow install failed (python3-pip missing?)"; mark_failed
  fi
else
  note "python3 missing, cannot install Pillow"; FAIL=1
fi

# --- DejaVu fonts ---------------------------------------------------
font_ok() { [ -s "$DEPLOY/fonts/DejaVuSans.ttf" ] && [ -s "$DEPLOY/fonts/DejaVuSans-Bold.ttf" ]; }
if font_ok; then
  :
elif [ -s /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf ]; then
  cp /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf \
     /usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf \
     "$DEPLOY/fonts/" 2>/dev/null && note "DejaVu fonts copied from system" \
    || { note "font copy failed"; FAIL=1; }
elif backoff_active; then
  note "fonts missing (download backoff; renderer falls back)"; FAIL=1
else
  tmp="$(mktemp -d)"
  url="https://github.com/dejavu-fonts/dejavu-fonts/releases/download/version_2_37/dejavu-fonts-ttf-2.37.zip"
  sha=7576310b219e04159d35ff61dd4a4ec4cdba4f35c00e002a136f00e96a908b0a
  if download "$url" "$tmp/fonts.zip" && sha256_ok "$tmp/fonts.zip" "$sha" \
     && python3 - "$tmp/fonts.zip" "$DEPLOY/fonts" <<'PY'
import sys, zipfile, os
z = zipfile.ZipFile(sys.argv[1])
for name in ("DejaVuSans.ttf", "DejaVuSans-Bold.ttf"):
    src = f"dejavu-fonts-ttf-2.37/ttf/{name}"
    with open(os.path.join(sys.argv[2], name), "wb") as f:
        f.write(z.read(src))
PY
  then
    font_ok && note "DejaVu fonts installed" || { note "font extract failed"; mark_failed; }
  else
    note "font download/sha256 failed"; mark_failed
  fi
  rm -rf "$tmp"
fi

[ "$FAIL" = 0 ] && rm -f "$STAMP"
exit "$FAIL"
