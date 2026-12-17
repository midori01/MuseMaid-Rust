//! Plugin trait, registry and dispatch.
//!
//! Plugins receive a transport-agnostic [`CommandContext`] and return
//! a [`PluginOutcome`]; `musemaid-telegram` is responsible for turning
//! outcomes into message edits/replies. Handlers are async (boxed
//! futures) because nearly every real plugin does network I/O, but
//! musemaid-core itself stays runtime-agnostic — no tokio dependency here.

use crate::command::ParsedCommand;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Everything a plugin needs about the triggering message.
/// IDs follow Telegram conventions (negative = group/channel).
#[derive(Debug, Clone)]
pub struct CommandContext {
    pub chat_id: i64,
    pub message_id: i64,
    pub sender_id: i64,
    /// Message this command replies to, if any (dc/ip use it).
    pub reply_to_message_id: Option<i64>,
    pub command: ParsedCommand,
}

impl CommandContext {
    pub fn is_private(&self) -> bool {
        self.chat_id > 0
    }
}

/// What the transport layer should do after a plugin runs.
/// MuseMaid convention: edit the command message in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginOutcome {
    /// Edit the command message to this text.
    Edit(String),
    /// Send a new message (rare; e.g. media plugins send then delete).
    Reply(String),
    /// Do nothing (plugin handled side effects itself / Phase 1 stub).
    None,
}

pub trait Plugin: Send + Sync {
    /// Primary command name, lowercase, without prefix (e.g. "dc").
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn aliases(&self) -> &'static [&'static str] {
        &[]
    }
    fn handle<'a>(&'a self, ctx: &'a CommandContext) -> BoxFuture<'a, PluginOutcome>;
}

#[derive(Default)]
pub struct Registry {
    plugins: HashMap<&'static str, Arc<dyn Plugin>>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a plugin under its name and aliases.
    /// Panics on duplicate registration — that is a programming error
    /// we want at startup, not silently shadowed commands.
    pub fn register(&mut self, plugin: Arc<dyn Plugin>) {
        for key in std::iter::once(plugin.name()).chain(plugin.aliases().iter().copied()) {
            assert!(
                self.plugins.insert(key, Arc::clone(&plugin)).is_none(),
                "duplicate plugin command registered: {key}"
            );
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Plugin>> {
        self.plugins.get(name).map(Arc::clone)
    }

    /// Unique primary command names, sorted (for help output).
    pub fn command_names(&self) -> Vec<&'static str> {
        let mut names: Vec<&'static str> =
            self.plugins.values().map(|p| p.name()).collect();
        names.sort_unstable();
        names.dedup();
        names
    }

    pub fn len(&self) -> usize {
        self.command_names().len()
    }

    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// Dispatch a parsed command. `None` = unknown command (caller
    /// decides whether to stay silent, matching Python behaviour of
    /// ignoring unknown commands).
    pub async fn dispatch(&self, ctx: &CommandContext) -> Option<PluginOutcome> {
        let plugin = self.get(&ctx.command.name)?;
        Some(plugin.handle(ctx).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::parse_command;
    use std::task::{Context, Poll, Wake};

    struct NoopWaker;
    impl Wake for NoopWaker {
        fn wake(self: Arc<Self>) {}
    }

    /// Minimal block_on for immediately-ready futures in tests;
    /// musemaid-core deliberately has no runtime dependency.
    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = Box::pin(fut);
        let waker = Arc::new(NoopWaker).into();
        let mut cx = Context::from_waker(&waker);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(v) => return v,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    struct Echo;
    impl Plugin for Echo {
        fn name(&self) -> &'static str {
            "echo"
        }
        fn description(&self) -> &'static str {
            "echo args"
        }
        fn aliases(&self) -> &'static [&'static str] {
            &["e"]
        }
        fn handle<'a>(&'a self, ctx: &'a CommandContext) -> BoxFuture<'a, PluginOutcome> {
            Box::pin(async move { PluginOutcome::Edit(ctx.command.raw_args.clone()) })
        }
    }

    fn ctx(text: &str) -> CommandContext {
        CommandContext {
            chat_id: -1001,
            message_id: 42,
            sender_id: 7,
            reply_to_message_id: None,
            command: parse_command(text, "-").unwrap(),
        }
    }

    #[test]
    fn dispatch_by_name_and_alias() {
        let mut r = Registry::new();
        r.register(Arc::new(Echo));
        assert_eq!(r.command_names(), vec!["echo"]);
        assert_eq!(
            block_on(r.dispatch(&ctx("-echo hi there"))),
            Some(PluginOutcome::Edit("hi there".into()))
        );
        assert_eq!(
            block_on(r.dispatch(&ctx("-e yo"))),
            Some(PluginOutcome::Edit("yo".into()))
        );
    }

    #[test]
    fn unknown_command_dispatches_to_none() {
        let r = Registry::new();
        assert_eq!(block_on(r.dispatch(&ctx("-nope"))), None);
    }

    #[test]
    #[should_panic(expected = "duplicate plugin command")]
    fn duplicate_registration_panics() {
        let mut r = Registry::new();
        r.register(Arc::new(Echo));
        r.register(Arc::new(Echo));
    }
}
