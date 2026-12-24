<p align="center"><img src="assets/musemaid.svg" alt="MuseMaid" width="128"></p>

# MuseMaid-Rust

A Telegram userbot in Rust, built on
[grammers](https://codeberg.org/Lonami/grammers). It is made for the Muse VM
but runs on any Linux machine; only `-sum` needs Muse.

`-help` lists the commands. There are no runtime plugins: all commands are
compiled in.

## Install

Get the archive for your architecture (`linux-x86_64` or `linux-aarch64`) from
the [releases](https://github.com/midori01/MuseMaid-Rust/releases), then:

```sh
tar xzf musemaid-rust-*.tar.gz
cd musemaid-rust-*/
cp config.example.toml musemaid.toml && chmod 600 musemaid.toml
# Fill in api_id and api_hash. Remove [proxy] unless you need one.
./login    # scan the QR code, or use --method phone
./musemaid --run
```

Some commands run other programs: `curl` (`-ip`, `-s`, `-x`, `-update`),
`python3` with Pillow (`-s`, `-x`) and `fastfetch` (`-sysinfo`).
`deploy/install-deps.sh` installs what is missing.

Never run two instances with the same session.

[deploy/README.md](deploy/README.md) covers the Muse VM and `-sum`.

## Configuration

See [config.example.toml](config.example.toml) for all options and
`./musemaid --help` for the command line.

Members of the groups in `sum_public_chat_ids` may use `-sum`. The bot answers
them, so it has to be in the group; its privacy mode can stay on. Summaries are
written one at a time, with a global cooldown and one per user.

`[autochangename]` puts the time into the last name if you have one, else
after the first name. If you rename yourself, it adopts the new name.

If Telegram asks to slow down (`FLOOD_WAIT`), requests wait up to 300 s and
are repeated.

## Build

```sh
cargo test
cargo build --release
```

## License

GPL-3.0-or-later. Inspired by
[PagerMaid-Pyro](https://github.com/TeamPGM/PagerMaid-Pyro), from which many
commands were ported.
