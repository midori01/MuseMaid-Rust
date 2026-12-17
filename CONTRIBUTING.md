# Contributing

MuseMaid-Rust is tailor-made for running on the Muse VM; see
README.md and deploy/README.md for positioning and deployment.

- Build: `cargo build --release --workspace --features musemaid/login`
  (the login feature is required for the daemon binary).
- Test: `cargo test --workspace --all-features` — must be green.
- Plugins are compiled in; there is no runtime plugin system.
- UI text is English, except `-sum` output (zh/en/ja by argument).
- Never commit credentials, sessions, bot tokens, or personal
  config. `musemaid.toml`, `*.session`, and `data/` are gitignored.
- Keep deploy/keepalive files in sync: units, ensure.sh, and hook
  templates live in `deploy/` and are the canonical copies.
