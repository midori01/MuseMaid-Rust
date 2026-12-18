# MuseMaid-Rust

A Telegram userbot in Rust: 9 plugins + built-in modules compiled
into one binary, grammers-based MTProto, command prefix `-`,
English UI. Licensed GPL-3.0-or-later (see Cargo.toml).

**Positioning: it runs on the Muse VM.** The Muse VM is the
canonical home of this source tree (`~/workspace/musemaid-rust`)
and of the running instance (`~/musemaid-deploy`). The Python
version lives on a separate host (kix1); the two never run the same
session. Switching hosts means: stop one, start the other.

## Download (prebuilt binary)

Grab the tarball for your architecture from
[GitHub Releases](https://github.com/midori01/MuseMaid-Rust/releases)
(`linux-x86_64` / `linux-aarch64`, built by GitHub Actions, stripped
`musemaid` + `login` binaries):

```sh
tar xzf musemaid-rust-v0.1.8-linux-x86_64.tar.gz
cd musemaid-rust-v0.1.8-linux-x86_64
cp config.example.toml musemaid.toml   # fill in api_id / api_hash
./login --config musemaid.toml         # QR scan or phone + 2FA
./musemaid --run --config musemaid.toml
```

Runtime dependencies are handled for you: `deploy/install-deps.sh`
(auto-run by `deploy/ensure.sh`) downloads a pinned, sha256-verified
fastfetch into `~/musemaid-deploy/bin/` (for `-sysinfo`), installs
Pillow into `~/musemaid-deploy/python-packages/` (image rendering
for `-x` / `-s`), and fetches DejaVu fonts into
`~/musemaid-deploy/fonts/`. The systemd unit puts the deploy `bin/`
on `PATH` and `python-packages/` on `PYTHONPATH`, so everything
survives VM replacement. The only system prerequisites are
`curl python3 timeout date sh` (present on the Muse VM image; on
Debian/Ubuntu the script apt-gets any that are missing when run as
root or with passwordless sudo).

## Layout

```
crates/
  musemaid-core/      config (TOML + legacy config.yml), command parser,
                 plugin trait / registry / dispatch
  musemaid-plugins/   plugin + built-in logic (dc, ip, sum, dme, …)
  musemaid-telegram/  grammers-client 0.12 adapter, updates -> dispatch
  musemaid/           daemon binary + `login` binary (QR / phone / 2FA)
deploy/          systemd units, ensure script, hook templates,
                 sum-inline bot, config example (see deploy/README.md)
```

Cut on purpose (no runtime plugin system): `.py` plugin hot-load /
apt marketplace, hot reload (`-restart` instead), `-eval`, Web
backend. Plugins are compiled in; changing one means rebuild +
restart.

## Build & test

```sh
export PATH="$HOME/.cargo/bin:$PATH"
export http_proxy=http://hatch-egress-proxy:3128 https_proxy=http://hatch-egress-proxy:3128
mkdir -p target/tmp   # /tmp is a small tmpfs; build temp on disk
TMPDIR="$PWD/target/tmp" cargo test --workspace --all-features
TMPDIR="$PWD/target/tmp" cargo build --release --workspace --features musemaid/login
```

`--features musemaid/login` is **required** for the deployed daemon
binary; without it the binary has no Telegram transport and the
service crash-loops.

## Deploy on the Muse VM

Full detail in [deploy/README.md](deploy/README.md). Short version:

```sh
mkdir -p ~/musemaid-deploy/{bin,data}
cp target/release/musemaid target/release/login ~/musemaid-deploy/bin/
cp deploy/musemaid.toml.example ~/musemaid-deploy/musemaid.toml  # fill api_id/api_hash, chmod 600
cd ~/musemaid-deploy
./bin/login --config ./musemaid.toml --session ./data/musemaid.session
# QR login by default (Telegram -> Settings -> Devices -> Link);
# --method phone for phone+code, --qr-web for a local QR page,
# --password-file for background 2FA input.
echo running > ~/musemaid-deploy/desired-state
~/workspace/musemaid-rust/deploy/ensure.sh
```

The Muse VM restarts often and wipes `/etc` units, so keepalive is
part of the design: a Muse hook (`deploy/hooks/`, install to
`~/hooks/`) polls every 60s and runs `ensure.sh`, which
reinstalls the systemd units (`musemaid.service`,
`sum-inline.service`), auto-installs runtime deps
(fastfetch/Pillow/fonts via `deploy/install-deps.sh`), and
restarts the daemon
whenever `desired-state` says `running`.

## `-sum` (Muse-native)

`-sum [n] [zh|en|ja]` summarizes recent chat messages. This
project is tailor-made for Muse, so `-sum` works directly in
this deployment: the summary is produced by Muse subagents via
the hook below. RichMessage folding delivery needs Telegram
Premium on the user account, or the inline bot handler.

1. the Muse hook + subagent backend (`deploy/hooks/`:
   `musemaid-sum` watches the sum IPC dir
   `~/musemaid-deploy/data/sum` — override with `MUSEMAID_SUM_DIR` —
   and a Muse subagent writes `<id>.result.json` + brief image), and
2. the inline bot handler `sum-inline.service`
   (`deploy/sum_inline_bot.py`, token in `data/sum/bot_token`),
   which delivers the collapsible RichMessage without Premium.

If the inline bot token is missing, `-sum` replies immediately
that it is unavailable instead of hanging.

Public `-sum`: set `sum_public_chat_ids` (or bootstrap with
`sum_public_chat_titles`, exact match; the id is resolved and
logged at startup — then pin the id) to let any non-bot member
of those groups trigger `-sum` there. Only `sum` is opened;
every other command stays owner/sudo-only. Owner-triggered
`-sum` is posted as the owner (inline flow); member-triggered
`-sum` is posted by the bot itself via Bot API (waiting reply,
summary, brief image), so **the bot must be added to that
group** (privacy mode can stay on: the userbot sees the
trigger and fetches history, the bot only posts). Public
requests are capped (`sum_public_max_n`,
default 200), one at a time, with global/per-user cooldowns
(default 300s/900s); excess requests are dropped silently.

## `autochangename`

A background job (not a command) that rewrites the account name
once a minute so it always ends with a rendered time suffix.
Configure it in `musemaid.toml`; every key is optional:

```toml
[autochangename]
enabled = false          # default; see the CLI flag below
# base_name = "Example"  # default: extracted from the current
                         # profile name, trailing time suffix stripped
timezone = "+09:00"      # default; fixed offset ("+09:00", "-05:00")
                         # or IANA name ("Asia/Tokyo"); independent
                         # of the top-level timezone
template = "{period}{hour}:{minute} {emoji}"   # default suffix
pause_on_manual = true   # default; see below
```

Template placeholders: `{period}` (Japanese time-of-day, e.g.
`昼前`), `{hour}` (12-hour, unpadded), `{hour24}` (24-hour,
zero-padded), `{minute}` (zero-padded), `{emoji}` (per-hour
status emoji).

The time suffix is always last, in whichever field is last:

- No `last_name` on the profile:
  `first_name = "{base} {suffix}"`, `last_name` stays empty.
- With a `last_name` on the profile:
  `first_name = base`, `last_name = suffix` (the suffix
  occupies the `last_name` field).

With `pause_on_manual = true` (the default), a manual rename is
not fought: the job pauses instead of overwriting the manually
set name, and the base name is re-extracted from that name
(stripping a trailing rendered time suffix when present).

The `--autochangename` CLI flag still works as an enable
override: passing it forces the job on even when
`enabled = false` or the whole section is absent. It only
overrides `enabled`; `base_name` / `timezone` / `template` /
`pause_on_manual` from the config still apply.

## FloodWait handling

Telegram rate-limits calls with RPC error 420
(`FLOOD_WAIT_<secs>`, `FLOOD_PREMIUM_WAIT_<secs>`,
`SLOWMODE_WAIT_<secs>`). A custom retry policy on the grammers
sender pool (`crates/musemaid-telegram/src/flood_wait.rs`) sleeps
through the stated wait (plus 1s) and re-issues the call, so
every invoke path — command actions, handlers, background jobs,
login — is covered uniformly. Bounds per request: at most 5
retries, a single wait of at most 300s, and at most 600s slept in
total; every retry and give-up is logged to stderr. Waits beyond
the caps propagate to the caller (e.g. `autochangename` backs off
on its own schedule for hour-long profile floods). `PEER_FLOOD`
is a spam restriction rather than a timer and is never retried.

## Acknowledgments

Originally inspired by, and plugin behavior ported from, the Python
[PagerMaid-Pyro](https://github.com/TeamPGM/PagerMaid-Pyro) project.
