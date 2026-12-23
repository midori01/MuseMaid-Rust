# Contributing

- `cargo test` and `cargo clippy --all-targets` must pass.
- A command is a function in `src/commands/` and a line in its table in
  `src/commands/mod.rs`.
- The interface is English, except for the output of `-sum`.
- Never commit credentials, sessions, bot tokens or personal configuration.
