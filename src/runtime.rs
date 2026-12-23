use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, ensure, Context, Result};
use grammers_client::message::Message;
use grammers_client::peer::Peer;
use grammers_client::sender::UpdatesConfiguration;
use grammers_client::update::Update;
use grammers_client::Client;
use grammers_session::storages::SqliteSession;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::autochangename;
use crate::commands::{self, Command};
use crate::config::Config;
use crate::context::{App, Ctx};
use crate::markdown::{self, escape};
use crate::state::State;
use crate::telegram::{is_forum, peer_ref, reply_ids, Connection, GENERAL_TOPIC};
use crate::util::{now_unix, write_private};

/// Older commands are replays after an outage.
const MAX_COMMAND_AGE: i64 = 300;
const REMEMBERED_COMMANDS: usize = 1000;

pub struct Options {
    pub config: Config,
    pub config_path: Option<PathBuf>,
    pub session: PathBuf,
    pub state: PathBuf,
    pub prefix: String,
    pub sudo_prefix: String,
    pub proxy: Option<String>,
}

pub async fn run(options: Options) -> Result<()> {
    ensure!(options.config.has_credentials(), "api_id/api_hash are not configured");
    let proxy = options.proxy.clone().or_else(|| options.config.proxy.as_ref().map(|proxy| proxy.url()));
    let (connection, updates) =
        Connection::open(&options.session, options.config.api_id, proxy.as_deref(), false).await?;
    let result = serve(options, &connection, updates).await;
    connection.close().await;
    result
}

async fn serve(
    options: Options,
    connection: &Connection,
    updates: mpsc::Receiver<grammers_session::updates::UpdatesLike>,
) -> Result<()> {
    let client = connection.client.clone();
    let authorized = client.is_authorized().await.context("cannot reach Telegram")?;
    ensure!(authorized, "session {} is not authorized; run the login binary first", options.session.display());
    let me = client.get_me().await?;
    let log_chat = match options.config.log_chat_id {
        Some(id) => peer_ref(&connection.session, id).await,
        None => None,
    };
    let app = Arc::new(App {
        client: client.clone(),
        session: Arc::clone(&connection.session),
        prefix: options.prefix,
        sudo_prefix: options.sudo_prefix,
        self_id: me.id().bare_id().unwrap_or_default(),
        log_chat,
        state: Mutex::new(State::load(options.state.clone())?),
        state_path: options.state,
        started: Instant::now(),
        shutdown: Notify::new(),
        config: options.config,
    });
    eprintln!(
        "musemaid {}: logged in as {} ({}), prefix {:?}",
        crate::VERSION,
        me.full_name(),
        app.self_id,
        app.prefix
    );

    // Everything here runs beside the update loop and must never delay it.
    let mut background = JoinSet::new();
    background.spawn(complete_restart(client.clone(), Arc::clone(&connection.session), app.restart_path()));
    if app.config.autochangename.enabled {
        background.spawn(autochangename::run(Arc::clone(&app), options.config_path));
    }
    let public_sum = Arc::new(RwLock::new(PublicSum::new(&app.config)));
    background.spawn(warm_up(client.clone(), Arc::clone(&public_sum)));

    // Catching up fetches every channel before live updates are delivered.
    let stream = client.stream_updates(updates, UpdatesConfiguration { catch_up: false }).await;
    let mut stream = stream.map_err(|e| anyhow!("cannot read the update state: {e}"))?;
    // `next()` is not cancellation-safe: dropping it in `select!` can lose a
    // whole batch of updates, so it runs in a task of its own until shutdown.
    let (sender, mut receiver) = mpsc::channel(1024);
    let (stop, mut stopped) = oneshot::channel::<()>();
    let pump = tokio::spawn(async move {
        loop {
            let update = tokio::select! {
                update = stream.next() => update,
                _ = &mut stopped => return stream,
            };
            let failed = update.is_err();
            if sender.send(update).await.is_err() {
                return stream;
            }
            if failed {
                sleep(Duration::from_secs(1)).await;
            }
        }
    });

    let dispatcher = Arc::new(Dispatcher { app: Arc::clone(&app), public_sum, seen: Mutex::default() });
    let mut handlers = JoinSet::new();
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            () = app.shutdown.notified() => break,
            Some(result) = handlers.join_next() => report_panic(result),
            update = receiver.recv() => {
                let (message, edited) = match update {
                    Some(Ok(Update::NewMessage(message))) => (message.into_inner(), false),
                    Some(Ok(Update::MessageEdited(message))) => (message.into_inner(), true),
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => {
                        eprintln!("musemaid: updates: {e}");
                        continue;
                    }
                    None => break,
                };
                let dispatcher = Arc::clone(&dispatcher);
                handlers.spawn(async move { dispatcher.handle(message, edited).await });
            }
        }
    }

    eprintln!("musemaid: shutting down");
    background.shutdown().await;
    drop((stop, receiver));
    match timeout(Duration::from_secs(5), pump).await {
        Ok(Ok(stream)) => {
            if let Err(e) = stream.sync_update_state().await {
                eprintln!("musemaid: cannot save the update state: {e}");
            }
        }
        _ => eprintln!("musemaid: update stream did not stop, its state is not saved"),
    }
    let finish = async {
        while let Some(result) = handlers.join_next().await {
            report_panic(result);
        }
    };
    if timeout(Duration::from_secs(5), finish).await.is_err() {
        eprintln!("musemaid: abandoning running commands");
    }
    Ok(())
}

