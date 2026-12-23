use std::future::Future;
use std::pin::Pin;

use anyhow::Result;

use crate::context::Ctx;

mod account;
mod avoid;
mod countries;
mod dc;
mod eatx;
mod help;
mod info;
mod ip;
mod nmsl;
mod prune;
mod speedtest;
mod status;
mod sudo;
mod sum;
mod system;
mod time;
mod update;

type Handler = for<'a> fn(&'a Ctx) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

pub struct Command {
    pub name: &'static str,
    /// Permission root; `system` and `plugins_root` hold the privileged ones.
    pub root: &'static str,
    pub parameters: &'static str,
    pub description: &'static str,
    pub run: Handler,
}

impl Command {
    pub fn permission(&self) -> String {
        format!("{}.{}", self.root, self.name)
    }
}

pub fn find(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|command| command.name == name)
}

macro_rules! commands {
    ($($root:ident.$name:ident($parameters:literal) $run:path, $description:expr;)*) => {
        &[$(Command {
            name: stringify!($name),
            root: stringify!($root),
            parameters: $parameters,
            description: $description,
            run: |ctx| Box::pin($run(ctx)),
        }),*]
    };
}

const PRUNE_OWN: &str = "Delete your last n messages in this chat, or everything you sent since the message you reply to.";

/// Sorted by name.
pub static COMMANDS: &[Command] = commands! {
    system.alias("{list|del|set} <source> <to>") help::alias, "Redirect original command.";
    system.backup("") system::backup, "Send a backup of the state files to the log channel.";
    system.block("(username/uid/reply)") account::block, "Block an user.";
    plugins.dc("") dc::run, "View this group's DC distribution, or see which DC the person you replied to is on";
    system.del("") prune::del, "Delete the message you replied to in the current conversation. (Need to reply to a message)";
    system.deny("<true|false|status>") avoid::deny, "Toggles denying of chat: incoming messages are deleted.";
    system.dme("<quantity>") prune::own, PRUNE_OWN;
    modules.ghost("<true|false|status>") avoid::ghost, "Toggles ghosting of chat: incoming messages are marked as read.";
    modules.help("<command>") help::help, "Shows a list of commands or help string of a single command.";
    modules.help_raw("<command>") help::help, "Shows a list of commands or help string of a single command.";
    modules.id("") info::id, "Get various information about a message.";
    plugins.ip("[ip/domain]") ip::run, "IPINFO (or reply to a message)";
    modules.log("<string>") info::log, "silently forward a message to the log.";
    plugins_root.nmsl("") nmsl::run, "Ban the author of the replied-to message and delete their history (groups only)";
    modules.ping("") status::ping, "Estimate ping between Telegram and MuseMaid-Rust (Message and Packet)";
    modules.pingdc("") status::pingdc, "Test your server to the delay of the telegram data servers.";
    modules.profile("<username>") account::profile, "Shows user profile in a large message.";
    system.prune("") prune::range, "Delete all messages from the one you reply to up to the latest. (Without admin rights only your own messages)";
    modules.re("<number of times>") info::repeat, "Reread the reply message in the current conversation. (Need to reply to a message)";
    system.restart("") system::restart, "Restart MuseMaid-Rust";
    plugins_root.s("") speedtest::run, "Run the speedtest script and send the result.";
    system.selfprune("<quantity>") prune::own, PRUNE_OWN;
    system.send_log("") system::send_log, "Send the service log to this chat.";
    system.service("[name]") system::service, "Show service details.";
    system.sh("<command>") system::sh, "Remotely execute Shell commands on Telegram.";
    modules.stats("") status::stats, "View conversation statistics.";
    modules.status("") status::status, "Output the running status of MuseMaid-Rust.";
    system.sudo("{on|off|add|remove|gaddp|gaddu|gdelp|gdelu|glist|grename|uaddp|udelp|list}") sudo::run, "Allow other users to use your MuseMaid-Rust.";
    plugins.sum("[n] [zh|en|ja]") sum::run, "Summarize the last n messages (default 100, max 1000); usage -sum [n] [zh|en|ja], default zh";
    modules.sysinfo("") status::sysinfo, "Retrieve system information through fastfetch (preferred) or neofetch.";
    modules.time("<area>") time::run, "Display the time in a specific area. If the parameter is empty, the configuration value will be displayed by default.";
    system.unblock("(username/uid/reply)") account::unblock, "Unblock an user.";
    system.update("[force]") update::run_update, "Update MuseMaid-Rust from GitHub releases";
    modules.uslog("<string>") info::uslog, "forward a message to the log.";
    plugins.x("[username/uid] [template]") eatx::run, "Generate an \"eat avatar\" image of a user, the replied sender or yourself. \
        [template]: an id; .id also rotates the avatar. Management: ! lists templates, -id sets and - clears the default, \
        /url subscribes to a config, / updates it, /id,id updates templates, /delete unsubscribes";
    system.yourprune("<quantity>") prune::theirs, "Delete the last n messages of the user you reply to in this chat.";
};
