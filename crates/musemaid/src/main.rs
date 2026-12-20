//! MuseMaid-Rust binary.
//!
//! Default build: prints version + config summary + registered
//! plugins and exits (no Telegram login, like Phase 1).
//!
//! With `--features login` (the existing opt-in that links the
//! MTProto stack) `--run` starts the transport runtime: grammers
//! updates -> command dispatch (prefix `~`; Python uses `-`) ->
//! handlers -> result actions. The session file must already be
//! authorized by the `login` binary and is distinct from the
//! Pyrogram session, so both instances can run side by side.

use musemaid_core::Config;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_SESSION: &str = "musemaid.session";
const DEFAULT_STATE: &str = "musemaid-state.txt";

#[derive(Debug, Default)]
struct Args {
    config: Option<PathBuf>,
    session: Option<PathBuf>,
    prefix: Option<String>,
    sudo_prefix: Option<String>,
    proxy: Option<String>,
    state: Option<PathBuf>,
    run: bool,
    list_commands: bool,
    autochangename: bool,
}

fn print_help() {
    println!(
        "musemaid {VERSION} — MuseMaid-Rust\n\
         \n\
         USAGE:\n    musemaid [options]\n\
         \n\
         OPTIONS:\n\
         \x20   --config <path>     musemaid.toml or legacy data/config.yml\n\
         \x20                       (default: ./musemaid.toml, else\n\
         \x20                       ~/musemaid/data/config.yml if present)\n\
         \x20   --run               connect and serve commands (prefix -)\n\
         \x20                       requires --features login build and an\n\
         \x20                       authorized session (see login binary)\n\
         \x20   --session <path>    Rust session file (default: {DEFAULT_SESSION})\n\
         \x20   --prefix <p>        own-command prefix (default: config, -)\n\
         \x20   --sudo-prefix <p>   sudo-command prefix (default: -; Python\n\
         \x20                       parity is / after cutover)\n\
         \x20   --proxy <url>       socks5://[user:pass@]host:port\n\
         \x20   --state <path>      sudo/alias/avoid state file\n\
         \x20                       (default: {DEFAULT_STATE})\n\
         \x20   --autochangename    enable the autochangename background job\n\
         \x20                       (off by default: Python instance owns it)\n\
         \x20   --list-commands     print registered commands and exit\n\
         \x20   --version           print version\n\
         \x20   --help              this text\n\
         \n\
         Credentials: config file, or MUSEMAID_API_ID / MUSEMAID_API_HASH env\n\
         (env wins). MUSEMAID_PROXY / MUSEMAID_SESSION likewise override."
    );
}

fn parse_args(argv: &[String]) -> Result<Option<Args>, String> {
    let mut args = Args::default();
    let mut i = 0;
    let take = |i: &mut usize, flag: &str| -> Result<String, String> {
        *i += 1;
        argv.get(*i)
            .cloned()
            .ok_or_else(|| format!("{flag} requires a value"))
    };
    while i < argv.len() {
        match argv[i].as_str() {
            "--help" | "-h" => return Ok(None),
            "--version" | "-V" => {
                println!("musemaid {VERSION}");
                return Ok(None);
            }
            "--config" => args.config = Some(PathBuf::from(take(&mut i, "--config")?)),
            "--session" => args.session = Some(PathBuf::from(take(&mut i, "--session")?)),
            "--prefix" => args.prefix = Some(take(&mut i, "--prefix")?),
            "--sudo-prefix" => {
                args.sudo_prefix = Some(take(&mut i, "--sudo-prefix")?)
            }
            "--proxy" => args.proxy = Some(take(&mut i, "--proxy")?),
            "--state" => args.state = Some(PathBuf::from(take(&mut i, "--state")?)),
            "--run" => args.run = true,
            "--list-commands" => args.list_commands = true,
            "--autochangename" => args.autochangename = true,
            other => return Err(format!("unknown argument: {other} (try --help)")),
        }
        i += 1;
    }
    Ok(Some(args))
}

fn load_config(explicit: Option<&Path>) -> Result<(Config, String), String> {
    if let Some(path) = explicit {
        let config = load_config_file(path)?;
        return Ok((config, path.display().to_string()));
    }
    let toml = Path::new("musemaid.toml");
    if toml.exists() {
        let config = load_config_file(toml)?;
        return Ok((config, toml.display().to_string()));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let yaml = PathBuf::from(home).join("musemaid/data/config.yml");
        if yaml.exists() {
            let config = load_config_file(&yaml)?;
            return Ok((config, yaml.display().to_string()));
        }
    }
    Ok((Config::default(), "built-in defaults".to_string()))
}

fn load_config_file(path: &Path) -> Result<Config, String> {
    match Config::load_file(path) {
        Ok(config) => Ok(config),
        Err(first) => {
            // The live Python config.yml carries a duplicated
            // top-level key (`log`), which PyYAML tolerates
            // (last wins) but the Rust parser rejects. Retry
            // with earlier duplicates dropped.
            let text = std::fs::read_to_string(path)
                .map_err(|_| format!("failed to load {}: {first}", path.display()))?;
            let deduped = dedupe_top_level_keys(&text);
            if deduped == text {
                return Err(format!("failed to load {}: {first}", path.display()));
            }
            eprintln!(
                "musemaid: {} has duplicate top-level keys; using last value (PyYAML semantics)",
                path.display()
            );
            // Parse in memory: never write credentials to /tmp.
            Config::from_yaml_str(&deduped)
                .map_err(|e| format!("failed to load {}: {e}", path.display()))
        }
    }
}