fn report_panic(result: Result<(), tokio::task::JoinError>) {
    if let Err(e) = result {
        eprintln!("musemaid: command task failed: {e}");
    }
}

/// Load all dialogs so that their access hashes are cached, and resolve the
/// public `-sum` titles.
async fn warm_up(client: Client, public_sum: Arc<RwLock<PublicSum>>) {
    let titles = public_sum.read().expect("public sum lock").titles.clone();
    loop {
        match find_groups(&client, &titles).await {
            Ok(_) if titles.is_empty() => return,
            Ok(matches) => return public_sum.write().expect("public sum lock").resolve(&matches),
            Err(e) => eprintln!("musemaid: cannot load the dialogs: {e}"),
        }
        sleep(Duration::from_secs(300)).await;
    }
}

async fn find_groups(client: &Client, titles: &[String]) -> Result<Vec<i64>> {
    let mut matches = Vec::new();
    let mut dialogs = client.iter_dialogs();
    let mut count = 0;
    while let Some(dialog) = dialogs.next().await? {
        count += 1;
        if let Peer::Group(group) = dialog.peer() {
            if group.title().is_some_and(|title| titles.iter().any(|t| t == title)) {
                matches.extend(group.id().bot_api_dialog_id());
            }
        }
    }
    eprintln!("musemaid: loaded {count} dialogs");
    Ok(matches)
}

/// Groups where every member may use `-sum`.
#[derive(Clone, Default)]
struct PublicSum {
    ids: Vec<i64>,
    titles: Vec<String>,
    /// Set once the dialogs were searched and no group had such a title yet.
    match_titles: bool,
}

impl PublicSum {
    fn new(config: &Config) -> Self {
        Self {
            ids: config.sum_public_chat_ids.clone(),
            titles: config.sum_public_chat_titles.clone(),
            match_titles: false,
        }
    }

    /// Titles are not unique: pin the one matching group, or refuse.
    fn resolve(&mut self, matches: &[i64]) {
        match matches {
            [] => {
                eprintln!("musemaid: no group is titled {:?} yet", self.titles);
                self.match_titles = true;
                return;
            }
            [id] => {
                eprintln!("musemaid: public -sum group {:?} is {id}", self.titles);
                self.ids.push(*id);
            }
            _ => eprintln!("musemaid: {:?} matches {matches:?}; set sum_public_chat_ids instead", self.titles),
        }
        self.titles.clear();
    }

    fn allows(&self, facts: &Facts) -> bool {
        let listed = self.ids.contains(&facts.chat_id)
            || (self.match_titles
                && facts.is_group
                && facts.title.is_some_and(|title| self.titles.iter().any(|t| t == title)));
        listed && facts.chat_id < 0 && facts.sender_id > 0 && !facts.sender_is_bot && !facts.edited
    }
}

/// What decides whether a message runs a command.
#[derive(Clone, Copy, Debug)]
struct Facts<'a> {
    text: &'a str,
    chat_id: i64,
    title: Option<&'a str>,
    is_group: bool,
    sender_id: i64,
    sender_is_bot: bool,
    is_self: bool,
    via_bot: bool,
    forwarded: bool,
    edited: bool,
}

struct Admitted<'a> {
    command: &'static Command,
    args: &'a str,
    public_sum: bool,
}

