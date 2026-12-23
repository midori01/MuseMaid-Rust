# Deployment on the Muse VM

Everything lives in `~/musemaid-deploy`:

```
bin/                        musemaid, login, fastfetch
python-packages/, fonts/    for -s and -x
musemaid.toml               configuration, mode 600
sum-inline.env              MUSEMAID_SUM_OWNER_ID=<your user id>
desired-state               running or stopped
data/                       session and state
data/sum/                   files exchanged for -sum
```

## Setup

The repository is expected at `~/workspace/musemaid-rust`.

```sh
mkdir -p ~/musemaid-deploy/{bin,data}
cd ~/musemaid-deploy
# Put musemaid and login from a release into bin/.
cp ~/workspace/musemaid-rust/config.example.toml musemaid.toml
chmod 600 musemaid.toml    # and fill in api_id and api_hash
./bin/login --config musemaid.toml --session data/musemaid.session
echo running > desired-state
~/workspace/musemaid-rust/deploy/ensure.sh
```

If you have two-factor authentication and no terminal, pass
`--password-file <path>` and write the password there after scanning.

`-update` installs the latest release and restarts.

## Keeping it alive

Restarts of the VM wipe `/etc`, so a hook runs `ensure.sh` every minute. It
installs dependencies, missing binaries and the units, and starts the services
unless `desired-state` says otherwise. It prints `OK`, `REPAIRED`, `STOPPED` or
`FAIL` with details.

Copy `hooks/definitions/*.json` and `hooks/scripts/*.sh` to the same
directories in `~/hooks/`.

The services run as root, for lack of another user, but sandboxed; the units
explain the details. Note that `-sh` runs in the same sandbox.

## -sum

1. MuseMaid writes `data/sum/<id>.request.json`.
2. The hook `musemaid-sum` wakes a Muse subagent, which writes
   `<id>.result.json` and a picture, `<id>.jpg`.
3. `sum-inline.service` runs a bot, `sum_inline_bot.py`, that posts the result
   as a rich message with collapsible sections: through an inline query for
   you, directly for members of public groups.

The bot needs its token in `data/sum/bot_token` and inline mode enabled in
@BotFather. Without the token, `-sum` is unavailable.