/// Drop earlier occurrences of duplicated top-level YAML keys
/// (a key block runs until the next unindented key line).
fn dedupe_top_level_keys(text: &str) -> String {
    let mut blocks: Vec<(Option<String>, Vec<&str>)> = Vec::new();
    for line in text.lines() {
        let key = if !line.starts_with(char::is_whitespace)
            && !line.starts_with('#')
            && !line.starts_with('-')
        {
            line.split_once(':')
                .map(|(k, _)| k.trim().to_string())
                .filter(|k| {
                    !k.is_empty()
                        && k.chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_')
                })
        } else {
            None
        };
        match key {
            Some(key) => blocks.push((Some(key), vec![line])),
            None => match blocks.last_mut() {
                Some((_, lines)) => lines.push(line),
                None => blocks.push((None, vec![line])),
            },
        }
    }
    let mut seen: Vec<String> = Vec::new();
    let mut kept: Vec<&Vec<&str>> = Vec::new();
    for (key, lines) in blocks.iter().rev() {
        if let Some(key) = key {
            if seen.contains(key) {
                continue;
            }
            seen.push(key.clone());
        }
        kept.push(lines);
    }
    kept.reverse();
    let mut out = String::new();
    for lines in kept {
        for line in lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The live Python config.yml stores api_id / log_chatid as
/// quoted strings, which musemaid-core's numeric reader skips. Fill
/// still-missing fields by scanning the source file directly
/// (values are never logged).
fn fill_string_typed_fields(config: &mut Config, source: &str) {
    if config.api_id.is_some() && config.log_chat_id.is_some() {
        return;
    }
    let Ok(text) = std::fs::read_to_string(source) else {
        return;
    };
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .trim();
        match key.trim() {
            "api_id" if config.api_id.is_none() => {
                config.api_id = value.parse::<i64>().ok().filter(|v| *v != 0);
            }
            "log_chatid" | "log_chat_id" if config.log_chat_id.is_none() => {
                config.log_chat_id =
                    value.parse::<i64>().ok().filter(|v| *v != 0);
            }
            _ => {}
        }
    }
}

/// Env overrides shared with the login binary.
fn apply_env(config: &mut Config) {
    if let Ok(id) = std::env::var("MUSEMAID_API_ID") {
        if let Ok(id) = id.trim().parse::<i64>() {
            config.api_id = Some(id);
        }
    }
    if let Ok(hash) = std::env::var("MUSEMAID_API_HASH") {
        if !hash.trim().is_empty() {
            config.api_hash = Some(hash);
        }
    }
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut args = match parse_args(&argv) {
        Ok(Some(args)) => args,
        Ok(None) => {
            if argv.iter().any(|a| a == "--help" || a == "-h") {
                print_help();
            }
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let (mut config, source) = match load_config(args.config.as_deref()) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    if args.config.is_none() && source.ends_with(".toml") {
        args.config = Some(PathBuf::from(&source));
    }
    fill_string_typed_fields(&mut config, &source);
    apply_env(&mut config);
    // Prefix is `-` (Python instance on this VM was deleted
    // 2026-12-17; kix1 keeps the Python version).
    let prefix = args.prefix.clone().unwrap_or_else(|| config.prefix.clone());

    if args.run || args.list_commands {
        return run_mode(&args, config, &prefix);
    }

    let registry = musemaid_plugins::default_registry();
    println!("musemaid {VERSION}");
    println!("config: {source}");
    println!("  {}", config.summary());
    println!(
        "plugins ({}): {}",
        registry.len(),
        registry
            .command_names()
            .iter()
            .map(|n| format!("{prefix}{n}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    println!("run with --run (built --features login) to serve commands");
    ExitCode::SUCCESS
}

#[cfg(not(feature = "login"))]
fn run_mode(_args: &Args, _config: Config, _prefix: &str) -> ExitCode {
    eprintln!(
        "this build has no Telegram transport; rebuild with:\n\
         \x20 cargo run -p musemaid --features login -- --run"
    );
    ExitCode::FAILURE
}

#[cfg(any(feature = "login", test))]
fn limit_shell_output(text: &mut String) {
    const LIMIT: usize = 20_000;
    if text.len() > LIMIT {
        text.truncate(text.floor_char_boundary(LIMIT));
        text.push_str("\n[truncated]");
    }
}

#[cfg(any(feature = "login", test))]
fn asset_url<'a>(release: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    let asset = release["assets"]
        .as_array()?
        .iter()
        .find(|a| a["name"] == name)?;
    asset["browser_download_url"].as_str()
}

#[test]
fn truncation_respects_utf8_boundaries() {
    let mut text = "中".repeat(6_667);
    limit_shell_output(&mut text);
    assert_eq!(text, "中".repeat(6_666) + "\n[truncated]");
}

#[test]
fn release_assets_match_exact_names() {
    let release = serde_json::json!({"assets": [
        {"name": "old-app.tar.gz", "browser_download_url": "/old-app.tar.gz"},
        {"name": "app.tar.gz", "browser_download_url": "/app.tar.gz"}
    ]});
    assert_eq!(asset_url(&release, "app.tar.gz"), Some("/app.tar.gz"));
    assert_eq!(asset_url(&release, "app.tar.gz.sha256"), None);
}

#[cfg(feature = "login")]
mod wiring {
    use super::*;
    use musemaid_core::markdown::{
        escape as md_escape, escape_code as md_escape_code,
    };
    use musemaid_core::plugin::BoxFuture;
    use musemaid_plugins::builtins_a::{self, avoid, clock, help, sudo};
    use musemaid_plugins::builtins_b::{self, account, message as msg_mod, prune, status};
    use musemaid_plugins::builtins_c;
    use musemaid_plugins::{autochangename, dc, dme, eatx, ip, nmsl, service, speednext, sum};
    use musemaid_telegram::peer::Peer;
    use musemaid_telegram::runtime::*;
    use musemaid_telegram::session::types::{PeerId, PeerRef};
    use musemaid_telegram::{tl, tokio, Transport};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    // --------------------------------------------------------------
    // Shared state (sudo / permissions / avoid / alias / language)
    // --------------------------------------------------------------

    pub struct SharedState {
        pub sudo: sudo::InMemorySudoStore,
        pub perms: sudo::PermissionEngine,
        pub avoid: avoid::InMemoryAvoidStore,
        pub aliases: help::InMemoryAliasStore,
        pub language: String,
        pub state_path: PathBuf,
    }

    impl SharedState {
        pub fn load(state_path: PathBuf, language: &str) -> Self {
            let mut state = SharedState {
                sudo: Default::default(),
                perms: Default::default(),
                avoid: Default::default(),
                aliases: Default::default(),
                language: language.to_string(),
                state_path,
            };
            if let Ok(text) = std::fs::read_to_string(&state.state_path) {
                for line in text.lines() {
                    let Some((key, value)) = line.split_once('=') else {
                        continue;
                    };
                    match key {
                        "sudo_enabled" => state.sudo.enabled = value == "1",
                        "sudo" => {
                            state.sudo.list = value
                                .split(',')
                                .filter_map(|v| v.trim().parse().ok())
                                .collect()
                        }
                        "role" => {
                            if let Some((u, g)) = value.split_once('\t') {
                                state.perms.roles.push((u.into(), g.into()));
                            }
                        }
                        "policy" => {
                            let parts: Vec<&str> = value.split('\t').collect();
                            if parts.len() == 3 {
                                state.perms.policies.push(sudo::Policy {
                                    subject: parts[0].into(),
                                    object: parts[1].into(),
                                    act: parts[2].into(),
                                });
                            }
                        }
                        "avoid" => {
                            state.avoid.keys.insert(value.to_string());
                        }
                        "alias" => {
                            if let Some((src, dst)) = value.split_once('\t') {
                                state.aliases.map.push((src.into(), dst.into()));
                            }
                        }
                        "language" => state.language = value.to_string(),
                        _ => {}
                    }
                }
            }
            state
        }

        pub fn save(&self) {
            let mut out = String::new();
            out += &format!("sudo_enabled={}\n", u8::from(self.sudo.enabled));
            out += &format!(
                "sudo={}\n",
                self.sudo
                    .list
                    .iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            );
            for (user, group) in &self.perms.roles {
                out += &format!("role={user}\t{group}\n");
            }
            for policy in &self.perms.policies {
                out += &format!(
                    "policy={}\t{}\t{}\n",
                    policy.subject, policy.object, policy.act
                );
            }
            for key in &self.avoid.keys {
                out += &format!("avoid={key}\n");
            }
            for (src, dst) in &self.aliases.map {
                out += &format!("alias={src}\t{dst}\n");
            }
            out += &format!("language={}\n", self.language);
            if let Some(parent) = self.state_path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            let tmp = self.state_path.with_extension("tmp");
            if std::fs::write(&tmp, out).is_ok() {
                let _ = std::fs::rename(&tmp, &self.state_path);
            }
        }

        /// Output language for plugins/builtins without a Lang
        /// table (`en: bool` convention). -sum is exempt: its
        /// default stays zh unless the command says otherwise.
        /// English only (user decision 2026-12-17): ~lang removed,
        /// every command/output is English except -sum (default
        /// zh, zh/en/ja argument). `language` state/config values
        /// are parsed for compatibility and ignored.
        pub fn is_en(&self) -> bool {
            true
        }

        pub fn lang_a(&self) -> builtins_a::Lang {
            builtins_a::Lang::en()
        }

        pub fn lang_b(&self) -> builtins_b::Lang {
            builtins_b::Lang::en()
        }
    }

    pub type Shared = Arc<Mutex<SharedState>>;

    /// Python `sudo_filter` over the builtins permission engine.
    pub struct StateAuthorizer(pub Shared);

    impl SudoAuthorizer for StateAuthorizer {
        fn authorize(&self, sender_id: i64, chat_id: i64, permission: &str) -> bool {
            let state = self.0.lock().unwrap();
            if !state.sudo.enabled {
                return false;
            }
            if state.sudo.list.contains(&sender_id) {
                state
                    .perms
                    .enforce_permission(sender_id, permission)
                    .unwrap_or(false)
            } else if state.sudo.list.contains(&chat_id) {
                state
                    .perms
                    .enforce_permission(chat_id, permission)
                    .unwrap_or(false)
            } else {
                false
            }
        }
    }

    // --------------------------------------------------------------
    // Action conversion from builtins logic crates
    // --------------------------------------------------------------

    fn convert_a(actions: Vec<builtins_a::Action>) -> Vec<Action> {
        actions
            .into_iter()
            .map(|action| match action {
                builtins_a::Action::Edit(text) => Action::Edit(text),
                builtins_a::Action::EditDelete(text) => Action::EditDelete(text),
                builtins_a::Action::EditMarkdownNoPreview(text) => Action::EditMode {
                    text,
                    parse_mode: ParseMode::Markdown,
                    link_preview: false,
                },
                builtins_a::Action::SafeDelete => Action::DeleteCommand,
                builtins_a::Action::Log(text) => Action::Log(text),
                builtins_a::Action::ReadChatHistory(chat_id) => {
                    Action::MarkRead { chat_id }
                }
                builtins_a::Action::ReloadAll => Action::ReloadAll,
            })
            .collect()
    }

    fn convert_b(actions: Vec<builtins_b::Action>) -> Vec<Action> {
        actions
            .into_iter()
            .map(|action| match action {
                builtins_b::Action::Edit(text) => Action::Edit(text),
                builtins_b::Action::EditHtml(text) => Action::EditMode {
                    text,
                    parse_mode: ParseMode::Html,
                    link_preview: true,
                },
                builtins_b::Action::DeleteCommand
                | builtins_b::Action::SafeDeleteCommand => Action::DeleteCommand,
                builtins_b::Action::DeleteMessage { chat_id, message_id } => {
                    Action::DeleteMessages {
                        chat_id,
                        ids: vec![message_id as i32],
                    }
                }
                builtins_b::Action::DeleteMessages { chat_id, ids } => {
                    Action::DeleteMessages {
                        chat_id,
                        ids: ids.iter().map(|id| *id as i32).collect(),
                    }
                }
                builtins_b::Action::Log(text) => Action::Log(text),
                builtins_b::Action::SendMessage {
                    chat_id,
                    text,
                    message_thread_id,
                } => Action::Send {
                    chat_id,
                    text,
                    reply_to_message_id: None,
                    message_thread_id: message_thread_id
                        .and_then(|id| i32::try_from(id).ok()),
                },
                builtins_b::Action::DeleteSentMessage { chat_id, message_id } => {
                    Action::DeleteSentMessage {
                        chat_id,
                        message_id: message_id as i32,
                    }
                }
                builtins_b::Action::ForwardToLog { message_id } => {
                    Action::ForwardToLog {
                        message_id: message_id as i32,
                    }
                }
                builtins_b::Action::Forward {
                    message_id,
                    chat_id,
                    message_thread_id,
                } => Action::Forward {
                    from_chat_id: chat_id,
                    message_id: message_id as i32,
                    to_chat_id: chat_id,
                    message_thread_id: message_thread_id
                        .and_then(|id| i32::try_from(id).ok()),
                },
                builtins_b::Action::Copy {
                    message_id,
                    chat_id,
                    message_thread_id,
                } => Action::Copy {
                    from_chat_id: chat_id,
                    message_id: message_id as i32,
                    to_chat_id: chat_id,
                    message_thread_id: message_thread_id
                        .and_then(|id| i32::try_from(id).ok()),
                },
                builtins_b::Action::SendPhoto {
                    chat_id,
                    photo_path,
                    caption,
                    reply_to_message_id,
                } => Action::SendPhoto {
                    chat_id,
                    photo_path: PathBuf::from(photo_path),
                    caption,
                    reply_to_message_id: reply_to_message_id.map(|id| id as i32),
                },
                builtins_b::Action::RemoveFile(path) => {
                    Action::RemoveFile(PathBuf::from(path))
                }
                builtins_b::Action::SleepSecs(secs) => Action::SleepSecs(secs),
            })
            .collect()
    }

    fn edit(text: impl Into<String>) -> Vec<Action> {
        vec![Action::Edit(text.into())]
    }

    fn now_unix() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default()
    }

    /// Run a shell command, stdout+stderr stripped (Python
    /// `musemaid.utils.execute`).
    fn shell_output(command: &str) -> Result<String, String> {
        // 30s cap: a hung command (fastfetch module, ~sh) must
        // not wedge the handler forever.
        // curl only honours lowercase http_proxy for http:// URLs;
        // the unit sets uppercase, so fill in lowercase defaults
        // (egress proxy) when absent — `-sh curl ip-api.com` must
        // not hit the proxy as a plain HTTP/0.9 request.
        let mut cmd = std::process::Command::new("timeout");
        cmd.arg("30").arg("sh").arg("-c").arg(command);
        cmd.stdin(std::process::Stdio::null());
        for k in ["MUSEMAID_API_HASH","MUSEMAID_API_ID","MUSEMAID_PROXY"] { cmd.env_remove(k); }
        cmd.env("TERM", "dumb").env("NO_COLOR", "1").env("CLICOLOR", "0");
        for (lower, upper) in [
            ("http_proxy", "HTTP_PROXY"),
            ("https_proxy", "HTTPS_PROXY"),
        ] {
            if std::env::var_os(lower).is_none() {
                let value = std::env::var(upper)
                    .unwrap_or_else(|_| "http://hatch-egress-proxy:3128".into());
                cmd.env(lower, value);
            }
        }
        let out = cmd
            .output()
            .map_err(|e| e.to_string())?;
        let mut text = String::from_utf8_lossy(&out.stdout).to_string();
        text += &String::from_utf8_lossy(&out.stderr);
        limit_shell_output(&mut text);
        Ok(text.trim().to_string())
    }

    async fn shell_output_async(command: String) -> Result<String, String> {
        tokio::task::spawn_blocking(move || shell_output(&command))
            .await
            .map_err(|e| e.to_string())?
    }

    /// `-update`: download the latest GitHub release binary for
    /// this arch, verify its sha256, atomically replace the
    /// running binary (+ `login` sibling), smoke-test, roll back
    /// on any failure. Returns (tag, updated).
    fn self_update(force: bool) -> Result<(String, bool), String> {
        let arch = if cfg!(target_arch = "aarch64") {
            "aarch64"
        } else {
            "x86_64"
        };
        let run = |cmd: &str| -> Result<String, String> {
            let out = std::process::Command::new("timeout")
                .arg("180")
                .arg("sh")
                .arg("-c")
                .arg(cmd)
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(String::from_utf8_lossy(&out.stdout).to_string())
            } else {
                Err(format!(
                    "{cmd}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        };
        let api = run(
            "curl -fsSL -H 'Accept: application/vnd.github+json' \
             https://api.github.com/repos/midori01/MuseMaid-Rust/releases/latest",
        )?;
        let release: serde_json::Value = serde_json::from_str(&api).map_err(|e| e.to_string())?;
        let tag = release["tag_name"]
            .as_str()
            .ok_or("no tag_name in release")?
            .to_owned();
        if !force && tag.trim_start_matches('v') == VERSION {
            return Ok((tag, false));
        }
        let asset = format!("musemaid-rust-{tag}-linux-{arch}.tar.gz");
        let tar_url = asset_url(&release, &asset).ok_or_else(|| format!("no asset {asset}"))?;
        let sha_url = asset_url(&release, &format!("{asset}.sha256"));
        let tmp = std::env::temp_dir().join(format!("musemaid-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let result = (|| -> Result<(), String> {
            run(&format!(
                "curl -fsSL -o '{}/{asset}' '{tar_url}'",
                tmp.display()
            ))?;
            if let Some(sha_url) = sha_url {
                run(&format!(
                    "curl -fsSL -o '{}/{asset}.sha256' '{sha_url}' && \
                     cd '{}' && sha256sum -c '{asset}.sha256'",
                    tmp.display(),
                    tmp.display()
                ))?;
            }
            // --no-same-owner: the daemon runs as root with an
            // empty CapabilityBoundingSet (no CAP_CHOWN), where
            // GNU tar defaults to preserving the tarball's
            // uid/gid and fails with "Cannot change ownership".
            run(&format!(
                "tar --no-same-owner -xzf '{}/{asset}' -C '{}'",
                tmp.display(),
                tmp.display()
            ))?;
            let pkg = tmp.join(format!("musemaid-rust-{tag}-linux-{arch}"));
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let dir = exe.parent().ok_or("no exe dir")?.to_path_buf();
            // Smoke-test before touching the live binary.
            run(&format!("chmod +x '{}/musemaid' '{}/login' && '{}/musemaid' --version", pkg.display(), pkg.display(), pkg.display()))?;
            for name in ["musemaid", "login"] {
                let live = dir.join(name);
                let backup = dir.join(format!("{name}.bak"));
                if live.exists() {
                    std::fs::copy(&live, &backup).map_err(|e| e.to_string())?;
                }
                let staged = dir.join(format!(".{name}.new"));
                std::fs::copy(pkg.join(name), &staged).map_err(|e| e.to_string())?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(
                        &staged,
                        std::fs::Permissions::from_mode(0o755),
                    )
                    .map_err(|e| e.to_string())?;
                }
                std::fs::rename(&staged, &live).map_err(|e| {
                    // Roll back this file.
                    let _ = std::fs::copy(&backup, &live);
                    e.to_string()
                })?;
            }
            // Post-swap smoke test; roll back both on failure.
            if run(&format!("'{}' --version", exe.display())).is_err() {
                for name in ["musemaid", "login"] {
                    let _ = std::fs::copy(
                        dir.join(format!("{name}.bak")),
                        dir.join(name),
                    );
                }
                return Err("new binary failed smoke test, rolled back".into());
            }
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&tmp);
        result.map(|_| (tag, true))
    }

    fn handler<F>(f: F) -> Arc<dyn CommandHandler>
    where
        F: for<'a> Fn(&'a Invocation, &'a Transport) -> BoxFuture<'a, Vec<Action>>
            + Send
            + Sync
            + 'static,
    {
        Arc::new(FnHandler(f))
    }

    fn meta(
        name: &'static str,
        description: impl Into<String>,
        parameters: &str,
        need_admin: bool,
        is_plugin: bool,
    ) -> CommandMeta {
        let mut meta = CommandMeta::new(name, description)
            .parameters(parameters.to_string())
            .need_admin(need_admin);
        if !is_plugin {
            meta = meta.builtin();
        }
        meta
    }

    /// Commands cut by user decision (2026-12-17): Web backend,
    /// .py hot-load/apt marketplace, -reload hot reload, -eval.
    fn cut_stub(
        name: &'static str,
        description: &str,
        hint_zh: &str,
        hint_en: &str,
        state: &Shared,
    ) -> (CommandMeta, Arc<dyn CommandHandler>) {
        let state = state.clone();
        let (hint_zh, hint_en) = (hint_zh.to_string(), hint_en.to_string());
        let text = move || {
            if state.lock().unwrap().is_en() {
                format!("-{name} has been removed (not supported in the Rust version): {hint_en}")
            } else {
                format!("-{name} 已移除（Rust 版不再支持）：{hint_zh}")
            }
        };
        (
            meta(name, description.to_string(), "", true, false).hidden(),
            handler(move |_inv, _tp| {
                let text = text();
                Box::pin(async move { edit(text) })
            }),
        )
    }

    struct MapPeerResolver(std::collections::HashMap<i64, String>);
    impl sudo::PeerResolver for MapPeerResolver {
        fn resolve(&self, id: i64) -> Result<sudo::PeerInfo, ()> {
            Ok(sudo::PeerInfo {
                display: self
                    .0
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("[{id}](tg://user?id={id})")),
                is_deleted: false,
            })
        }
    }

    struct DateTzResolver;
    impl clock::TzOffset for DateTzResolver {
        fn offset_seconds(&self, tz_name: &str, _unix_seconds: i64) -> Option<i32> {
            // System zoneinfo via `date +%z` (e.g. +0900).
            let out = std::process::Command::new("date")
                .env("TZ", tz_name)
                .arg("+%z")
                .output()
                .ok()?;
            let text = String::from_utf8_lossy(&out.stdout);
            let text = text.trim();
            if text.len() != 5 {
                return None;
            }
            let sign = if text.starts_with('-') { -1 } else { 1 };
            let hours: i32 = text[1..3].parse().ok()?;
            let minutes: i32 = text[3..5].parse().ok()?;
            Some(sign * (hours * 3600 + minutes * 60))
        }
    }

    fn local_offset_seconds() -> i32 {
        use clock::TzOffset as _;
        DateTzResolver
            .offset_seconds(
                &std::env::var("TZ").unwrap_or_else(|_| "Asia/Tokyo".into()),
                now_unix(),
            )
            .unwrap_or(9 * 3600)
    }

    // --------------------------------------------------------------
    // Registry construction
    // --------------------------------------------------------------

    pub struct RegistryBundle {
        pub registry: CommandRegistry,
    }

    pub fn build_registry(
        state: &Shared,
        config: &Config,
        prefix: &str,
        started: Instant,
    ) -> RegistryBundle {
        let mut r = CommandRegistry::new();
        let help_entries: Arc<Mutex<Vec<help::HelpEntry>>> =
            Arc::new(Mutex::new(Vec::new()));
        let lang_a = state.lock().unwrap().lang_a();
        let lang_b = state.lock().unwrap().lang_b();

        register_plugins(&mut r, state, config);
        register_builtins_a(&mut r, state, prefix, &help_entries, lang_a);
        register_builtins_b(&mut r, state, lang_b, started);
        register_builtins_c(&mut r, state);

        // Help entries + permission universe from final registry.
        {
            let entries: Vec<help::HelpEntry> = r
                .entries()
                .iter()
                .filter(|entry| !entry.meta.hidden)
                .map(|entry| help::HelpEntry {
                    command: entry.meta.name.to_string(),
                    description: entry.meta.description.clone(),
                    parameters: entry.meta.parameters.clone(),
                    permission: entry.meta.permission_name(),
                    use_text: help::build_use_text(
                        lang_a,
                        prefix,
                        entry.meta.name,
                        &entry.meta.parameters,
                        &entry.meta.permission_name(),
                        &entry.meta.description,
                    ),
                })
                .collect();
            *help_entries.lock().unwrap() = entries;
            let mut guard = state.lock().unwrap();
            guard.perms.all_permissions = r
                .entries()
                .iter()
                .map(|entry| sudo::Permission::new(&entry.meta.permission_name()))
                .collect();
        }
        RegistryBundle { registry: r }
    }

    fn register_builtins_a(
        r: &mut CommandRegistry,
        state: &Shared,
        prefix: &str,
        help_entries: &Arc<Mutex<Vec<help::HelpEntry>>>,
        lang: builtins_a::Lang,
    ) {
        // ~sudo (need_admin)
        {
            let state = state.clone();
            r.register(
                meta("sudo", lang.get("sudo_des"), sudo::PARAMETERS, true, false),
                handler(move |inv, _tp| {
                    let state = state.clone();
                    let inv = inv.clone();
                    Box::pin(async move {
                        let mut displays = std::collections::HashMap::new();
                        if let Some(reply) = &inv.reply {
                            if let Some(id) = reply.sender_id {
                                let name = match (&reply.sender_first_name, &reply.sender_chat_title) {
                                    (Some(first), _) => first.clone(),
                                    (_, Some(title)) => title.clone(),
                                    _ => id.to_string(),
                                };
                                displays.insert(id, md_escape(&name));
                            }
                        }
                        let reply_target = inv
                            .reply
                            .as_ref()
                            .and_then(|reply| reply.sender_id);
                        let mut guard = state.lock().unwrap();
                        let lang = guard.lang_a();
                        // Split the guard into disjoint field borrows.
                        let SharedState { sudo: store, perms, .. } = &mut *guard;
                        let result = sudo::handle(
                            store,
                            perms,
                            &MapPeerResolver(displays),
                            lang,
                            sudo::SudoContext {
                                chat_id: inv.chat_id,
                                reply_target_id: reply_target,
                            },
                            &inv.command.args,
                        );
                        drop(guard);
                        state.lock().unwrap().save();
                        match result {
                            Ok(actions) => convert_a(actions),
                            Err(e) => edit(format!("sudo: {}", md_escape(&e.to_string()))),
                        }
                    })
                }),
            );
        }
        // ~ghost / ~deny
        for (name, kind, need_admin, desc_key) in [
            ("ghost", avoid::AvoidKind::Ghost, false, "ghost_des"),
            ("deny", avoid::AvoidKind::Deny, true, "deny_des"),
        ] {
            let state = state.clone();
            r.register(
                meta(name, lang.get(desc_key), avoid::PARAMETERS, need_admin, false),
                handler(move |inv, _tp| {
                    let state = state.clone();
                    let inv = inv.clone();
                    Box::pin(async move {
                        let actions = {
                            let mut guard = state.lock().unwrap();
                            let lang = guard.lang_a();
                            avoid::handle(
                                &mut guard.avoid,
                                lang,
                                kind,
                                inv.chat_id,
                                inv.self_id,
                                &inv.command.args,
                            )
                        };
                        state.lock().unwrap().save();
                        convert_a(actions)
                    })
                }),
            );
        }
        // ~time
        {
            let region = std::env::var("MUSEMAID_REGION").unwrap_or_default();
            r.register(
                meta("time", lang.get("time_des"), lang.get("time_parameters"), false, false),
                handler(move |inv, _tp| {
                    let region = region.clone();
                    let args = inv.command.args.clone();
                    Box::pin(async move {
                        let config = clock::ClockConfig {
                            region,
                            ..Default::default()
                        };
                        match clock::handle(
                            &config,
                            lang,
                            &DateTzResolver,
                            now_unix(),
                            local_offset_seconds(),
                            &args,
                        ) {
                            Ok(actions) => convert_a(actions),
                            Err(e) => edit(format!("time: {}", md_escape(&format!("{e:?}")))),
                        }
                    })
                }),
            );
        }
        // -help / ~help_raw
        for (name, raw) in [("help", false), ("help_raw", true)] {
            let state = state.clone();
            let help_entries = help_entries.clone();
            let prefix = prefix.to_string();
            r.register(
                meta(name, lang.get("help_des"), "<command>", false, false),
                handler(move |inv, _tp| {
                    let state = state.clone();
                    let help_entries = help_entries.clone();
                    let prefix = prefix.clone();
                    let inv = inv.clone();
                    Box::pin(async move {
                        let entries = help_entries.lock().unwrap().clone();
                        let guard = state.lock().unwrap();
                        let lang = guard.lang_a();
                        let sudo_uid = if guard.sudo.list.contains(&inv.sender_id) {
                            inv.sender_id
                        } else {
                            inv.chat_id
                        };
                        let ctx = help::HelpContext {
                            from_self: inv.is_self,
                            sudo_uid,
                        };
                        let actions = if raw {
                            help::handle_help_raw(
                                &entries,
                                &guard.perms,
                                ctx,
                                lang,
                                &prefix,
                                &inv.command.raw_args,
                            )
                        } else {
                            help::handle_help(
                                &entries,
                                &guard.perms,
                                ctx,
                                lang,
                                &prefix,
                                &inv.command.raw_args,
                            )
                        };
                        convert_a(actions)
                    })
                }),
            );
        }
        // ~alias (need_admin)
        {
            let state = state.clone();
            let help_entries = help_entries.clone();
            r.register(
                meta("alias", lang.get("alias_des"), help::ALIAS_PARAMETERS, true, false),
                handler(move |inv, _tp| {
                    let state = state.clone();
                    let help_entries = help_entries.clone();
                    let args = inv.command.args.clone();
                    Box::pin(async move {
                        let entries = help_entries.lock().unwrap().clone();
                        let actions = {
                            let mut guard = state.lock().unwrap();
                            let lang = guard.lang_a();
                            help::handle_alias(
                                &mut guard.aliases,
                                &entries,
                                lang,
                                &args,
                            )
                        };
                        state.lock().unwrap().save();
                        convert_a(actions)
                    })
                }),
            );
        }
    }

    // --------------------------------------------------------------
    // builtins_b: status / prune / account / message
    // --------------------------------------------------------------

    async fn fetch_history(
        tp: &Transport,
        peer: PeerRef,
        limit: usize,
        self_id: i64,
    ) -> Vec<prune::PruneMsg> {
        let mut iter = tp.client().iter_messages(peer).limit(limit);
        let mut out = Vec::new();
        while let Ok(Some(msg)) = iter.next().await {
            out.push(prune_msg(&msg, self_id));
        }
        out
    }

    fn prune_msg(msg: &musemaid_telegram::message::Message, self_id: i64) -> prune::PruneMsg {
        let from_user_id = msg
            .sender_id()
            .filter(|id| id.kind() == musemaid_telegram::session::types::PeerKind::User)
            .and_then(|id| id.bare_id());
        prune::PruneMsg {
            id: msg.id() as i64,
            // Normalized: a top-level topic message's header
            // points at the topic root, which must not enter
            // the collector's delete list.
            reply_to_id: musemaid_telegram::reply_to_message_id_of(msg)
                .map(|id| id as i64),
            from_user_id,
            from_is_self: from_user_id == Some(self_id) || msg.outgoing(),
        }
    }

    /// Raw TL message reduced for the prune collectors, with the
    /// same topic-root reply normalization as `prune_msg`.
    fn raw_prune_msg(m: &tl::types::Message, self_id: i64) -> prune::PruneMsg {
        let from_user_id = match &m.from_id {
            Some(tl::enums::Peer::User(u)) => Some(u.user_id),
            _ => None,
        };
        let reply_to_id = match &m.reply_to {
            Some(tl::enums::MessageReplyHeader::Header(h)) => {
                let thread = h.reply_to_top_id.or(if h.forum_topic {
                    h.reply_to_msg_id
                } else {
                    None
                });
                if h.forum_topic && h.reply_to_msg_id.is_some() && h.reply_to_msg_id == thread {
                    None
                } else {
                    h.reply_to_msg_id
                }
            }
            _ => None,
        };
        prune::PruneMsg {
            id: m.id as i64,
            reply_to_id: reply_to_id.map(|id| id as i64),
            from_user_id,
            from_is_self: m.out || from_user_id == Some(self_id),
        }
    }

    /// Python `get_discussion_replies(chat, topic_id, limit=…)`:
    /// a forum topic is the message thread of its root service
    /// message, fetched with `messages.getReplies`, newest
    /// first. Without this, `-prune` in a topic scanned the
    /// whole chat and could delete other topics' messages in
    /// the id range.
    async fn fetch_discussion_replies(
        tp: &Transport,
        peer: PeerRef,
        topic_id: i32,
        limit: usize,
        self_id: i64,
    ) -> Vec<prune::PruneMsg> {
        let mut out = Vec::new();
        let mut offset_id = 0;
        while out.len() < limit {
            let page = (limit - out.len()).min(100) as i32;
            let result = tp
                .client()
                .invoke(&tl::functions::messages::GetReplies {
                    peer: peer.into(),
                    msg_id: topic_id,
                    offset_id,
                    offset_date: 0,
                    add_offset: 0,
                    limit: page,
                    max_id: 0,
                    min_id: 0,
                    hash: 0,
                })
                .await;
            let messages = match result {
                Ok(tl::enums::messages::Messages::Messages(m)) => m.messages,
                Ok(tl::enums::messages::Messages::Slice(m)) => m.messages,
                Ok(tl::enums::messages::Messages::ChannelMessages(m)) => m.messages,
                Ok(_) => Vec::new(),
                Err(e) => {
                    eprintln!("musemaid: get_discussion_replies failed: {e}");
                    break;
                }
            };
            if messages.is_empty() {
                break;
            }
            let mut last_id = offset_id;
            for raw in &messages {
                if let tl::enums::Message::Message(m) = raw {
                    last_id = m.id;
                    out.push(raw_prune_msg(m, self_id));
                }
            }
            if last_id == offset_id {
                break;
            }
            offset_id = last_id;
        }
        out.truncate(limit);
        out
    }

    /// `messages.search` with from_id/min_id, which grammers'
    /// SearchIter builder does not expose; paginate manually.
    async fn search_messages(
        tp: &Transport,
        peer: PeerRef,
        from: Option<PeerRef>,
        min_id: i32,
        self_id: i64,
        cap: usize,
    ) -> Vec<prune::PruneMsg> {
        let mut out = Vec::new();
        let mut offset_id = 0;
        loop {
            let result = tp
                .client()
                .invoke(&tl::functions::messages::Search {
                    peer: peer.into(),
                    q: String::new(),
                    from_id: from.map(|p| p.into()),
                    saved_peer_id: None,
                    saved_reaction: None,
                    top_msg_id: None,
                    filter: tl::enums::MessagesFilter::InputMessagesFilterEmpty,
                    min_date: 0,
                    max_date: 0,
                    offset_id,
                    add_offset: 0,
                    limit: 100,
                    max_id: 0,
                    min_id,
                    hash: 0,
                })
                .await;
            let messages = match result {
                Ok(tl::enums::messages::Messages::Messages(m)) => m.messages,
                Ok(tl::enums::messages::Messages::Slice(m)) => m.messages,
                Ok(tl::enums::messages::Messages::ChannelMessages(m)) => m.messages,
                Ok(_) => Vec::new(),
                Err(e) => {
                    eprintln!("musemaid: search_messages failed: {e}");
                    break;
                }
            };
            if messages.is_empty() {
                break;
            }
            let mut last_id = offset_id;
            for raw in &messages {
                if let tl::enums::Message::Message(m) = raw {
                    last_id = m.id;
                    out.push(raw_prune_msg(m, self_id));
                }
            }
            if out.len() >= cap || last_id == offset_id {
                break;
            }
            offset_id = last_id;
        }
        out.truncate(cap);
        out
    }

    /// Recording PruneStore over prefetched data: the logic crate
    /// both "executes" through the store and returns the action
    /// list; we execute the returned actions for real.
    struct PrefetchedPruneStore {
        history: Vec<prune::PruneMsg>,
        search: Vec<prune::PruneMsg>,
    }

    impl prune::PruneStore for PrefetchedPruneStore {
        fn history(
            &mut self,
            _chat_id: i64,
            _source: prune::HistorySource,
            limit: Option<i64>,
        ) -> Vec<prune::PruneMsg> {
            let mut history = self.history.clone();
            if let Some(limit) = limit {
                history.truncate(limit.max(0) as usize);
            }
            history
        }
        fn search(
            &mut self,
            _chat_id: i64,
            _from_user: Option<i64>,
            _min_id: i64,
        ) -> Vec<prune::PruneMsg> {
            self.search.clone()
        }
        fn delete_messages(&mut self, _chat_id: i64, _ids: &[i64]) {}
        fn delete_command(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn send_message(
            &mut self,
            _chat_id: i64,
            _text: &str,
            _message_thread_id: Option<i64>,
        ) -> i64 {
            0 // executor: DeleteSentMessage id 0 = last sent
        }
        fn delete_sent(&mut self, _chat_id: i64, _message_id: i64) {}
        fn delete_target(
            &mut self,
            _chat_id: i64,
            _message_id: i64,
        ) -> Result<(), String> {
            Ok(())
        }
        fn log(&mut self, _text: &str) {}
        fn sleep_secs(&mut self, _secs: u64) {}
    }

    fn register_builtins_b(
        r: &mut CommandRegistry,
        state: &Shared,
        lang: builtins_b::Lang,
        started: Instant,
    ) {
        // ~sysinfo
        r.register(
            meta("sysinfo", lang.get("sysinfo_des"), "", false, false),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    let _ = tp
                        .edit_or_reply(
                            &inv,
                            lang.get("sysinfo_loading"),
                            ParseMode::Markdown,
                            true,
                        )
                        .await;
                    let plan = status::sysinfo_plan(
                        status::which("fastfetch"),
                        status::python_platform(),
                        status::which("neofetch"),
                    );
                    match plan {
                        status::SysinfoPlan::RunCommand(cmd) => {
                            let result = shell_output_async(cmd.to_string())
                                .await
                                .unwrap_or_default();
                            convert_b(vec![status::sysinfo_result_edit(&result)])
                        }
                        status::SysinfoPlan::WindowsNeofetch => {
                            edit(lang.get("sysinfo_not_found"))
                        }
                        status::SysinfoPlan::NotFound => {
                            convert_b(vec![status::sysinfo_result_edit(
                                lang.get("sysinfo_not_found"),
                            )])
                        }
                    }
                })
            }),
        );
        // ~status
        r.register(
            meta("status", lang.get("status_des"), "", false, false),
            handler(move |_inv, _tp| {
                Box::pin(async move {
                    let uptime = started.elapsed().as_secs() as i64;
                    let data = tokio::task::spawn_blocking(move || {
                        status::gather_status(
                            env!("CARGO_PKG_VERSION"),
                            uptime,
                            "%m/%d %H:%M",
                        )
                    })
                    .await
                    .unwrap();
                    let host = status::gather_host_info("Rust", "grammers 0.12");
                    edit(status::format_status(lang, &host, &data))
                })
            }),
        );
        // ~stats
        r.register(
            meta("stats", lang.get("stats_des"), "", false, false),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    let _ = tp
                        .edit_or_reply(
                            &inv,
                            lang.get("stats_loading"),
                            ParseMode::Markdown,
                            true,
                        )
                        .await;
                    let mut kinds = Vec::new();
                    let mut dialogs = tp.client().iter_dialogs();
                    while let Ok(Some(dialog)) = dialogs.next().await {
                        kinds.push(match dialog.peer() {
                            Peer::User(user) => {
                                if user.is_bot() {
                                    status::ChatKind::Bot
                                } else {
                                    status::ChatKind::Private
                                }
                            }
                            Peer::Group(group) => {
                                if group.is_megagroup() {
                                    status::ChatKind::Supergroup
                                } else {
                                    status::ChatKind::Group
                                }
                            }
                            Peer::Channel(_) => status::ChatKind::Channel,
                            _ => status::ChatKind::Other,
                        });
                    }
                    edit(status::format_stats(lang, &status::tally_dialogs(kinds)))
                })
            }),
        );
        // ~pingdc
        r.register(
            meta("pingdc", lang.get("pingdc_des"), "", false, false),
            handler(move |_inv, _tp| {
                Box::pin(async move {
                    // TCP connect timing to DC:443 — ICMP ping is
                    // not permitted in this VM (no CAP_NET_RAW) and
                    // reported fake 0ms for every DC.
                    let data: [String; 5] = tokio::task::spawn_blocking(|| {
                        let mut data: [String; 5] = Default::default();
                        for (i, (_, ip)) in status::DC_IPS.iter().enumerate() {
                            let addr = format!("{ip}:443");
                            let t0 = Instant::now();
                            let ok = addr
                                .parse::<std::net::SocketAddr>()
                                .ok()
                                .and_then(|a| {
                                    std::net::TcpStream::connect_timeout(
                                        &a,
                                        Duration::from_secs(2),
                                    )
                                    .ok()
                                })
                                .is_some();
                            data[i] = if ok {
                                format!("{:.1}", t0.elapsed().as_secs_f64() * 1000.0)
                            } else {
                                "0".to_string()
                            };
                        }
                        data
                    })
                    .await
                    .unwrap_or_default();
                    edit(status::format_pingdc(lang, &data))
                })
            }),
        );
        // ~ping
        r.register(
            meta("ping", lang.get("ping_des"), "", false, false),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    let t0 = Instant::now();
                    let _ = tp
                        .edit_or_reply(
                            &inv,
                            status::PING_FIRST_EDIT,
                            ParseMode::Markdown,
                            true,
                        )
                        .await;
                    let micros = t0.elapsed().as_micros() as u64;
                    let ms = status::ping_duration_ms(micros);
                    edit(status::format_ping(ms, ms))
                })
            }),
        );
        // ~prune (need_admin)
        r.register(
            meta("prune", lang.get("prune_des"), "", true, false),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    let reply_id = inv.reply_to_message_id.map(|id| id as i64);
                    let plan = match prune::plan_prune(
                        lang,
                        inv.message_id as i64,
                        reply_id,
                        inv.thread_id.map(|id| id as i64),
                    ) {
                        Ok(plan) => plan,
                        Err(action) => return convert_b(vec![action]),
                    };
                    // In a forum topic, prune only that topic's
                    // thread; plain chat history would sweep in
                    // other topics' messages in the id range.
                    let history = match plan.source {
                        prune::HistorySource::DiscussionReplies { topic_id } => {
                            fetch_discussion_replies(
                                &tp,
                                inv.chat_peer,
                                topic_id as i32,
                                plan.limit.max(0) as usize,
                                inv.self_id,
                            )
                            .await
                        }
                        prune::HistorySource::ChatHistory => {
                            fetch_history(
                                &tp,
                                inv.chat_peer,
                                plan.limit.max(0) as usize,
                                inv.self_id,
                            )
                            .await
                        }
                    };
                    let mut store = PrefetchedPruneStore {
                        history,
                        search: Vec::new(),
                    };
                    convert_b(prune::run_prune(
                        &mut store,
                        lang,
                        inv.chat_id,
                        inv.message_id as i64,
                        reply_id,
                        inv.thread_id.map(|id| id as i64),
                        inv.thread_id.map(|id| id as i64),
                    ))
                })
            }),
        );
        // ~selfprune / ~yourprune (need_admin)
        for name in ["selfprune", "yourprune"] {
            let desc_key = if name == "selfprune" { "sp_des" } else { "yp_des" };
            r.register(
                meta(name, lang.get(desc_key), lang.get("sp_parameters"), true, false),
                handler(move |inv, tp| {
                    let inv = inv.clone();
                    let tp = tp.clone();
                    Box::pin(async move {
                        let history =
                            fetch_history(&tp, inv.chat_peer, 100, inv.self_id).await;
                        if name == "selfprune" {
                            let offset = inv
                                .reply_to_message_id
                                .map(|id| id as i64)
                                .unwrap_or(0);
                            let search = search_messages(
                                &tp,
                                inv.chat_peer,
                                Some(PeerId::self_user().to_ambient_ref()),
                                offset as i32,
                                inv.self_id,
                                10_000,
                            )
                            .await;
                            let mut store =
                                PrefetchedPruneStore { history, search };
                            match prune::run_selfprune(
                                &mut store,
                                lang,
                                inv.chat_id,
                                &inv.command.args,
                                inv.message_id as i64,
                                inv.reply_to_message_id.map(|id| id as i64),
                                inv.thread_id.map(|id| id as i64),
                            ) {
                                Ok(actions) => convert_b(actions),
                                Err(e) => edit(format!("selfprune: {}", md_escape(&e.to_string()))),
                            }
                        } else {
                            let reply_from = inv.reply.as_ref().map(|reply| {
                                if reply.sender_is_chat {
                                    None
                                } else {
                                    reply.sender_id
                                }
                            });
                            let target = reply_from.flatten();
                            let search = match target {
                                Some(target_id) => {
                                    let from = PeerId::user(target_id)
                                        .map(|id| id.to_ambient_ref());
                                    search_messages(
                                        &tp,
                                        inv.chat_peer,
                                        from,
                                        0,
                                        inv.self_id,
                                        10_000,
                                    )
                                    .await
                                }
                                None => Vec::new(),
                            };
                            let mut store =
                                PrefetchedPruneStore { history, search };
                            convert_b(prune::run_yourprune(
                                &mut store,
                                lang,
                                inv.chat_id,
                                &inv.command.args,
                                reply_from,
                                inv.thread_id.map(|id| id as i64),
                            ))
                        }
                    })
                }),
            );
        }
        // ~del (need_admin)
        r.register(
            meta("del", lang.get("del_des"), "", true, false),
            handler(move |inv, _tp| {
                let inv = inv.clone();
                Box::pin(async move {
                    let mut store = PrefetchedPruneStore {
                        history: Vec::new(),
                        search: Vec::new(),
                    };
                    convert_b(prune::run_del(
                        &mut store,
                        lang,
                        inv.chat_id,
                        inv.reply_to_message_id.map(|id| id as i64),
                    ))
                })
            }),
        );
        register_account(r, lang);
        register_message_cmds(r, state, lang);
    }

    fn user_profile(user: &musemaid_telegram::peer::User) -> account::UserProfile {
        account::UserProfile {
            id: user.id().bare_id().unwrap_or_default(),
            is_bot: user.is_bot(),
            username: user.username().map(str::to_string),
            first_name: user.first_name().map(str::to_string),
            last_name: user.last_name().map(str::to_string),
            is_verified: user.verified(),
            is_restricted: user.restricted(),
            photo_big_file_id: user.photo().map(|p| p.photo_id.to_string()),
        }
    }

    fn register_account(r: &mut CommandRegistry, lang: builtins_b::Lang) {
        // ~profile
        r.register(
            meta("profile", lang.get("profile_des"), "<username>", false, false),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    if let Some(action) =
                        account::too_many_params(lang, &inv.command.args)
                    {
                        return convert_b(vec![action]);
                    }
                    let _ = tp
                        .edit_or_reply(
                            &inv,
                            lang.get("profile_process"),
                            ParseMode::Markdown,
                            true,
                        )
                        .await;
                    // Resolve target: reply user > arg > self.
                    let target_peer: Option<Peer> = if let Some(reply) = &inv.reply {
                        match reply.sender_peer {
                            Some(peer_ref) => {
                                tp.client().resolve_peer(peer_ref).await.ok()
                            }
                            None => None,
                        }
                    } else if let Some(arg) = inv.command.args.first() {
                        if let Ok(id) = arg.parse::<i64>() {
                            match PeerId::user(id) {
                                Some(peer_id) => tp
                                    .client()
                                    .resolve_peer(peer_id.to_ambient_ref())
                                    .await
                                    .ok(),
                                None => None,
                            }
                        } else {
                            tp.client()
                                .resolve_username(arg.trim_start_matches('@'))
                                .await
                                .ok()
                                .flatten()
                        }
                    } else {
                        tp.client().get_me().await.ok().map(Peer::User)
                    };
                    let Some(Peer::User(user)) = target_peer else {
                        return edit(format!(
                            "{}{}",
                            lang.get("error_prefix"),
                            lang.get("profile_e_no")
                        ));
                    };
                    let profile = user_profile(&user);
                    let caption = match account::format_profile_caption(lang, &profile)
                    {
                        Ok(caption) => caption,
                        Err(text) => return edit(text),
                    };
                    // Download the current profile photo, if any.
                    let mut photo_path: Option<PathBuf> = None;
                    if let Ok(Some(peer_ref)) = user.to_ref().await {
                        let mut photos = tp.client().iter_profile_photos(peer_ref);
                        if let Ok(Some(photo)) = photos.next().await {
                            let path = std::env::temp_dir().join(format!(
                                "musemaid-profile-{}.jpg",
                                profile.id
                            ));
                            if tp
                                .client()
                                .download_media(&photo, &path)
                                .await
                                .is_ok()
                            {
                                photo_path = Some(path);
                            }
                        }
                    }
                    match photo_path {
                        Some(path) => vec![
                            Action::SendPhoto {
                                chat_id: inv.chat_id,
                                photo_path: path.clone(),
                                caption,
                                reply_to_message_id: inv.reply_to_message_id,
                            },
                            Action::DeleteCommand,
                            Action::RemoveFile(path),
                        ],
                        None => edit(caption),
                    }
                })
            }),
        );
        // ~block / ~unblock (need_admin)
        for (name, kind) in [
            ("block", account::BlockKind::Block),
            ("unblock", account::BlockKind::Unblock),
        ] {
            let desc_key = if name == "block" { "block_des" } else { "unblock_des" };
            r.register(
                meta(name, lang.get(desc_key), "(username/uid/reply)", true, false),
                handler(move |inv, tp| {
                    let inv = inv.clone();
                    let tp = tp.clone();
                    Box::pin(async move {
                        if let Some(action) =
                            account::too_many_params(lang, &inv.command.args)
                        {
                            return convert_b(vec![action]);
                        }
                        let _ = tp
                            .edit_or_reply(
                                &inv,
                                lang.get(if name == "block" {
                                    "block_process"
                                } else {
                                    "unblock_process"
                                }),
                                ParseMode::Markdown,
                                true,
                            )
                            .await;
                        // obtain_user: reply sender > arg.
                        let (display, peer_ref) =
                            if let Some(reply) = &inv.reply {
                                (
                                    reply.sender_id.map(|id| id.to_string()),
                                    reply.sender_peer,
                                )
                            } else if let Some(arg) = inv.command.args.first() {
                                let peer = if let Ok(id) = arg.parse::<i64>() {
                                    PeerId::user(id).map(|p| p.to_ambient_ref())
                                } else {
                                    match tp
                                        .client()
                                        .resolve_username(
                                            arg.trim_start_matches('@'),
                                        )
                                        .await
                                    {
                                        Ok(Some(peer)) => {
                                            peer.to_ref().await.ok().flatten()
                                        }
                                        _ => None,
                                    }
                                };
                                (Some(arg.clone()), peer)
                            } else {
                                (None, None)
                            };
                        let done = match peer_ref {
                            Some(peer_ref) => {
                                let result = if kind == account::BlockKind::Block {
                                    tp.client()
                                        .invoke(&tl::functions::contacts::Block {
                                            my_stories_from: false,
                                            id: peer_ref.into(),
                                        })
                                        .await
                                } else {
                                    tp.client()
                                        .invoke(&tl::functions::contacts::Unblock {
                                            my_stories_from: false,
                                            id: peer_ref.into(),
                                        })
                                        .await
                                };
                                matches!(result, Ok(true))
                            }
                            None => false,
                        };
                        struct BlockStore(bool);
                        impl account::AccountStore for BlockStore {
                            fn get_me(&mut self) -> account::UserProfile {
                                unreachable!()
                            }
                            fn get_users(
                                &mut self,
                                _t: &account::ProfileTarget,
                            ) -> Result<account::UserProfile, account::LookupError>
                            {
                                unreachable!()
                            }
                            fn download_media(
                                &mut self,
                                _f: &str,
                            ) -> Option<String> {
                                None
                            }
                            fn send_photo(
                                &mut self,
                                _c: i64,
                                _p: &str,
                                _caption: &str,
                                _r: Option<i64>,
                            ) -> Result<(), account::SendPhotoError> {
                                Ok(())
                            }
                            fn delete_command(&mut self) {}
                            fn remove_file(&mut self, _p: &str) {}
                            fn set_blocked(
                                &mut self,
                                _u: &str,
                                _b: bool,
                            ) -> Result<bool, String> {
                                Ok(self.0)
                            }
                        }
                        convert_b(account::run_block(
                            &mut BlockStore(done),
                            lang,
                            kind,
                            &inv.command.args,
                            true, // loading edit already sent above
                            display,
                        ))
                    })
                }),
            );
        }
    }

    fn register_message_cmds(
        r: &mut CommandRegistry,
        state: &Shared,
        lang: builtins_b::Lang,
    ) {
        // ~id
        r.register(
            meta("id", lang.get("id_des"), "", false, false),
            handler(move |inv, _tp| {
                let inv = inv.clone();
                Box::pin(async move {
                    let kind = match inv.chat_kind {
                        ChatKind::Private => msg_mod::IdChatKind::Private,
                        ChatKind::Bot => msg_mod::IdChatKind::Bot,
                        ChatKind::Group => msg_mod::IdChatKind::Group,
                        ChatKind::Supergroup => msg_mod::IdChatKind::Supergroup,
                        ChatKind::Channel => msg_mod::IdChatKind::Channel,
                        ChatKind::Other => msg_mod::IdChatKind::Other,
                    };
                    let chat = msg_mod::ChatInfo {
                        id: inv.chat_id,
                        kind,
                        first_name: if inv.is_private() {
                            inv.chat_title.clone()
                        } else {
                            None
                        },
                        last_name: None,
                        username: Some(inv.chat_username.clone()),
                        title: inv.chat_title.clone(),
                        has_protected_content: inv.chat_protected,
                        topic: None,
                    };
                    let reply = inv.reply.as_ref().map(|reply| {
                        let from_user = if reply.sender_is_chat {
                            None
                        } else {
                            reply.sender_id.map(|id| msg_mod::IdUser {
                                id,
                                is_bot: reply.sender_is_bot,
                                first_name: reply.sender_first_name.clone(),
                                last_name: reply.sender_last_name.clone(),
                                username: reply.sender_username.clone(),
                                dc_id: reply.sender_dc.map(|dc| dc as i64),
                            })
                        };
                        let sender_chat = if reply.sender_is_chat {
                            reply.sender_id.map(|id| msg_mod::IdChat {
                                id,
                                title: reply.sender_chat_title.clone(),
                                username: reply.sender_username.clone(),
                            })
                        } else {
                            None
                        };
                        msg_mod::ReplyInfo {
                            id: reply.message_id as i64,
                            photo_file_id: None,
                            video_file_id: None,
                            document_file_id: None,
                            from_user,
                            sender_chat,
                            forward_from_chat: reply.forward.as_ref().and_then(|f| {
                                f.from_chat_id.map(|id| msg_mod::IdChat {
                                    id,
                                    title: f.from_chat_title.clone(),
                                    username: f.from_chat_username.clone(),
                                })
                            }),
                            forward_from_user: reply.forward.as_ref().and_then(|f| {
                                f.from_user_id.map(|id| msg_mod::IdUser {
                                    id,
                                    is_bot: false,
                                    first_name: None,
                                    last_name: None,
                                    username: None,
                                    dc_id: None,
                                })
                            }),
                            forward_sender_name: reply
                                .forward
                                .as_ref()
                                .and_then(|f| f.sender_name.clone()),
                            forward_from_message_id: reply
                                .forward
                                .as_ref()
                                .and_then(|f| f.from_message_id)
                                .map(|id| id as i64),
                        }
                    });
                    match msg_mod::id_action(
                        lang,
                        inv.message_id as i64,
                        &chat,
                        reply.as_ref(),
                    ) {
                        Some(action) => convert_b(vec![action]),
                        None => Vec::new(),
                    }
                })
            }),
        );
        // ~uslog / ~log
        for (name, kind) in [
            ("uslog", msg_mod::LogKind::Uslog),
            ("log", msg_mod::LogKind::Log),
        ] {
            let desc_key = if name == "uslog" { "uslog_des" } else { "log_des" };
            let state = state.clone();
            r.register(
                meta(name, lang.get(desc_key), "<string>", false, false),
                handler(move |inv, tp| {
                    let inv = inv.clone();
                    let log_enabled = tp.log_chat().is_some();
                    let _ = &state;
                    Box::pin(async move {
                        convert_b(msg_mod::log_actions(msg_mod::plan_log(
                            lang,
                            kind,
                            log_enabled,
                            inv.reply_to_message_id.map(|id| id as i64),
                            &inv.command.raw_args,
                        )))
                    })
                }),
            );
        }
        // ~re
        r.register(
            meta("re", lang.get("re_des"), lang.get("re_parameters"), false, false),
            handler(move |inv, _tp| {
                let inv = inv.clone();
                Box::pin(async move {
                    struct ReStore;
                    impl msg_mod::ReStore for ReStore {
                        fn repeat(
                            &mut self,
                            _mode: msg_mod::ReMode,
                        ) -> Result<(), String> {
                            Ok(())
                        }
                        fn safe_delete_command(&mut self) {}
                    }
                    let (actions, _done) = msg_mod::run_re(
                        &mut ReStore,
                        lang,
                        inv.reply_to_message_id.map(|id| id as i64),
                        &inv.command.raw_args,
                        inv.chat_id,
                        inv.chat_protected,
                        inv.thread_id.map(|id| id as i64),
                        inv.reply
                            .as_ref()
                            .and_then(|reply| reply.thread_id)
                            .map(|id| id as i64),
                    );
                    convert_b(actions)
                })
            }),
        );
    }

    // --------------------------------------------------------------
    // builtins_c: backup / system + cut stubs
    // --------------------------------------------------------------

    fn register_builtins_c(r: &mut CommandRegistry, state: &Shared) {
        let en = state.lock().unwrap().is_en();
        // Cut by user decision: apt (.py hot-load), reload, eval.
        for (name, desc_zh, desc_en, hint_zh, hint_en) in [
            ("apt", "插件管理", "Plugin management", ".py 插件热加载已砍，插件随二进制发布", ".py plugin hot-loading was cut; plugins ship with the binary"),
            ("apt_source", "插件源管理", "Plugin source management", ".py 插件热加载已砍", ".py plugin hot-loading was cut"),
            ("reload", "重新加载", "Reload", "热重载已砍，请重启进程", "hot reload was cut; restart the process"),
            ("eval", "执行 Python 代码", "Run Python code", "Python eval 已砍", "Python eval was cut"),
        ] {
            let (meta, handler) =
                cut_stub(name, if en { desc_en } else { desc_zh }, hint_zh, hint_en, state);
            r.register(meta, handler);
        }
        // ~backup: tar data/+plugins/ (Python layout) and send the
        // archive to the log chat when configured.
        r.register(
            meta("backup", "Backup state files to local and log channel", "", true, false),
            {
                let state = state.clone();
                handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                let en = state.lock().unwrap().is_en();
                Box::pin(async move {
                    // Back up the Rust deployment (session/state/
                    // config), not the retired Python tree.
                    let home = std::env::var_os("HOME")
                        .map(PathBuf::from)
                        .unwrap_or_else(|| PathBuf::from("/home/hatch"));
                    // Never archive session/config/bot token:
                    // state + bot_username only.
                    let roots: Vec<PathBuf> = vec![
                        home.join("musemaid-deploy/data/musemaid-state.txt"),
                        home.join("musemaid-deploy/data/sum/bot_username"),
                    ];
                    let archive = tokio::task::spawn_blocking(move || {
                        let entries =
                            builtins_c::backup::collect_entries(&roots)
                                .map_err(|e| e.to_string())?;
                        let bytes = builtins_c::backup::write_tar(&entries)
                            .map_err(|e| e.to_string())?;
                        let path = std::env::temp_dir()
                            .join(builtins_c::backup::BACKUP_FILE_NAME);
                        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
                        Ok::<PathBuf, String>(path)
                    })
                    .await
                    .unwrap();
                    match archive {
                        Ok(path) => {
                            let mut actions = Vec::new();
                            if tp.log_chat().is_some() {
                                actions.push(Action::Log(
                                    "MuseMaid-Rust backup".into(),
                                ));
                                // Document goes to log chat via Send with
                                // chat_id resolved by executor peer cache.
                                if let Some(log_id) = tp
                                    .log_chat()
                                    .and_then(|p| p.id.bot_api_dialog_id())
                                {
                                    actions.push(Action::SendDocument {
                                        chat_id: log_id,
                                        file_path: path.clone(),
                                        caption: String::new(),
                                        reply_to_message_id: None,
                                    });
                                }
                            }
                            actions.push(Action::Edit(
                                builtins_c::backup::backup_success_text(
                                    en,
                                    tp.log_chat().is_some(),
                                    true,
                                )
                                .to_string(),
                            ));
                            actions.push(Action::RemoveFile(path));
                            let _ = inv;
                            actions
                        }
                        Err(e) => edit(format!("backup: {}", md_escape(&e.to_string()))),
                    }
                })
                })
            },
        );
        // -recovery: not wired; say so plainly.
        {
            let (meta, handler) = cut_stub(
                "recovery",
                if en { "Restore from backup" } else { "从备份恢复" },
                "Rust 版未接线恢复功能，请手动解包备份",
                "restore is not wired in the Rust version; unpack the backup manually",
                state,
            );
            r.register(meta, handler);
        }
        // -update (need_admin): self-update from GitHub releases.
        r.register(
            meta("update", "Update MuseMaid-Rust from GitHub releases", "[force]", true, false),
            handler(move |inv, _tp| {
                let force = !inv.command.raw_args.trim().is_empty();
                Box::pin(async move {
                    let res = tokio::task::spawn_blocking(move || self_update(force))
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|r| r);
                    match res {
                        Ok((tag, false)) => {
                            edit(format!("Already up to date ({}).", md_escape(&tag)))
                        }
                        Ok((tag, true)) => vec![
                            Action::Edit(format!(
                                "Updated to {}. Restarting…", md_escape(&tag)
                            )),
                            Action::SleepSecs(1),
                            Action::RestartProcess,
                        ],
                        Err(e) => edit(format!("Update failed: {}", md_escape(&e.to_string()))),
                    }
                })
            }),
        );
        // -sh (need_admin): real shell execution.
        r.register(
            meta("sh", if en { "Remotely execute Shell commands on Telegram." } else { "在 Telegram 上远程执行 Shell 命令。" }, if en { "<command>" } else { "<命令>" }, true, false),
            {
                let state = state.clone();
                handler(move |inv, _tp| {
                let command = inv.command.raw_args.clone();
                let en = state.lock().unwrap().is_en();
                Box::pin(async move {
                    if command.trim().is_empty() {
                        return edit(if en {
                            "Invalid argument."
                        } else {
                            "您好像输入了一个无效的参数。"
                        });
                    }
                    let user = std::env::var("USER").unwrap_or_else(|_| "musemaid".into());
                    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                    let result = shell_output_async(command.clone())
                        .await
                        .unwrap_or_else(|e| e);
                    let text = match builtins_c::system::sh_disposition(&result, false) {
                        builtins_c::system::OutputDisposition::InlineCode => {
                            builtins_c::system::format_sh_result(
                                &user, &hostname, &command, &result, None,
                            )
                            .unwrap_or_default()
                        }
                        _ => {
                            // Pastebin upload not wired; truncate inline.
                            let truncated: String =
                                result.chars().take(3000).collect();
                            format!(
                                "{}\n```\n{truncated}\n```\n{}",
                                builtins_c::system::sh_result_header(
                                    &user, &hostname, &command,
                                ),
                                if en {
                                    "(output too long, truncated)"
                                } else {
                                    "(输出过长，已截断)"
                                }
                            )
                        }
                    };
                    vec![Action::EditMode {
                        text,
                        parse_mode: ParseMode::Markdown,
                        link_preview: false,
                    }]
                })
                })
            },
        );
        // -restart (need_admin): edit, then exit for supervisor.
        r.register(
            meta("restart", if en { "Restart MuseMaid-Rust" } else { "使 MuseMaid-Rust 重新启动" }, "", true, false),
            {
                let state = state.clone();
                handler(move |_inv, _tp| {
                    let en = state.lock().unwrap().is_en();
                    Box::pin(async move {
                        vec![
                            Action::Edit(
                                if en {
                                    "MuseMaid-Rust restarts."
                                } else {
                                    "MuseMaid-Rust 重新启动。"
                                }
                                .into(),
                            ),
                            Action::SleepSecs(1),
                            Action::RestartProcess,
                        ]
                    })
                })
            },
        );
        // ~send_log (need_admin)
        r.register(
            meta("send_log", if en { "Send the log file to the specified user." } else { "将日志文件发送给指定用户" }, "", true, false),
            {
                let state = state.clone();
                handler(move |inv, _tp| {
                let chat_id = inv.chat_id;
                let en = state.lock().unwrap().is_en();
                Box::pin(async move {
                    // Rust logs to journald; export recent lines.
                    let path = std::env::temp_dir().join("musemaid-rust.log.txt");
                    let exported = shell_output_async(
                        "journalctl -u musemaid.service -n 1000 --no-pager"
                            .to_string(),
                    )
                    .await
                    .map(|out| std::fs::write(&path, out).is_ok())
                    .unwrap_or(false);
                    if exported && path.exists() {
                        vec![Action::SendDocument {
                            chat_id,
                            file_path: path,
                            caption: String::new(),
                            reply_to_message_id: None,
                        }]
                    } else {
                        edit(if en { "The log file does not exist." } else { "日志文件不存在。" })
                    }
                })
                })
            },
        );
    }

    // --------------------------------------------------------------
    // Plugins (9): dc ip sum x s dme nmsl service + autochangename
    // --------------------------------------------------------------

    fn register_plugins(r: &mut CommandRegistry, _state: &Shared, config: &Config) {
        register_dc(r);
        register_ip(r);
        register_sum(r, config);
        register_eatx(r);
        register_speednext(r);
        register_dme(r);
        register_nmsl(r);
        // service (is_plugin=False in Python)
        r.register(
            meta("service", service::description_text(true), service::parameters_text(true), true, false),
            handler(move |inv, _tp| {
                let raw_args = inv.command.raw_args.clone();
                Box::pin(async move {
                    struct ShellBackend;
                    impl service::ServiceBackend for ShellBackend {
                        fn execute(
                            &self,
                            command: String,
                        ) -> BoxFuture<'_, Result<String, String>> {
                            Box::pin(async move {
                                shell_output_async(command).await
                            })
                        }
                    }
                    match service::run_service(&ShellBackend, &raw_args, true).await {
                        musemaid_core::plugin::PluginOutcome::Edit(text) => edit(text),
                        musemaid_core::plugin::PluginOutcome::Reply(text) => {
                            vec![Action::Reply(text)]
                        }
                        musemaid_core::plugin::PluginOutcome::None => Vec::new(),
                    }
                })
            }),
        );
    }

    fn user_dc(user: &musemaid_telegram::peer::User) -> Option<u8> {
        user.photo().map(|p| p.dc_id as u8)
    }

    fn register_dc(r: &mut CommandRegistry) {
        r.register(
            meta("dc", dc::description_text(true), dc::parameters_text(true), false, true),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    let _ = tp
                        .edit_or_reply(&inv, dc::wait_text(true), ParseMode::Markdown, true)
                        .await;
                    let reply_sender = inv.reply.as_ref().map(|reply| {
                        if reply.sender_is_chat {
                            dc::ReplySender::Chat { dc_id: reply.sender_dc }
                        } else if reply.sender_id.is_some() {
                            dc::ReplySender::User { dc_id: reply.sender_dc }
                        } else {
                            dc::ReplySender::Missing
                        }
                    });
                    match dc::decide(inv.chat_id, reply_sender, true) {
                        dc::DcAction::Edit(text) => edit(text),
                        dc::DcAction::LookupPrivateUser => {
                            let lookup = match tp
                                .client()
                                .resolve_peer(inv.chat_peer)
                                .await
                            {
                                Ok(Peer::User(user)) => Some(user_dc(&user)),
                                _ => None,
                            };
                            edit(dc::resolve_private_lookup(lookup, true))
                        }
                        dc::DcAction::CountMembers => {
                            let mut iter =
                                tp.client().iter_participants(inv.chat_peer);
                            let count = match iter.total().await {
                                Ok(total) => total as i64,
                                Err(e) => return edit(format!("dc: {}", md_escape(&e.to_string()))),
                            };
                            match dc::decide_group(count, &inv.command.raw_args, true) {
                                dc::GroupAction::Edit(text) => {
                                    // FORCE_HINT still says -dc; Rust is ~dc.
                                    edit(text.replace("-dc force", "-dc force"))
                                }
                                dc::GroupAction::Tally { limit, .. } => {
                                    let mut samples = Vec::new();
                                    while (samples.len() as u64) < limit {
                                        match iter.next().await {
                                            Ok(Some(participant)) => {
                                                samples.push(dc::MemberSample {
                                                    is_bot: participant
                                                        .user
                                                        .is_bot(),
                                                    is_deleted: participant
                                                        .user
                                                        .deleted(),
                                                    dc_id: user_dc(
                                                        &participant.user,
                                                    ),
                                                });
                                            }
                                            Ok(None) => break,
                                            Err(e) => {
                                                return edit(format!("dc: {}", md_escape(&e.to_string())))
                                            }
                                        }
                                    }
                                    edit(dc::finish_group(
                                        &dc::tally(samples),
                                        count,
                                        true,
                                    ))
                                }
                            }
                        }
                    }
                })
            }),
        );
    }

    fn register_ip(r: &mut CommandRegistry) {
        r.register(
            meta("ip", ip::description_text(true), ip::parameters_text(true), false, true),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    let _ = tp
                        .edit_or_reply(
                            &inv,
                            ip::searching_text(true),
                            ParseMode::Markdown,
                            true,
                        )
                        .await;
                    let entities: Vec<ip::ReplyEntity> = inv
                        .reply
                        .as_ref()
                        .map(|reply| {
                            reply
                                .entities
                                .iter()
                                .map(|(offset, length)| ip::ReplyEntity {
                                    offset: *offset,
                                    length: *length,
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let reply_msg = inv.reply.as_ref().map(|reply| ip::ReplyMessage {
                        text: Some(reply.text.as_str()),
                        entities: &entities,
                    });
                    match ip::decide(&inv.command.raw_args, reply_msg, true) {
                        ip::IpAction::Edit(text) => edit(text),
                        ip::IpAction::Lookup(target) => {
                            let url = ip::ip_api_url(&target);
                            let body = tokio::task::spawn_blocking(move || {
                                http_get(&url)
                            })
                            .await
                            .unwrap();
                            let response = body
                                .as_deref()
                                .and_then(parse_ip_api_response);
                            edit(ip::finish_lookup(&target, response.as_ref(), true))
                        }
                    }
                })
            }),
        );
    }

    /// Plain HTTP GET via curl (egress proxy from env, like the
    /// speednext backend). Returns body on success.
    fn http_get(url: &str) -> Option<String> {
        let mut cmd = std::process::Command::new("curl");
        cmd.args(["-s", "--connect-timeout", "10", "--max-time", "30"]);
        match std::env::var("https_proxy")
            .or_else(|_| std::env::var("http_proxy"))
            .or_else(|_| std::env::var("HTTPS_PROXY"))
            .or_else(|_| std::env::var("HTTP_PROXY"))
        {
            Ok(proxy) if !proxy.trim().is_empty() => {
                cmd.args(["-x", proxy.trim()]);
            }
            _ => {
                cmd.args(["--noproxy", "*"]);
            }
        }
        if let Ok(ca) = std::env::var("SSL_CERT_FILE") {
            if std::path::Path::new(&ca).exists() {
                cmd.args(["--cacert", &ca]);
            }
        }
        let out = cmd.arg(url).output().ok()?;
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).to_string())
        } else {
            None
        }
    }

    fn parse_ip_api_response(body: &str) -> Option<ip::IpApiResponse> {
        fn string_field(body: &str, key: &str) -> String {
            let needle = format!("\"{key}\"");
            let Some(after) = body.split(&needle).nth(1) else {
                return String::new();
            };
            let Some((_, rest)) = after.split_once(':') else {
                return String::new();
            };
            let rest = rest.trim_start();
            let Some(mut chars) = rest.strip_prefix('"').map(str::chars) else {
                return String::new();
            };
            let mut out = String::new();
            loop {
                match chars.next() {
                    Some('"') | None => break,
                    Some('\\') => match chars.next() {
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some('r') => out.push('\r'),
                        Some('u') => {
                            let hex: String = chars.by_ref().take(4).collect();
                            if let Some(c) = u32::from_str_radix(&hex, 16)
                                .ok()
                                .and_then(char::from_u32)
                            {
                                out.push(c);
                            }
                        }
                        Some(c) => out.push(c),
                        None => break,
                    },
                    Some(c) => out.push(c),
                }
            }
            out
        }
        fn number_field(body: &str, key: &str) -> f64 {
            let needle = format!("\"{key}\"");
            body.split(&needle)
                .nth(1)
                .and_then(|after| after.split_once(':'))
                .map(|(_, rest)| {
                    rest.trim_start()
                        .chars()
                        .take_while(|c| {
                            c.is_ascii_digit() || matches!(c, '.' | '-' | 'e' | 'E' | '+')
                        })
                        .collect::<String>()
                })
                .and_then(|s| s.parse().ok())
                .unwrap_or_default()
        }
        fn bool_field(body: &str, key: &str) -> bool {
            let needle = format!("\"{key}\"");
            body.split(&needle)
                .nth(1)
                .and_then(|after| after.split_once(':'))
                .is_some_and(|(_, rest)| rest.trim_start().starts_with("true"))
        }
        let status = string_field(body, "status");
        if status.is_empty() {
            return None;
        }
        Some(ip::IpApiResponse {
            status,
            message: Some(string_field(body, "message"))
                .filter(|s| !s.is_empty()),
            country: string_field(body, "country"),
            region_name: string_field(body, "regionName"),
            city: string_field(body, "city"),
            lat: number_field(body, "lat"),
            lon: number_field(body, "lon"),
            isp: string_field(body, "isp"),
            org: string_field(body, "org"),
            as_: string_field(body, "as"),
            mobile: bool_field(body, "mobile"),
            proxy: bool_field(body, "proxy"),
            hosting: bool_field(body, "hosting"),
            query: string_field(body, "query"),
        })
    }

    fn register_sum(r: &mut CommandRegistry, config: &Config) {
        // Public (allowlisted-group member) -sum guardrails.
        let public_max_n = config.sum_public_max_n;
        let public_cooldown = config.sum_public_cooldown_secs;
        let public_user_cooldown = config.sum_public_user_cooldown_secs;
        let public_limiter: Arc<Mutex<sum::PublicSumLimiter>> =
            Arc::new(Mutex::new(sum::PublicSumLimiter::default()));
        r.register(
            meta("sum", "Summarize the last n messages (default 100, max 1000); usage -sum [n] [zh|en|ja], default zh", "[n] [zh|en|ja]", false, true),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                let public_limiter = Arc::clone(&public_limiter);
                Box::pin(async move {
                    // Public = allowlisted-group member admitted
                    // by gate (not owner, not sudo). Their summary
                    // is posted by the bot itself; owner/sudo keep
                    // the inline-result flow posted as owner.
                    let public = inv.public_sum;
                    let backend = sum::SumBackend::default();
                    let run_bot = {
                        let backend = backend.clone();
                        move |job: sum::BotJob| {
                            let backend = backend.clone();
                            async move {
                                tokio::task::spawn_blocking(move || {
                                    backend.run_bot_job(
                                        &job,
                                        std::time::Duration::from_secs(30),
                                    )
                                })
                                .await
                                .unwrap()
                            }
                        }
                    };
                    // Rate-limit before parsing so invalid args
                    // cannot spam bot replies either.
                    let _public_guard = if public {
                        match sum::PublicSumGuard::acquire(
                            &public_limiter,
                            inv.sender_id,
                            now_unix(),
                            public_cooldown,
                            public_user_cooldown,
                        ) {
                            Ok(guard) => Some(guard),
                            Err(reason) => {
                                eprintln!(
                                    "musemaid: public -sum rejected chat {} msg {} sender {} reason {reason}",
                                    inv.chat_id, inv.message_id, inv.sender_id
                                );
                                // One short bot feedback per user
                                // per cooldown episode, so the
                                // requester is not left guessing
                                // (Baby, 2026-12-18) without a
                                // spam vector.
                                let lang =
                                    musemaid_plugins::sum_args::parse_sum_args(
                                        &inv.command.raw_args,
                                    )
                                    .map(|a| a.lang)
                                    .unwrap_or(
                                        musemaid_plugins::sum_args::SumLang::Zh,
                                    );
                                let claim = public_limiter
                                    .lock()
                                    .unwrap()
                                    .claim_feedback(inv.sender_id, reason);
                                if claim {
                                    if let Some(text) =
                                        sum::public_rejection_message(lang, reason)
                                    {
                                        let _ = run_bot(sum::BotJob::send_text(
                                            inv.chat_id,
                                            Some(inv.message_id as i64),
                                            text,
                                        ))
                                        .await;
                                    }
                                }
                                return Vec::new();
                            }
                        }
                    } else {
                        None
                    };
                    let Some(mut args) =
                        musemaid_plugins::sum_args::parse_sum_args(&inv.command.raw_args)
                    else {
                        if public {
                            let _ = run_bot(sum::BotJob::send_text(
                                inv.chat_id,
                                Some(inv.message_id as i64),
                                sum::USAGE.replace(",sum", "-sum"),
                            ))
                            .await;
                            return Vec::new();
                        }
                        return edit(sum::USAGE.replace(",sum", "-sum"));
                    };
                    if public {
                        args.n = args.n.min(public_max_n);
                    }
                    // Fail fast when the Muse sum backend is absent
                    // (standalone deploy): no inline-bot token in
                    // the sum IPC dir means nobody will answer.
                    if !backend.sum_dir.join("bot_token").exists() {
                        if public {
                            let _ = run_bot(sum::BotJob::send_text(
                                inv.chat_id,
                                Some(inv.message_id as i64),
                                sum::backend_unavailable_message(args.lang).to_string(),
                            ))
                            .await;
                            return Vec::new();
                        }
                        return edit(sum::backend_unavailable_message(args.lang));
                    }
                    // Public: bot posts an immediate waiting reply
                    // before fetching history, so the requester
                    // sees feedback right away instead of silence
                    // until the summary lands. If that send fails,
                    // log and continue: the summary delivery below
                    // still gets its own attempt (never fall back
                    // to posting as the owner).
                    let mut waiting_id: Option<i64> = None;
                    if public {
                        match run_bot(sum::BotJob::send_text(
                            inv.chat_id,
                            Some(inv.message_id as i64),
                            sum::public_waiting_message(args.lang).to_string(),
                        ))
                        .await
                        {
                            Ok(mid) => waiting_id = mid,
                            Err(e) => backend.log(&format!(
                                "public -sum bot waiting failed: {}", md_escape(&e.to_string())
                            )),
                        }
                    }
                    let limit = sum::fetch_limit(args.n) as usize;
                    let mut iter =
                        tp.client().iter_messages(inv.chat_peer).limit(limit);
                    let mut messages = Vec::new();
                    while let Ok(Some(msg)) = iter.next().await {
                        messages.push(sum_message(&msg));
                    }
                    let transcript = sum::collect_transcript(
                        &messages,
                        inv.message_id as i64,
                        inv.chat_id,
                        inv.chat_username.as_deref(),
                        args.n as usize,
                    );
                    if transcript.lines.is_empty() {
                        if public {
                            if let Some(id) = waiting_id {
                                let _ = run_bot(sum::BotJob::edit_text(
                                    inv.chat_id,
                                    id,
                                    sum::no_messages_message(args.lang).to_string(),
                                ))
                                .await;
                            }
                            return Vec::new();
                        }
                        return edit(sum::no_messages_message(args.lang));
                    }
                    let req_id = backend.fresh_req_id();
                    let request = sum::SumRequest {
                        id: req_id.clone(),
                        chat_id: inv.chat_id,
                        chat_title: inv
                            .chat_title
                            .clone()
                            .filter(|t| !t.is_empty())
                            .or_else(|| inv.sender_first_name.clone())
                            .unwrap_or_default(),
                        // Python writes str(ChatType.X); the sum hook
                        // detects private chats by "PRIVATE".
                        chat_type: match inv.chat_kind {
                            ChatKind::Private => "ChatType.PRIVATE",
                            ChatKind::Bot => "ChatType.BOT",
                            ChatKind::Group => "ChatType.GROUP",
                            ChatKind::Supergroup => "ChatType.SUPERGROUP",
                            ChatKind::Channel => "ChatType.CHANNEL",
                            ChatKind::Other => "ChatType.OTHER",
                        }
                        .to_string(),
                        time_jst: sum::format_jst(now_unix()),
                        message_id: inv.message_id as i64,
                        count: transcript.lines.len(),
                        lang: args.lang,
                        stats: sum::compute_stats(&transcript),
                        transcript: transcript.text(),
                        requested_at_unix: now_unix(),
                    };
                    let deadline = match backend.submit(&request) {
                        Ok(deadline) => deadline,
                        Err(e) => {
                            if public {
                                if let Some(id) = waiting_id {
                                    let _ = run_bot(sum::BotJob::edit_text(
                                        inv.chat_id,
                                        id,
                                        // Bot edit_text is plain
                                        // text (no parse_mode).
                                        format!("sum: {e}"),
                                    ))
                                    .await;
                                }
                                return Vec::new();
                            }
                            return edit(format!("sum: {}", md_escape(&e.to_string())));
                        }
                    };
                    if !public {
                        // Owner/sudo: edit own command (owner) or
                        // reply (sudo), as before.
                        let _ = tp
                            .edit_or_reply(
                                &inv,
                                &sum::waiting_message(args.lang, transcript.lines.len()),
                                ParseMode::Markdown,
                                true,
                            )
                            .await;
                    }
                    let poll_backend = backend.clone();
                    let poll_id = req_id.clone();
                    let outcome = tokio::task::spawn_blocking(move || {
                        poll_backend.poll_result(&poll_id, deadline)
                    })
                    .await
                    .unwrap();
                    let summary = match outcome {
                        sum::SumPollOutcome::Summary(summary) => summary,
                        sum::SumPollOutcome::Empty => {
                            if public {
                                if let Some(id) = waiting_id {
                                    let _ = run_bot(sum::BotJob::edit_text(
                                        inv.chat_id,
                                        id,
                                        sum::empty_result_message(args.lang).to_string(),
                                    ))
                                    .await;
                                }
                                return Vec::new();
                            }
                            return edit(sum::empty_result_message(args.lang));
                        }
                        sum::SumPollOutcome::Timeout => {
                            if public {
                                if let Some(id) = waiting_id {
                                    let _ = run_bot(sum::BotJob::edit_text(
                                        inv.chat_id,
                                        id,
                                        sum::timeout_message(args.lang).to_string(),
                                    ))
                                    .await;
                                }
                                return Vec::new();
                            }
                            return edit(sum::timeout_message(args.lang));
                        }
                    };
                    // Wait for the brief image BEFORE delivering
                    // so it can ride inside the summary message
                    // itself (rich tg://photo binding), instead
                    // of a separate photo after it. The result
                    // file is collected as soon as the summary
                    // lands; the image is generated in parallel
                    // and may still be in flight — the submit
                    // deadline bounds this wait, and on timeout
                    // the summary goes out alone.
                    drop(_public_guard);
                    let image_backend = backend.clone();
                    let image_id = req_id.clone();
                    let image = tokio::task::spawn_blocking(move || {
                        image_backend.wait_brief_image(&image_id, deadline)
                    })
                    .await
                    .unwrap();
                    let mut delivery = backend.prepare_delivery(&req_id, &summary);
                    if image.is_some() {
                        if let Some(html) = &mut delivery.rich_html {
                            html.push_str(
                                "<p><img src=\"tg://photo?id=brief\"/></p>",
                            );
                            // Inline handler reads the file.
                            let _ = std::fs::write(
                                backend.rich_html_path(&req_id),
                                html.as_str(),
                            );
                        }
                    }
                    let mut delivered = false;
                    if public {
                        // Bot posts the summary itself (rich with
                        // plain fallback inside the bot handler).
                        let job = match (&delivery.rich_html, &image) {
                            (Some(html), Some(path)) => {
                                sum::BotJob::send_rich_with_photo(
                                    inv.chat_id,
                                    Some(inv.message_id as i64),
                                    html.clone(),
                                    summary.clone(),
                                    path.to_string_lossy().to_string(),
                                )
                            }
                            (Some(html), None) => sum::BotJob::send_rich(
                                inv.chat_id,
                                Some(inv.message_id as i64),
                                html.clone(),
                                summary.clone(),
                            ),
                            (None, _) => sum::BotJob::send_text(
                                inv.chat_id,
                                Some(inv.message_id as i64),
                                summary.clone(),
                            ),
                        };
                        match run_bot(job).await {
                            Ok(_) => delivered = true,
                            Err(e) => {
                                backend.log(&format!("public -sum bot delivery failed: {}", md_escape(&e.to_string())))
                            }
                        }
                        backend.finish_delivery(&delivery);
                    } else {
                        for action in &delivery.actions {
                            let result = match action {
                                sum::SumTransportAction::InlineRich {
                                    bot_username,
                                    query,
                                    attempts,
                                    ..
                                } => {
                                    let result = tp
                                        .send_inline_result(
                                            bot_username,
                                            query,
                                            inv.chat_peer,
                                            *attempts,
                                        )
                                        .await;
                                    backend.finish_delivery(&delivery);
                                    result
                                }
                                sum::SumTransportAction::EditRich { html } => {
                                    tp.edit_rich_html(&inv, html).await
                                }
                                sum::SumTransportAction::SendRich { html, .. } => tp
                                    .send_rich_html(inv.chat_peer, html, None)
                                    .await
                                    .map(|_| ()),
                                sum::SumTransportAction::EditMarkdown(text) => tp
                                    .edit_or_reply(
                                        &inv,
                                        text,
                                        ParseMode::Markdown,
                                        true,
                                    )
                                    .await
                                    .map(|_| ()),
                            };
                            match result {
                                Ok(()) => {
                                    delivered = true;
                                    if matches!(
                                        action,
                                        sum::SumTransportAction::InlineRich {
                                            delete_command_on_success: true,
                                            ..
                                        } | sum::SumTransportAction::SendRich {
                                            delete_command_on_success: true,
                                            ..
                                        }
                                    ) && inv.is_self
                                    {
                                        let _ = tp
                                            .delete(inv.chat_peer, &[inv.message_id])
                                            .await;
                                    }
                                    break;
                                }
                                Err(e) => {
                                    backend.log(&format!("delivery step failed: {}", md_escape(&e.to_string())));
                                }
                            }
                        }
                    }
                    if !delivered {
                        if public {
                            if let Some(id) = waiting_id {
                                let _ = run_bot(sum::BotJob::edit_text(
                                    inv.chat_id,
                                    id,
                                    sum::empty_result_message(args.lang).to_string(),
                                ))
                                .await;
                            }
                            return Vec::new();
                        }
                        return edit(sum::empty_result_message(args.lang));
                    }
                    if public {
                        if let Some(id) = waiting_id {
                            let _ = run_bot(sum::BotJob::delete(inv.chat_id, id)).await;
                        }
                    }
                    // Image already rode inside the summary
                    // message; just clean up the file. (Rich
                    // conversion failure falls back to markdown
                    // without the image — logged, not separate.)
                    if let Some(path) = &image {
                        if delivery.rich_html.is_none() {
                            backend.log(
                                "brief image dropped: rich conversion failed",
                            );
                        }
                        backend.cleanup_brief_image(path);
                    }
                    Vec::new()
                })
            }),
        );
    }

    fn sum_message(msg: &musemaid_telegram::message::Message) -> sum::SumMessage {
        let sender = match msg.sender() {
            Some(Peer::User(user)) => sum::Sender::User {
                first_name: user.first_name().map(str::to_string),
                last_name: user.last_name().map(str::to_string),
                username: user.username().map(str::to_string),
                id: user.id().bare_id().unwrap_or_default(),
            },
            Some(peer) => sum::Sender::Chat {
                title: peer.name().map(str::to_string),
                id: peer.id().bot_api_dialog_id().unwrap_or_default(),
            },
            None => sum::Sender::System,
        };
        let mut media = Vec::new();
        if let Some(m) = msg.media() {
            use musemaid_telegram::media::Media;
            match m {
                Media::Photo(_) => media.push(sum::MediaKind::Photo),
                Media::Document(doc) => {
                    let mime = doc.mime_type().unwrap_or_default();
                    if doc.is_animated() {
                        media.push(sum::MediaKind::Animation);
                    } else if mime.starts_with("video/") {
                        media.push(sum::MediaKind::Video);
                    } else if mime.starts_with("audio/") {
                        media.push(sum::MediaKind::Audio);
                    } else {
                        media.push(sum::MediaKind::Document);
                    }
                }
                Media::Sticker(_) => media.push(sum::MediaKind::Sticker),
                Media::Contact(_) => media.push(sum::MediaKind::Contact),
                Media::Poll(_) => media.push(sum::MediaKind::Poll),
                Media::Geo(_) | Media::Venue(_) | Media::GeoLive(_) => {
                    media.push(sum::MediaKind::Location)
                }
                _ => {}
            }
        }
        sum::SumMessage {
            id: msg.id() as i64,
            sender,
            service: msg.action().is_some(),
            text: Some(msg.text().to_string()).filter(|t| !t.is_empty()),
            caption: None,
            media,
            date_unix: Some(msg.date().as_second()),
        }
    }

    fn register_eatx(r: &mut CommandRegistry) {
        r.register(
            meta("x", eatx::description_text(true), eatx::parameters_text(true), false, true),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    let params = inv.command.args.clone();
                    let target =
                        match eatx::plan(&params, inv.reply_to_message_id.is_some())
                        {
                            eatx::EatPlan::TooManyParams => {
                                return edit(eatx::err_too_many_params_text(true));
                            }
                            eatx::EatPlan::Proceed { target } => target,
                        };
                    let generating = matches!(
                        eatx::action(&params),
                        eatx::EatAction::Generate { .. }
                    );
                    let (photo, sender_photo) = if generating {
                        let target_peer: Option<Peer> = match &target {
                            eatx::EatTarget::Lookup(who) => {
                                if let Ok(id) = who.parse::<i64>() {
                                    match PeerId::user(id) {
                                        Some(peer_id) => tp
                                            .client()
                                            .resolve_peer(peer_id.to_ambient_ref())
                                            .await
                                            .ok(),
                                        None => None,
                                    }
                                } else {
                                    tp.client()
                                        .resolve_username(
                                            who.trim_start_matches('@'),
                                        )
                                        .await
                                        .ok()
                                        .flatten()
                                }
                            }
                            eatx::EatTarget::Known => {
                                if let Some(reply) = &inv.reply {
                                    // sender_peer is None when the
                                    // session cache has no access
                                    // hash; fall back to the bare
                                    // sender id / username.
                                    let mut peer = match reply.sender_peer {
                                        Some(peer_ref) => tp
                                            .client()
                                            .resolve_peer(peer_ref)
                                            .await
                                            .ok(),
                                        None => None,
                                    };
                                    if peer.is_none() {
                                        if let Some(id) = reply.sender_id {
                                            if let Some(peer_id) =
                                                PeerId::user(id)
                                            {
                                                peer = tp
                                                    .client()
                                                    .resolve_peer(
                                                        peer_id
                                                            .to_ambient_ref(),
                                                    )
                                                    .await
                                                    .ok();
                                            }
                                        }
                                    }
                                    if peer.is_none() {
                                        if let Some(username) =
                                            &reply.sender_username
                                        {
                                            peer = tp
                                                .client()
                                                .resolve_username(username)
                                                .await
                                                .ok()
                                                .flatten();
                                        }
                                    }
                                    if peer.is_none() {
                                        eprintln!(
                                            "musemaid: eatx reply target unresolved sender_id={:?} username={:?}",
                                            reply.sender_id,
                                            reply.sender_username
                                        );
                                    }
                                    peer
                                } else if let Some(peer_ref) = inv.sender_peer {
                                    tp.client().resolve_peer(peer_ref).await.ok()
                                } else {
                                    tp.client().get_me().await.ok().map(Peer::User)
                                }
                            }
                        };
                        let photo = match target_peer {
                            Some(peer) => {
                                download_avatar(&tp, &peer, "target").await
                            }
                            None => None,
                        };
                        let sender_photo = match tp.client().get_me().await {
                            Ok(me) => {
                                download_avatar(&tp, &Peer::User(me), "sender")
                                    .await
                            }
                            Err(_) => None,
                        };
                        (photo, sender_photo)
                    } else {
                        (None, None)
                    };
                    let backend = eatx::EatBackend::default();
                    let reply_id = inv.reply_to_message_id.map(|id| id as i64);
                    let outcome = tokio::task::spawn_blocking(move || {
                        let mut kv = eatx::JsonFileKvStore {
                            path: backend.eat_dir.join("eat-kv.json"),
                        };
                        backend.execute(
                            &params,
                            &mut kv,
                            photo.as_deref(),
                            sender_photo.as_deref(),
                            reply_id,
                            true,
                        )
                    })
                    .await
                    .unwrap();
                    match outcome {
                        eatx::EatOutcome::Edit(text) => edit(text),
                        eatx::EatOutcome::Sticker {
                            progress_message,
                            path,
                            reply_to_message_id,
                            chain_error,
                        } => {
                            let _ = tp
                                .edit_or_reply(
                                    &inv,
                                    &progress_message,
                                    ParseMode::Markdown,
                                    true,
                                )
                                .await;
                            if let Some(chain_error) = chain_error {
                                let _ = tp
                                    .edit_or_reply(
                                        &inv,
                                        &chain_error,
                                        ParseMode::Markdown,
                                        true,
                                    )
                                    .await;
                            }
                            let sent = tp
                                .send_document(
                                    inv.chat_peer,
                                    &path,
                                    "",
                                    reply_to_message_id.map(|id| id as i32),
                                )
                                .await;
                            let _ = std::fs::remove_file(&path);
                            match sent {
                                Ok(_) => vec![Action::DeleteCommand],
                                Err(e) => edit(eatx::send_sticker_error(&e, true)),
                            }
                        }
                    }
                })
            }),
        );
    }

    async fn download_avatar(
        tp: &Transport,
        peer: &Peer,
        tag: &str,
    ) -> Option<PathBuf> {
        // Unique per invocation: a fixed per-peer name (the
        // sender is always the same user) let concurrent `-x`
        // commands truncate/delete each other's avatar file.
        let path = std::env::temp_dir().join(format!(
            "musemaid-eatx-{tag}-{}-{}.jpg",
            peer.id().bare_id().unwrap_or_default(),
            eatx::fresh_temp_suffix()
        ));
        // Direct current-avatar download first, like Python's
        // download_media(user.photo.big_file_id): getUserPhotos
        // (iter_profile_photos) returns empty for users whose
        // profile-photo list is privacy-restricted, even when
        // their current avatar is visible in the group.
        match peer.photo(true).await {
            Ok(Some(photo)) => {
                match tp.client().download_media(&photo, &path).await {
                    Ok(_) => return Some(path),
                    Err(e) => eprintln!(
                        "musemaid: eatx {tag} direct avatar download failed: {e}"
                    ),
                }
            }
            Ok(None) => eprintln!(
                "musemaid: eatx {tag} peer has no current photo object"
            ),
            Err(e) => eprintln!(
                "musemaid: eatx {tag} peer photo lookup failed: {e}"
            ),
        }
        let peer_ref = match peer.to_ref().await {
            Ok(Some(peer_ref)) => peer_ref,
            other => {
                eprintln!(
                    "musemaid: eatx {tag} peer_ref unavailable: {other:?}"
                );
                let _ = std::fs::remove_file(&path);
                return None;
            }
        };
        let mut photos = tp.client().iter_profile_photos(peer_ref);
        let photo = match photos.next().await {
            Ok(Some(photo)) => photo,
            other => {
                eprintln!(
                    "musemaid: eatx {tag} profile photos empty/failed: {other:?}"
                );
                let _ = std::fs::remove_file(&path);
                return None;
            }
        };
        match tp.client().download_media(&photo, &path).await {
            Ok(_) => Some(path),
            Err(e) => {
                eprintln!(
                    "musemaid: eatx {tag} profile photo download failed: {e}"
                );
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    fn register_speednext(r: &mut CommandRegistry) {
        r.register(
            meta("s", speednext::description_text(true), speednext::parameters_text(true), true, true),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    let store = speednext::SpeedStore::default();
                    match speednext::parse_speed_command(&inv.command.raw_args) {
                        speednext::SpeedCommand::List => {
                            edit(speednext::list_message(true))
                        }
                        speednext::SpeedCommand::Clear => {
                            store.remove();
                            edit(speednext::clear_message_text(true))
                        }
                        speednext::SpeedCommand::Update => {
                            edit(speednext::update_message_text(true))
                        }
                        speednext::SpeedCommand::ArgError
                        | speednext::SpeedCommand::Set(None) => {
                            edit(speednext::msg_arg_error_text(true))
                        }
                        speednext::SpeedCommand::Set(Some(id)) => {
                            match store.save(Some(&id)) {
                                Ok(()) => edit(speednext::set_message(&id, true)),
                                Err(e) => edit(format!(
                                    "> **⚡️SPEEDTEST by Cloudflare**\n\
                                     `Failed to save default server: {}`", md_escape_code(&e.to_string())
                                )),
                            }
                        }
                        speednext::SpeedCommand::Config => {
                            edit(speednext::config_message(store.get().as_deref(), true))
                        }
                        speednext::SpeedCommand::Run => {
                            let _ = tp
                                .edit_or_reply(
                                    &inv,
                                    speednext::msg_processing_text(true),
                                    ParseMode::Markdown,
                                    true,
                                )
                                .await;
                            let backend = speednext::SpeedBackend::default();
                            let reply_id =
                                inv.reply_to_message_id.map(|id| id as i64);
                            let action = tokio::task::spawn_blocking(move || {
                                backend.run_action(reply_id, true)
                            })
                            .await
                            .unwrap();
                            match action {
                                speednext::SpeedAction::Edit(text) => edit(text),
                                speednext::SpeedAction::SendPhotoThenDeleteCommand {
                                    photo,
                                    caption,
                                    reply_to_message_id,
                                    timeout_secs,
                                } => {
                                    let sent = tokio::time::timeout(
                                        Duration::from_secs(timeout_secs),
                                        tp.send_photo(
                                            inv.chat_peer,
                                            &photo,
                                            &caption,
                                            reply_to_message_id
                                                .map(|id| id as i32),
                                        ),
                                    )
                                    .await;
                                    let _ = std::fs::remove_file(&photo);
                                    match sent {
                                        Ok(Ok(_)) => {
                                            vec![Action::DeleteCommand]
                                        }
                                        _ => edit(caption),
                                    }
                                }
                            }
                        }
                    }
                })
            }),
        );
    }

    fn register_dme(r: &mut CommandRegistry) {
        r.register(
            meta("dme", dme::DESCRIPTION, dme::PARAMETERS, true, false),
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    struct Backend {
                        tp: Transport,
                        chat_peer: PeerRef,
                        self_id: i64,
                        sender_peer: Option<PeerRef>,
                        // Explicit -dme N: cap fetches at what is
                        // needed instead of scanning 1000 history +
                        // 10000 search results (was ~1min for N=10).
                        count: i64,
                        history_self: std::sync::Arc<std::sync::atomic::AtomicI64>,
                    }
                    impl dme::DmeBackend for Backend {
                        fn forget_read_context(
                            &self,
                            _chat_id: i64,
                            _message_id: i64,
                        ) -> BoxFuture<'_, ()> {
                            Box::pin(async {})
                        }
                        fn delete_command_message(
                            &self,
                            _chat_id: i64,
                            message_id: i64,
                        ) -> BoxFuture<'_, Result<(), dme::PruneError>> {
                            let tp = self.tp.clone();
                            let peer = self.chat_peer;
                            Box::pin(async move {
                                tp.delete(peer, &[message_id as i32])
                                    .await
                                    .map_err(dme::PruneError::Other)
                            })
                        }
                        fn chat_history(
                            &self,
                            _chat_id: i64,
                            limit: u32,
                        ) -> BoxFuture<
                            '_,
                            Result<Vec<dme::HistoryMessage>, dme::PruneError>,
                        > {
                            let tp = self.tp.clone();
                            let peer = self.chat_peer;
                            let self_id = self.self_id;
                            let history_self = self.history_self.clone();
                            Box::pin(async move {
                                let msgs = fetch_history(
                                    &tp,
                                    peer,
                                    limit as usize,
                                    self_id,
                                )
                                .await;
                                history_self.store(
                                    msgs.iter()
                                        .filter(|m| m.from_is_self)
                                        .count() as i64,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                                eprintln!(
                                    "musemaid: dme history {} msgs, {} from self",
                                    msgs.len(),
                                    msgs.iter().filter(|m| m.from_is_self).count()
                                );
                                Ok(msgs
                                    .into_iter()
                                    .map(|m| dme::HistoryMessage {
                                        id: m.id,
                                        from_self: m.from_is_self,
                                    })
                                    .collect())
                            })
                        }
                        fn search_own_messages(
                            &self,
                            _chat_id: i64,
                            min_id: i64,
                        ) -> BoxFuture<'_, Result<Vec<i64>, dme::PruneError>>
                        {
                            let tp = self.tp.clone();
                            let peer = self.chat_peer;
                            let self_id = self.self_id;
                            // Ambient self ref has no access hash and
                            // search may reject it; prefer the real
                            // sender peer from the command message.
                            let from = self
                                .sender_peer
                                .unwrap_or_else(|| {
                                    PeerId::self_user().to_ambient_ref()
                                });
                            let count = self.count;
                            let history_self = self.history_self.clone();
                            Box::pin(async move {
                                // Only fetch what history did not
                                // already cover (+slack for dupes).
                                let covered = history_self
                                    .load(std::sync::atomic::Ordering::Relaxed)
                                    .min(count.max(0));
                                let cap = if count > 0 {
                                    (count + 5) as usize
                                } else {
                                    10_000
                                };
                                let msgs = if cap <= 5 && covered >= count && count > 0 {
                                    Vec::new()
                                } else {
                                    search_messages(
                                        &tp,
                                        peer,
                                        Some(from),
                                        min_id as i32,
                                        self_id,
                                        cap,
                                    )
                                    .await
                                };
                                eprintln!(
                                    "musemaid: dme search {} own msgs",
                                    msgs.len()
                                );
                                Ok(msgs.into_iter().map(|m| m.id).collect())
                            })
                        }
                        fn delete_messages(
                            &self,
                            _chat_id: i64,
                            ids: Vec<i64>,
                        ) -> BoxFuture<'_, Result<(), dme::PruneError>> {
                            let tp = self.tp.clone();
                            let peer = self.chat_peer;
                            Box::pin(async move {
                                let ids: Vec<i32> =
                                    ids.iter().map(|id| *id as i32).collect();
                                tp.delete(peer, &ids)
                                    .await
                                    .map_err(dme::PruneError::Other)
                            })
                        }
                        fn log(&self, text: String) -> BoxFuture<'_, ()> {
                            let tp = self.tp.clone();
                            Box::pin(async move { tp.log(&text).await })
                        }
                        fn send_notify(
                            &self,
                            _chat_id: i64,
                            text: String,
                            message_thread_id: Option<i64>,
                        ) -> BoxFuture<'_, Result<i64, dme::PruneError>> {
                            let tp = self.tp.clone();
                            let peer = self.chat_peer;
                            Box::pin(async move {
                                tp.send_text_in_thread(
                                    peer,
                                    &text,
                                    None,
                                    message_thread_id
                                        .and_then(|id| i32::try_from(id).ok()),
                                )
                                .await
                                .map(|id| id as i64)
                                .map_err(dme::PruneError::Other)
                            })
                        }
                        fn sleep_one_second(&self) -> BoxFuture<'_, ()> {
                            Box::pin(async {
                                tokio::time::sleep(Duration::from_secs(1)).await
                            })
                        }
                        fn delete_notification(
                            &self,
                            _chat_id: i64,
                            message_id: i64,
                        ) -> BoxFuture<'_, Result<(), dme::PruneError>> {
                            let tp = self.tp.clone();
                            let peer = self.chat_peer;
                            Box::pin(async move {
                                tp.delete(peer, &[message_id as i32])
                                    .await
                                    .map_err(dme::PruneError::Other)
                            })
                        }
                    }
                    let count = dme::plan(
                        &inv.command.args,
                        inv.reply_to_message_id.map(|id| id as i64),
                        inv.message_id as i64,
                    )
                    .map(|p| p.count)
                    .unwrap_or(0);
                    let backend = Backend {
                        tp: tp.clone(),
                        chat_peer: inv.chat_peer,
                        self_id: inv.self_id,
                        sender_peer: inv.sender_peer,
                        count,
                        history_self: std::sync::Arc::new(
                            std::sync::atomic::AtomicI64::new(0),
                        ),
                    };
                    let req = dme::DmeRequest {
                        chat_id: inv.chat_id,
                        message_id: inv.message_id as i64,
                        args: inv.command.args.clone(),
                        reply_to_message_id: inv
                            .reply_to_message_id
                            .map(|id| id as i64),
                        message_thread_id: inv.thread_id.map(|id| id as i64),
                    };
                    match dme::run_dme(&backend, &req, &dme::PruneStrings::EN)
                        .await
                    {
                        Ok(musemaid_core::plugin::PluginOutcome::Edit(text)) => {
                            edit(text)
                        }
                        Ok(musemaid_core::plugin::PluginOutcome::Reply(text)) => {
                            vec![Action::Reply(text)]
                        }
                        Ok(musemaid_core::plugin::PluginOutcome::None) => Vec::new(),
                        Err(e) => edit(format!("dme: {}", md_escape(&e.to_string()))),
                    }
                })
            }),
        );
    }

    fn register_nmsl(r: &mut CommandRegistry) {
        let nmsl_meta = meta("nmsl", nmsl::description_text(true), nmsl::parameters_text(true), true, true).groups_only(true);
        r.register(
            nmsl_meta,
            handler(move |inv, tp| {
                let inv = inv.clone();
                let tp = tp.clone();
                Box::pin(async move {
                    struct Backend {
                        tp: Transport,
                        chat_peer: PeerRef,
                        target_peer: Option<PeerRef>,
                    }
                    impl nmsl::NmslBackend for Backend {
                        fn ban_chat_member(
                            &self,
                            _chat_id: i64,
                            _user_id: i64,
                        ) -> BoxFuture<'_, Result<(), nmsl::NmslError>> {
                            let tp = self.tp.clone();
                            let chat = self.chat_peer;
                            let target = self.target_peer;
                            Box::pin(async move {
                                let Some(target) = target else {
                                    return Err(nmsl::NmslError::Other(
                                        "target peer unresolved".into(),
                                    ));
                                };
                                tp.client()
                                    .set_banned_rights(chat, target)
                                    .view_messages(false)
                                    .await
                                    .map(|_| ())
                                    .map_err(|e| {
                                        if e.to_string()
                                            .contains("CHAT_ADMIN_REQUIRED")
                                        {
                                            nmsl::NmslError::ChatAdminRequired
                                        } else {
                                            nmsl::NmslError::Other(e.to_string())
                                        }
                                    })
                            })
                        }
                        fn delete_user_history(
                            &self,
                            _chat_id: i64,
                            _user_id: i64,
                        ) -> BoxFuture<'_, Result<(), nmsl::NmslError>> {
                            let tp = self.tp.clone();
                            let chat = self.chat_peer;
                            let target = self.target_peer;
                            Box::pin(async move {
                                if let Some(target) = target {
                                    let _ = tp
                                        .client()
                                        .invoke(
                                            &tl::functions::channels::DeleteParticipantHistory {
                                                channel: chat.into(),
                                                participant: target.into(),
                                            },
                                        )
                                        .await;
                                }
                                Ok(())
                            })
                        }
                        fn edit_message(
                            &self,
                            _chat_id: i64,
                            message_id: i64,
                            text: String,
                        ) -> BoxFuture<'_, Result<(), nmsl::NmslError>> {
                            let tp = self.tp.clone();
                            let peer = self.chat_peer;
                            Box::pin(async move {
                                tp.client()
                                    .edit_message(
                                        peer,
                                        message_id as i32,
                                        markdown_input(&text),
                                    )
                                    .await
                                    .map_err(|e| {
                                        nmsl::NmslError::Other(e.to_string())
                                    })
                            })
                        }
                        fn delete_message(
                            &self,
                            _chat_id: i64,
                            message_id: i64,
                        ) -> BoxFuture<'_, Result<(), nmsl::NmslError>> {
                            let tp = self.tp.clone();
                            let peer = self.chat_peer;
                            Box::pin(async move {
                                tp.delete(peer, &[message_id as i32])
                                    .await
                                    .map_err(nmsl::NmslError::Other)
                            })
                        }
                        fn sleep(&self, secs: u64) -> BoxFuture<'_, ()> {
                            Box::pin(async move {
                                tokio::time::sleep(Duration::from_secs(secs))
                                    .await
                            })
                        }
                    }
                    let target = inv.reply.as_ref().and_then(|reply| {
                        if reply.sender_is_chat {
                            None
                        } else {
                            reply.sender_id.map(|user_id| nmsl::BanTarget {
                                user_id,
                                mention: match &reply.sender_first_name {
                                    Some(first) => format!(
                                        "[{}](tg://user?id={user_id})", md_escape(first)
                                    ),
                                    None => user_id.to_string(),
                                },
                                chat_title: inv.chat_title.clone(),
                            })
                        }
                    });
                    let backend = Backend {
                        tp: tp.clone(),
                        chat_peer: inv.chat_peer,
                        target_peer: inv
                            .reply
                            .as_ref()
                            .and_then(|reply| reply.sender_peer),
                    };
                    match nmsl::run_nmsl(
                        &backend,
                        inv.chat_id,
                        inv.message_id as i64,
                        target,
                        true,
                    )
                    .await
                    {
                        Ok(musemaid_core::plugin::PluginOutcome::Edit(text)) => {
                            edit(text)
                        }
                        Ok(_) => Vec::new(),
                        Err(e) => edit(nmsl::format_error(&e.to_string(), true)),
                    }
                })
            }),
        );
    }

    // --------------------------------------------------------------
    // autochangename background job (opt-in)
    // --------------------------------------------------------------

    pub struct AutoChangeNameJob {
        config: musemaid_core::AutoChangeNameConfig,
        state_path: PathBuf,
        config_path: Option<PathBuf>,
    }

    fn toml_escape(s: &str) -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"")
    }

    /// Persist an extracted base_name back into the TOML config
    /// ([autochangename] section), atomically, mode preserved-ish
    /// (0600: the file holds credentials).
    fn persist_base_to_config(path: &Path, base: &str) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let line = format!("base_name = \"{}\"", toml_escape(base));
        let mut out: Vec<String> = Vec::new();
        let mut in_section = false;
        let mut done = false;
        for l in text.lines() {
            let t = l.trim();
            if t.starts_with('[') {
                if in_section && !done {
                    out.push(line.clone());
                    done = true;
                }
                in_section = t == "[autochangename]";
            } else if in_section && t.starts_with("base_name") && !done {
                out.push(line.clone());
                done = true;
                continue;
            }
            out.push(l.to_string());
        }
        if !done {
            if in_section {
                out.push(line);
            } else {
                out.push(String::new());
                out.push("[autochangename]".to_string());
                out.push(line);
            }
        }
        let tmp = path.with_extension("toml.tmp");
        if std::fs::write(&tmp, out.join("\n") + "\n").is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &tmp,
                    std::fs::Permissions::from_mode(0o600),
                );
            }
            if std::fs::rename(&tmp, path).is_ok() {
                eprintln!(
                    "musemaid: autochangename: base_name persisted to {}",
                    path.display()
                );
            }
        }
    }

    impl AutoChangeNameJob {
        fn load_state(&self) -> autochangename::PersistedState {
            std::fs::read_to_string(&self.state_path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default()
        }

        fn save_state(&self, state: &autochangename::PersistedState) {
            if let Ok(text) = serde_json::to_string(state) {
                let tmp = self.state_path.with_extension("json.tmp");
                if std::fs::write(&tmp, text).is_ok() {
                    let _ = std::fs::rename(&tmp, &self.state_path);
                }
            }
        }
    }

    impl BackgroundJob for AutoChangeNameJob {
        fn name(&self) -> &'static str {
            autochangename::JOB_ID
        }

        fn run<'a>(
            &'a self,
            transport: Transport,
            shutdown: Arc<std::sync::atomic::AtomicBool>,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let mut state = self.load_state();
                let mut fail_streak: u32 = 0;
                loop {
                    if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let mut sleep_secs =
                        autochangename::seconds_until_next_minute(now_unix()) as u64 + 1;
                    // Read current profile first: manual-rename
                    // detection compares against what we last wrote.
                    let me = transport.client().get_me().await;
                    match me {
                        Err(e) => {
                            eprintln!(
                                "musemaid: autochangename: get_me: {}",
                                autochangename::format_failure_log(&e.to_string())
                            );
                            if let Some(wait) =
                                autochangename::flood_wait_secs(&e.to_string())
                            {
                                sleep_secs = sleep_secs.max(wait + 5);
                            }
                        }
                        Ok(me) => {
                            let cur_first =
                                me.first_name().unwrap_or_default().to_string();
                            let cur_last = me
                                .last_name()
                                .map(str::trim)
                                .filter(|l| !l.is_empty())
                                .map(str::to_string);
                            match autochangename::plan_round(
                                &cur_first,
                                cur_last.as_deref(),
                                &state,
                                self.config.base_name.as_deref(),
                                self.config.pause_on_manual,
                            ) {
                                autochangename::RoundPlan::PauseManual(e) => {
                                    eprintln!(
                                        "musemaid: autochangename: manual rename detected ({cur_first:?} / {cur_last:?}); pausing one round, new base {:?}",
                                        e.base
                                    );
                                    state.base = Some(e.base.clone());
                                    state.use_last = e.use_last;
                                    state.last_first = Some(cur_first);
                                    state.last_last = cur_last;
                                    self.save_state(&state);
                                    if self.config.base_name.is_none() {
                                        if let Some(path) = &self.config_path {
                                            persist_base_to_config(path, &e.base);
                                        }
                                    }
                                }
                                autochangename::RoundPlan::Rename {
                                    base,
                                    use_last,
                                } => {
                                    if base.trim().is_empty() {
                                        eprintln!(
                                            "musemaid: autochangename: empty base name; skipping (set [autochangename] base_name)"
                                        );
                                    } else {
                                        match autochangename::wall_time(
                                            &self.config.timezone,
                                            now_unix(),
                                        ) {
                                            Err(e) => {
                                                eprintln!(
                                                    "musemaid: autochangename: {e}; skipping"
                                                );
                                            }
                                            Ok(t) => {
                                                let suffix = autochangename::render_name_with_base(
                                                    &self.config.template,
                                                    &base,
                                                    t.hour,
                                                    t.minute,
                                                );
                                                let (first, last) =
                                                    autochangename::compose(
                                                        &base, use_last, &suffix,
                                                    );
                                                if first == cur_first
                                                    && last == cur_last
                                                {
                                                    state.base =
                                                        Some(base.clone());
                                                    state.use_last = use_last;
                                                    state.last_first =
                                                        Some(first);
                                                    state.last_last = last;
                                                    self.save_state(&state);
                                                    fail_streak = 0;
                                                } else {
                                                    let result = transport
                                                        .client()
                                                        .invoke(&tl::functions::account::UpdateProfile {
                                                            first_name: Some(first.clone()),
                                                            // Some("") clears
                                                            // last_name so the
                                                            // suffix stays last.
                                                            last_name: Some(last.clone().unwrap_or_default()),
                                                            about: None,
                                                        })
                                                        .await;
                                                    match result {
                                                        Ok(user) => {
                                                            let (actual_first, actual_last) =
                                                                match &user {
                                                                    tl::enums::User::User(u) => (
                                                                        u.first_name.clone().unwrap_or_default(),
                                                                        u.last_name.clone().filter(|l| !l.trim().is_empty()),
                                                                    ),
                                                                    tl::enums::User::Empty(_) => (String::new(), None),
                                                                };
                                                            if actual_first == first
                                                                && actual_last == last
                                                            {
                                                                eprintln!(
                                                                    "musemaid: autochangename: {actual_first} / {actual_last:?}"
                                                                );
                                                                let extracted = self.config.base_name.is_none()
                                                                    && state.base.as_deref() != Some(base.as_str());
                                                                state.base = Some(base.clone());
                                                                state.use_last = use_last;
                                                                state.last_first = Some(actual_first);
                                                                state.last_last = actual_last;
                                                                self.save_state(&state);
                                                                if extracted {
                                                                    if let Some(path) = &self.config_path {
                                                                        persist_base_to_config(path, &base);
                                                                    }
                                                                }
                                                                fail_streak = 0;
                                                            } else {
                                                                eprintln!(
                                                                    "musemaid: autochangename: {} (expected {first:?}/{last:?}, got {actual_first:?}/{actual_last:?})",
                                                                    autochangename::VERIFY_FAILED_TEXT
                                                                );
                                                            }
                                                        }
                                                        Err(e) => {
                                                            eprintln!(
                                                                "musemaid: autochangename: {}",
                                                                autochangename::format_failure_log(&e.to_string())
                                                            );
                                                            if let Some(wait) = autochangename::flood_wait_secs(&e.to_string()) {
                                                                sleep_secs = sleep_secs.max(wait + 5);
                                                            } else {
                                                                fail_streak += 1;
                                                                let backoff = 60u64
                                                                    .saturating_mul(1 << fail_streak.min(4))
                                                                    .min(900);
                                                                sleep_secs = sleep_secs.max(backoff);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Chunked sleep so shutdown stays responsive
                    // even during a long FloodWait backoff.
                    let mut remaining = sleep_secs;
                    while remaining > 0
                        && !shutdown.load(std::sync::atomic::Ordering::Relaxed)
                    {
                        let step = remaining.min(5);
                        tokio::time::sleep(Duration::from_secs(step)).await;
                        remaining -= step;
                    }
                }
            })
        }
    }

    // --------------------------------------------------------------
    // Entry
    // --------------------------------------------------------------

    pub fn run_mode(args: &Args, config: Config, prefix: &str) -> ExitCode {
        let state_path = args
            .state
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_STATE));
        let restart_state_path = PathBuf::from(format!(
            "{}.restart-pending",
            state_path.display()
        ));
        let state: Shared = Arc::new(Mutex::new(SharedState::load(
            state_path.clone(),
            &config.language,
        )));
        let started = Instant::now();
        let bundle = build_registry(&state, &config, prefix, started);

        if args.list_commands {
            for entry in bundle.registry.entries() {
                println!(
                    "{prefix}{:<12} {:<28} {}",
                    entry.meta.name,
                    entry.meta.permission_name(),
                    entry.meta.description.lines().next().unwrap_or("")
                );
            }
            println!("{} commands", bundle.registry.len());
            return ExitCode::SUCCESS;
        }

        let session_path = args
            .session
            .clone()
            .or_else(|| std::env::var_os("MUSEMAID_SESSION").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_SESSION));
        let autochangename_config = config.autochangename.clone();
        let mut options = RuntimeOptions::new(config);
        options.restart_state_path = Some(restart_state_path);
        options.restart_en = state.lock().unwrap().is_en();
        options.session_path = session_path;
        options.prefix = Some(prefix.to_string());
        options.sudo_prefix = args
            .sudo_prefix
            .clone()
            .unwrap_or_else(|| prefix.to_string());
        options.proxy_url = args
            .proxy
            .clone()
            .or_else(|| std::env::var("MUSEMAID_PROXY").ok())
            .filter(|p| !p.trim().is_empty());

        let authorizer: Arc<dyn SudoAuthorizer> =
            Arc::new(StateAuthorizer(state.clone()));
        let alias_state = state.clone();
        let resolve_alias: Arc<dyn Fn(&str) -> Option<String> + Send + Sync> =
            Arc::new(move |name: &str| {
                alias_state
                    .lock()
                    .unwrap()
                    .aliases
                    .map
                    .iter()
                    // Python alias semantics: `alias set dc d`
                    // renames the command to ~d; typed name is the
                    // alias (dst), resolve back to the real command.
                    .find(|(_, dst)| dst == name)
                    .map(|(src, _)| src.clone())
            });
        let avoid_state = state.clone();
        let on_incoming: Arc<dyn Fn(i64) -> IncomingDecision + Send + Sync> =
            Arc::new(move |chat_id: i64| {
                let guard = avoid_state.lock().unwrap();
                let actions = avoid::on_incoming(&guard.avoid, chat_id);
                IncomingDecision {
                    mark_read: actions.iter().any(|a| {
                        matches!(a, builtins_a::Action::ReadChatHistory(_))
                    }),
                    delete_message: actions
                        .iter()
                        .any(|a| matches!(a, builtins_a::Action::SafeDelete)),
                }
            });
        let mut jobs: Vec<Arc<dyn BackgroundJob>> = Vec::new();
        if args.autochangename || autochangename_config.enabled {
            jobs.push(Arc::new(AutoChangeNameJob {
                config: autochangename_config,
                state_path: PathBuf::from(format!(
                    "{}.autochangename.json",
                    state_path.display()
                )),
                config_path: args
                    .config
                    .clone()
                    .filter(|p| p.extension().is_some_and(|e| e == "toml")),
            }));
        }

        match musemaid_telegram::run_runtime_blocking(
            options,
            bundle.registry,
            authorizer,
            resolve_alias,
            on_incoming,
            jobs,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("musemaid: {e}");
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(feature = "login")]
fn run_mode(args: &Args, config: Config, prefix: &str) -> ExitCode {
    wiring::run_mode(args, config, prefix)
}
