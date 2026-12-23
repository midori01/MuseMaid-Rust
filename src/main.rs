use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use musemaid::commands::COMMANDS;
use musemaid::config::Config;
use musemaid::{runtime, VERSION};

const HELP: &str = "\
MuseMaid-Rust, a Telegram userbot

Usage: musemaid [options]

  --run                connect and serve commands; needs a session created
                       by the login binary
  --config <path>      musemaid.toml or a legacy config.yml (default:
                       ./musemaid.toml, else ~/musemaid/data/config.yml)
  --session <path>     session file (default: musemaid.session)
  --state <path>       sudo, alias and avoid state (default: musemaid-state.txt)
  --prefix <p>         prefix of your own commands (default: from the config)
  --sudo-prefix <p>    prefix of sudo users' commands (default: same)
  --proxy <url>        socks5:// or http://[user:pass@]host:port
  --autochangename     show the time in your name, as [autochangename] enabled
  --list-commands      print all commands
  --version            print the version
  --help               print this text

MUSEMAID_API_ID, MUSEMAID_API_HASH, MUSEMAID_PROXY and MUSEMAID_SESSION
override the config.";

#[derive(Default)]
struct Args {
    config: Option<PathBuf>,
    session: Option<PathBuf>,
    state: Option<PathBuf>,
    prefix: Option<String>,
    sudo_prefix: Option<String>,
    proxy: Option<String>,
    autochangename: bool,
    list_commands: bool,
    run: bool,
}

/// `None` if the arguments only asked for information.
fn parse_args(mut argv: impl Iterator<Item = String>) -> Result<Option<Args>> {
    let mut args = Args::default();
    while let Some(arg) = argv.next() {
        let mut value = || argv.next().with_context(|| format!("{arg} requires a value"));
        match arg.as_str() {
            "--config" => args.config = Some(value()?.into()),
            "--session" => args.session = Some(value()?.into()),
            "--state" => args.state = Some(value()?.into()),
            "--prefix" => args.prefix = Some(value()?),
            "--sudo-prefix" => args.sudo_prefix = Some(value()?),
            "--proxy" => args.proxy = Some(value()?),
            "--autochangename" => args.autochangename = true,
            "--list-commands" => args.list_commands = true,
            "--run" => args.run = true,
            "--version" | "-V" => {
                println!("musemaid {VERSION}");
                return Ok(None);
            }
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(None);
            }
            _ => bail!("unknown argument: {arg} (try --help)"),
        }
    }
    Ok(Some(args))
}

fn run() -> Result<()> {
    let Some(args) = parse_args(std::env::args().skip(1))? else {
        return Ok(());
    };
    let (mut config, config_path) = Config::load(args.config.as_deref())?;
    config.autochangename.enabled |= args.autochangename;
    let prefix = args.prefix.unwrap_or_else(|| config.prefix.clone());

    if args.run {
        let env = |name| std::env::var(name).ok().filter(|value| !value.trim().is_empty());
        let options = runtime::Options {
            config_path: config_path.filter(|path| path.extension().is_some_and(|ext| ext == "toml")),
            session: args.session.or(env("MUSEMAID_SESSION").map(PathBuf::from)).unwrap_or("musemaid.session".into()),
            state: args.state.unwrap_or("musemaid-state.txt".into()),
            sudo_prefix: args.sudo_prefix.unwrap_or_else(|| prefix.clone()),
            proxy: args.proxy.or(env("MUSEMAID_PROXY")),
            prefix,
            config,
        };
        return tokio::runtime::Runtime::new()?.block_on(runtime::run(options));
    }
    if args.list_commands {
        for command in COMMANDS {
            println!("{prefix}{:<12} {:<28} {}", command.name, command.permission(), command.description);
        }
        println!("{} commands", COMMANDS.len());
        return Ok(());
    }
    println!("musemaid {VERSION}");
    println!("config: {}", config_path.map_or("built-in defaults".into(), |path| path.display().to_string()));
    println!("  {}", config.summary());
    println!("use --run to serve commands, --help for all options");
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("musemaid: {e:#}");
            ExitCode::FAILURE
        }
    }
}
