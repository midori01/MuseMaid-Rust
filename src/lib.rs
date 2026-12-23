pub mod autochangename;
pub mod commands;
pub mod config;
mod context;
mod flood_wait;
pub mod login;
mod markdown;
mod proxy;
pub mod runtime;
pub mod state;
mod telegram;
mod util;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
