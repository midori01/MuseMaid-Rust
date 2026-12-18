# MuseMaid-Rust deploy (Muse VM)

MuseMaid-Rust (renamed from MuseMaid-Rust 2026-12-17; binary/crate/
unit names kept) runs **only on the Muse VM**, prefix `-`. The
Python MuseMaid was deleted from this VM; it lives on kix1.
Switching = stop one host's instance, start the other's; never run
both against the same session.

## Layout

```
~/musemaid-deploy/
  bin/musemaid, bin/login, bin/fastfetch (auto-installed)
  python-packages/ (Pillow, auto-installed), fonts/ (DejaVu)
  musemaid.toml            # real config, mode 600, NEVER commit/print
  data/musemaid.session, musemaid-state.txt
  data/sum/                 # -sum IPC: bot_token, requests, results
  sum_inline_bot.py, sum-inline.service, musemaid.service
  ensure.sh, desired-state
```

Canonical files live in this repo's `deploy/` (units, ensure
script, sum-inline bot, hook templates in `deploy/hooks/`, config
example). Copies in `~/musemaid-deploy/` are for VM-restart
recovery if the workspace checkout is unavailable.

## Build

```sh
export PATH="$HOME/.cargo/bin:$PATH"
export http_proxy=http://hatch-egress-proxy:3128 https_proxy=http://hatch-egress-proxy:3128
cd ~/workspace/musemaid-rust
mkdir -p target/tmp   # /tmp tmpfs too small for libsql asm output
TMPDIR="$PWD/target/tmp" cargo test --workspace --all-features
TMPDIR="$PWD/target/tmp" cargo build --release --workspace --features musemaid/login
cp target/release/musemaid target/release/login ~/musemaid-deploy/bin/
```

`--features musemaid/login` is required; without it the daemon has no
Telegram transport and crash-loops.

## Config & login

`musemaid.toml`: `prefix = "-"`, `language = "en"`,
`timezone = "Asia/Tokyo"`, api_id/api_hash, `[proxy] kind = "http"`
addr `hatch-egress-proxy` port 3128 (VM egress is HTTP CONNECT; the
binary bridges SOCKS5->HTTP CONNECT for grammers). See
`musemaid.toml.example`.

Autochangename (per-minute account rename, time suffix always
last) is configured under `[autochangename]` in the same file:
`enabled` (default `false`), `base_name` (default: extracted from
the current profile name), `timezone` (default `"+09:00"`; fixed
offset or IANA name such as `"Asia/Tokyo"`), `template` (default
`"{period}{hour}:{minute} {emoji}"`), and `pause_on_manual`
(default `true`: a manual rename pauses the job instead of being
overwritten, and the base name is re-extracted from the manually
set name). Layout: no `last_name` on the profile means
`first_name = "{base} {suffix}"`; with a `last_name`,
`first_name = base` and `last_name = suffix`. The deploy unit
passes `--autochangename`, which still works as an enable
override — it forces the job on even if `enabled = false` or the
section is absent, while the other `[autochangename]` keys still
apply — so in this deployment the job runs unless the flag is
removed from the unit.

```sh
cd ~/musemaid-deploy
./bin/login --config ./musemaid.toml --session ./data/musemaid.session
# QR default (Settings -> Devices -> Link); --method phone;
# --qr-web local QR page; --password-file <file> background 2FA
# (file deleted after reading). Future logins show device model
# "MuseMaid-Rust"; existing sessions keep their old name.
```

## Keepalive (VM restarts wipe /etc)

1. `echo running > ~/musemaid-deploy/desired-state` (canonical gate;
   `stopped` = ensure leaves it down).
2. Install hooks: copy `deploy/hooks/definitions/*.json` to
   `~/hooks/definitions/`, `deploy/hooks/scripts/*.sh` to
   `~/hooks/scripts/`. `musemaid-ensure` polls every 60s.
3. `ensure.sh` then: runs `install-deps.sh` (pinned fastfetch
   download + Pillow + DejaVu fonts into the deploy dir;
   apt-gets missing curl/python3/coreutils on Debian/Ubuntu),
   restores the sum-inline unit,
   reinstalls toolchain/binaries if missing, checks config+session,
   installs `musemaid.service` to /etc, enables + starts.
   Output `OK` / `REPAIRED` / `STOPPED` / `FAIL ...`; repairs wake
   the main chat.

## systemd hardening

Both units run as root (the Muse VM has no unprivileged user and
the deploy tree/session are root-owned), so they contain root
instead: `ProtectSystem=strict` + `ProtectHome=read-only` with
`ReadWritePaths` limited to what each service writes (daemon:
deploy dir + `~/musemaid`; sum-inline: `data/sum` only),
`PrivateTmp`, empty capability bounding set, `NoNewPrivileges`,
kernel/clock/hostname/cgroup protections, restricted address
families and a syscall denylist. `systemd-analyze security`
exposure: 2.0 OK (was 9.6 UNSAFE). Trade-off: owner `-sh`
inherits the daemon sandbox -- no writes outside the paths
above, no sudo/setuid, namespaces, real devices, ptrace, or JIT
runtimes. Rationale and the escape hatch are commented in each
unit; `ensure.sh` syncs unit changes to /etc on its next run
(sum-inline restarts on change, musemaid applies on next restart).

## -sum (Muse-native)

`-sum` works directly in this Muse deployment (hook +
subagent backend). RichMessage folding needs Premium on the user
account or the inline bot. IPC dir `~/musemaid-deploy/data/sum`
(unit env `MUSEMAID_SUM_DIR`): daemon writes `<id>.request.json`, the
`musemaid-sum` hook wakes a Muse subagent that writes
`<id>.result.json` (+ `<id>.jpg` brief), `sum-inline.service`
(`sum_inline_bot.py`, token `data/sum/bot_token`) delivers the
collapsible RichMessage. No `bot_token` = `-sum` replies
unavailable immediately.
