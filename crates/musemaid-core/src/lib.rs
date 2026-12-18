//! Core building blocks for the MuseMaid Rust rewrite.
//!
//! Phase 1 scope: configuration loading (native TOML + legacy Python
//! `config.yml`), command parsing, and the plugin trait / registry /
//! dispatch layer. No Telegram types live here — `musemaid-telegram` adapts
//! grammers updates into [`plugin::CommandContext`] values so plugins
//! stay testable without a network or a login.

pub mod command;
pub mod config;
pub mod markdown;
pub mod plugin;

pub use command::{parse_any, parse_command, ParsedCommand};
pub use config::{AutoChangeNameConfig, Config, ConfigError, ProxyConfig, ProxyKind};
pub use plugin::{CommandContext, Plugin, PluginOutcome, Registry};