/// Split `<prefix><name> [args]`; the name must directly follow the prefix.
fn parse_command<'a>(text: &'a str, prefix: &str) -> Option<(String, &'a str)> {
    let rest = text.strip_prefix(prefix)?;
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    (!name.is_empty()).then(|| (name.to_ascii_lowercase(), args.trim()))
}

fn admit<'a>(
    facts: &Facts<'a>,
    prefix: &str,
    sudo_prefix: &str,
    state: &State,
    public_sum: &PublicSum,
) -> Result<Admitted<'a>, &'static str> {
    if facts.via_bot {
        return Err("via bot");
    }
    if facts.forwarded {
        return Err("forwarded");
    }
    let prefix = if facts.is_self { prefix } else { sudo_prefix };
    let (name, args) = parse_command(facts.text, prefix).ok_or("not a command")?;
    let command = commands::find(state.alias(&name).unwrap_or(&name)).ok_or("unknown command")?;
    let authorized = facts.is_self || state.authorizes(facts.sender_id, facts.chat_id, &command.permission());
    let public_sum = !authorized && command.name == "sum" && public_sum.allows(facts);
    if !authorized && !public_sum {
        return Err("not authorized");
    }
    Ok(Admitted { command, args, public_sum })
}

/// Loose check for logging only, so that a `-sum` nobody answered can be traced.
fn looks_like_sum(text: &str, prefixes: [&str; 2]) -> bool {
    let text = text.trim_start();
    let Some(rest) = prefixes.iter().find_map(|prefix| text.strip_prefix(prefix)) else {
        return false;
    };
    let word = rest.trim_start().split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next();
    word.is_some_and(|word| word.eq_ignore_ascii_case("sum"))
}

struct Dispatcher {
    app: Arc<App>,
    public_sum: Arc<RwLock<PublicSum>>,
    /// Commands already run: editing in a result must not trigger again.
    seen: Mutex<VecDeque<(i64, i32)>>,
}

impl Dispatcher {
    async fn handle(&self, message: Message, edited: bool) {
        let app = &self.app;
        let chat_id = message.peer_id().bot_api_dialog_id().unwrap_or_default();
        // Not derived from the chat: anonymous admins must not gain its rights.
        let sender_id = message.sender_id().and_then(|id| id.bot_api_dialog_id()).unwrap_or(0);
        let is_self = message.outgoing() || sender_id == app.self_id;
        if !edited && !is_self {
            self.avoid(&message, chat_id).await;
        }

        let public_sum = self.public_sum.read().expect("public sum lock").clone();
        let facts = Facts {
            text: message.text(),
            chat_id,
            title: message.peer().and_then(Peer::name),
            is_group: matches!(message.peer(), Some(Peer::Group(_))),
            sender_id,
            sender_is_bot: matches!(message.sender(), Some(Peer::User(user)) if user.is_bot()),
            is_self,
            via_bot: message.via_bot_id().is_some(),
            forwarded: message.forward_header().is_some(),
            edited,
        };
        let age = now_unix() - message.date().as_second();
        let trace = looks_like_sum(facts.text, [&app.prefix, &app.sudo_prefix]);
        let id = message.id();
        let admitted = admit(&facts, &app.prefix, &app.sudo_prefix, &app.state(), &public_sum);
        let admitted = admitted.and_then(|admitted| {
            if !edited && age > MAX_COMMAND_AGE {
                return Err("too old");
            }
            if !self.first_run(chat_id, id) {
                return Err("already handled");
            }
            Ok(admitted)
        });
        if trace {
            let decision = admitted.as_ref().map_or_else(|reason| *reason, |_| "accepted");
            let text: String = facts.text.chars().take(100).collect();
            eprintln!("musemaid: -sum {decision}: message {id}, {age}s old, {:?}", Facts { text: &text, ..facts });
        }
        let Ok(Admitted { command, args, public_sum }) = admitted else {
            return;
        };

        let peer = peer_of(&message).await;
        let (reply_id, topic) = reply_ids(message.reply_header().as_ref());
        let topic = topic.or(message.peer().is_some_and(is_forum).then_some(GENERAL_TOPIC));
        let reply = match reply_id {
            Some(_) => app.client.get_reply_to_message(&message).await.unwrap_or_else(|e| {
                eprintln!("musemaid: cannot load the replied message: {e}");
                None
            }),
            None => None,
        };
        let ctx = Ctx {
            app: Arc::clone(app),
            args: args.into(),
            answer: Mutex::new(is_self.then_some(id)),
            msg: message,
            peer,
            chat_id,
            sender_id,
            is_self,
            public_sum,
            reply_id,
            reply,
            topic,
        };
        if let Err(e) = (command.run)(&ctx).await {
            eprintln!("musemaid: {} in {chat_id}: {e:#}", command.name);
            if !public_sum {
                let _ = ctx.edit(&format!("{}: {}", command.name, escape(&format!("{e:#}")))).await;
            }
        }
    }

    fn first_run(&self, chat_id: i64, id: i32) -> bool {
        let mut seen = self.seen.lock().expect("seen lock");
        if seen.contains(&(chat_id, id)) {
            return false;
        }
        seen.push_back((chat_id, id));
        if seen.len() > REMEMBERED_COMMANDS {
            seen.pop_front();
        }
        true
    }

    /// Mark messages read in ghosted chats and delete them in denied ones.
    async fn avoid(&self, message: &Message, chat_id: i64) {
        let (ghosted, denied) = {
            let state = self.app.state();
            let flagged = |kind: &str| state.avoid.contains(&format!("{kind}.chat_id.{chat_id}"));
            (flagged("ghosted"), flagged("denied"))
        };
        if !ghosted && !denied {
            return;
        }
        let peer = peer_of(message).await;
        let mut result = Ok(());
        if ghosted {
            result = self.app.client.mark_as_read(peer).await;
        }
        if denied {
            result = result.and(self.app.client.delete_messages(peer, &[message.id()]).await.map(|_| ()));
        }
        if let Err(e) = result {
            eprintln!("musemaid: ghost/deny in {chat_id}: {e}");
        }
    }
}

async fn peer_of(message: &Message) -> grammers_session::types::PeerRef {
    if let Some(peer) = message.peer() {
        if let Ok(Some(peer)) = peer.to_ref().await {
            return peer;
        }
    }
    message.peer_id().to_ambient_ref()
}

/// The message that announced a restart, completed by the next process.
#[derive(Debug, PartialEq)]
pub struct RestartPending {
    pub chat_id: i64,
    pub message_id: i32,
    /// Markdown.
    pub text: String,
}

impl RestartPending {
    pub fn save(&self, path: &Path) -> Result<()> {
        let record = format!("{} {} en\n{}", self.chat_id, self.message_id, self.text);
        Ok(write_private(path, record.as_bytes())?)
    }

    fn parse(record: &str) -> Option<Self> {
        let (head, text) = record.split_once('\n')?;
        let mut fields = head.split_whitespace();
        let chat_id = fields.next()?.parse().ok()?;
        let message_id = fields.next()?.parse().ok()?;
        Some(Self { chat_id, message_id, text: text.into() })
    }

    fn completed(&self) -> String {
        let text = self.text.trim_end();
        match text.strip_suffix("Restarting…") {
            Some(text) => format!("{text}Restart complete."),
            None => format!("{text}\n\n> MuseMaid-Rust has been restarted."),
        }
    }
}

async fn complete_restart(client: Client, session: Arc<SqliteSession>, path: PathBuf) {
    let Ok(record) = std::fs::read_to_string(&path) else {
        return;
    };
    let pending = RestartPending::parse(&record);
    for delay in [0, 2, 5, 10, 15, 30, 30, 30] {
        sleep(Duration::from_secs(delay)).await;
        let done = match &pending {
            Some(pending) => match peer_ref(&session, pending.chat_id).await {
                Some(peer) => {
                    let message = markdown::message(&pending.completed());
                    match client.edit_message(peer, pending.message_id, message).await {
                        Err(e) if !e.is("MESSAGE_NOT_MODIFIED") => {
                            eprintln!("musemaid: cannot complete the restart message: {e}");
                            e.is("MESSAGE_ID_INVALID")
                        }
                        _ => true,
                    }
                }
                None => true,
            },
            None => true,
        };
        if done {
            // Another restart may have been requested meanwhile.
            if std::fs::read_to_string(&path).is_ok_and(|now| now == record) {
                let _ = std::fs::remove_file(&path);
            }
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::TempPath;

    const GROUP: i64 = -1_001;

    fn facts(text: &str) -> Facts<'_> {
        Facts {
            text,
            chat_id: GROUP,
            title: Some("G"),
            is_group: true,
            sender_id: 5,
            sender_is_bot: false,
            is_self: false,
            via_bot: false,
            forwarded: false,
            edited: false,
        }
    }

    fn outcome(facts: &Facts, state: &State, public_sum: &PublicSum) -> Result<(&'static str, String, bool), &'static str> {
        admit(facts, "-", "/", state, public_sum).map(|a| (a.command.name, a.args.to_string(), a.public_sum))
    }

    #[test]
    fn own_commands() {
        let mut state = State::default();
        state.aliases.push(("dc".into(), "d".into()));
        let own = |text| outcome(&Facts { is_self: true, ..facts(text) }, &state, &PublicSum::default());
        assert_eq!(own("-SH ls  -l\n"), Ok(("sh", "ls  -l".into(), false)));
        assert_eq!(own("-d force"), Ok(("dc", "force".into(), false)));
        for text in ["- dc", "-", "dc", "/dc"] {
            assert_eq!(own(text), Err("not a command"), "{text}");
        }
        assert_eq!(own("-nope"), Err("unknown command"));
        let forwarded = Facts { is_self: true, forwarded: true, ..facts("-dc") };
        assert_eq!(outcome(&forwarded, &state, &PublicSum::default()), Err("forwarded"));
    }

    #[test]
    fn others_need_sudo() {
        let mut state = State::default();
        state.sudo_enabled = true;
        state.sudo.push(5);
        state.grant("5", "plugins.dc").unwrap();
        let none = PublicSum::default();
        assert_eq!(outcome(&facts("/dc"), &state, &none), Ok(("dc", String::new(), false)));
        assert_eq!(outcome(&facts("-dc"), &state, &none), Err("not a command"));
        assert_eq!(outcome(&facts("/sh ls"), &state, &none), Err("not authorized"));
        assert_eq!(outcome(&Facts { sender_id: 0, ..facts("/dc") }, &state, &none), Err("not authorized"));
    }

    #[test]
    fn public_sum() {
        let mut state = State::default();
        let public = PublicSum { ids: vec![GROUP], ..PublicSum::default() };
        assert_eq!(outcome(&facts("/sum 5"), &state, &public), Ok(("sum", "5".into(), true)));
        for refused in [
            facts("/dc"),
            Facts { chat_id: -2, ..facts("/sum") },
            Facts { sender_id: 0, ..facts("/sum") },
            Facts { sender_id: -7, ..facts("/sum") },
            Facts { sender_is_bot: true, ..facts("/sum") },
            Facts { edited: true, ..facts("/sum") },
        ] {
            assert_eq!(outcome(&refused, &state, &public), Err("not authorized"), "{refused:?}");
        }
        state.sudo_enabled = true;
        state.sudo.push(5);
        state.grant("5", "plugins").unwrap();
        assert_eq!(outcome(&facts("/sum"), &state, &public), Ok(("sum", String::new(), false)));
    }

    #[test]
    fn public_titles_match_only_after_the_search() {
        let state = State::default();
        let unresolved = PublicSum { titles: vec!["G".into()], ..PublicSum::default() };
        let allowed = |public: &PublicSum| outcome(&facts("/sum"), &state, public).is_ok();
        assert!(!allowed(&unresolved));
        for (matches, expected) in [(&[][..], true), (&[GROUP], true), (&[-9], false), (&[GROUP, -9], false)] {
            let mut public = unresolved.clone();
            public.resolve(matches);
            assert_eq!(allowed(&public), expected, "{matches:?}");
        }
    }

    #[test]
    fn sum_lookalikes() {
        for text in ["-sum", " -SUM 5", "/sum\n", "- sum"] {
            assert!(looks_like_sum(text, ["-", "/"]), "{text}");
        }
        for text in ["-summary", "sum", "-", "-sum_x"] {
            assert!(!looks_like_sum(text, ["-", "/"]), "{text}");
        }
    }

    #[test]
    fn restart_record() {
        let path = TempPath::new(".pending");
        let pending = RestartPending { chat_id: -5, message_id: 7, text: "Updated to v1. Restarting…".into() };
        pending.save(&path).unwrap();
        let loaded = RestartPending::parse(&std::fs::read_to_string(&*path).unwrap()).unwrap();
        assert_eq!(loaded, pending);
        assert_eq!(loaded.completed(), "Updated to v1. Restart complete.");
        assert_eq!(RestartPending { text: "x".into(), ..pending }.completed(), "x\n\n> MuseMaid-Rust has been restarted.");
    }
}
