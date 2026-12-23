//! Sudo users, permissions, aliases and ghosted/denied chats, stored as
//! `key=value` lines.

use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::{bail, ensure, Result};

use crate::commands::COMMANDS;
use crate::util::write_private;

pub const DEFAULT_GROUP: &str = "default";
const ROOTS: [&str; 4] = ["modules", "system", "plugins", "plugins_root"];

#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    /// User or chat id, or group name.
    pub subject: String,
    pub object: String,
    pub ejection: bool,
}

impl Policy {
    /// The permission as typed: a leading `-` denies.
    pub fn permission(&self) -> String {
        format!("{}{}", if self.ejection { "-" } else { "" }, self.object)
    }
}

#[derive(Default)]
pub struct State {
    path: PathBuf,
    pub sudo_enabled: bool,
    pub sudo: Vec<i64>,
    /// `(id, group)`.
    pub roles: Vec<(String, String)>,
    pub policies: Vec<Policy>,
    /// `ghosted.chat_id.<id>` and `denied.chat_id.<id>`.
    pub avoid: BTreeSet<String>,
    /// `(command, typed name)`.
    pub aliases: Vec<(String, String)>,
}

impl State {
    pub fn load(path: PathBuf) -> Result<Self> {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => bail!("cannot read {}: {e}", path.display()),
        };
        Ok(Self { path, ..Self::parse(&text) })
    }

    fn parse(text: &str) -> Self {
        let mut state = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let fields: Vec<&str> = value.split('\t').collect();
            match (key, fields.as_slice()) {
                ("sudo_enabled", _) => state.sudo_enabled = value == "1",
                ("sudo", _) => state.sudo = value.split(',').filter_map(|id| id.trim().parse().ok()).collect(),
                ("role", [id, group]) => state.roles.push((id.to_string(), group.to_string())),
                ("policy", [subject, object, act]) => state.policies.push(Policy {
                    subject: subject.to_string(),
                    object: object.to_string(),
                    ejection: *act == "ejection",
                }),
                ("avoid", _) => {
                    state.avoid.insert(value.into());
                }
                ("alias", [command, name]) => state.aliases.push((command.to_string(), name.to_string())),
                _ => {}
            }
        }
        state
    }

    fn serialize(&self) -> String {
        let sudo: Vec<String> = self.sudo.iter().map(i64::to_string).collect();
        let mut lines = vec![format!("sudo_enabled={}", u8::from(self.sudo_enabled)), format!("sudo={}", sudo.join(","))];
        lines.extend(self.roles.iter().map(|(id, group)| format!("role={id}\t{group}")));
        lines.extend(self.policies.iter().map(|p| {
            format!("policy={}\t{}\t{}", p.subject, p.object, if p.ejection { "ejection" } else { "access" })
        }));
        lines.extend(self.avoid.iter().map(|key| format!("avoid={key}")));
        lines.extend(self.aliases.iter().map(|(command, name)| format!("alias={command}\t{name}")));
        lines.join("\n") + "\n"
    }

    pub fn save(&self) -> Result<()> {
        Ok(write_private(&self.path, self.serialize().as_bytes())?)
    }

    pub fn alias(&self, name: &str) -> Option<&str> {
        self.aliases.iter().find(|(_, alias)| alias == name).map(|(command, _)| command.as_str())
    }

    /// May this sender, or anyone in this chat, use the command?
    pub fn authorizes(&self, sender_id: i64, chat_id: i64, permission: &str) -> bool {
        self.sudo_enabled && self.sudo_identity(sender_id, chat_id).is_some_and(|id| self.permits(id, permission))
    }

    /// The listed id that applies: the sender's own, else the chat's.
    fn sudo_identity(&self, sender_id: i64, chat_id: i64) -> Option<i64> {
        [sender_id, chat_id].into_iter().find(|id| self.sudo.contains(id))
    }

    fn permits(&self, id: i64, permission: &str) -> bool {
        let id = id.to_string();
        let mut subjects = self.groups(&id);
        subjects.push(&id);
        let matches = |object: &str, ejection: bool| {
            self.policies
                .iter()
                .any(|p| p.ejection == ejection && p.object == object && subjects.contains(&p.subject.as_str()))
        };
        let root = permission.split('.').next().unwrap_or_default();
        (matches(root, false) || matches(permission, false)) && !matches(permission, true)
    }

    pub fn groups(&self, id: &str) -> Vec<&str> {
        self.roles.iter().filter(|(user, _)| user == id).map(|(_, group)| group.as_str()).collect()
    }

    pub fn policies_of<'a>(&'a self, subject: &'a str) -> impl Iterator<Item = &'a Policy> {
        self.policies.iter().filter(move |p| p.subject == subject)
    }

    pub fn join(&mut self, id: i64, group: &str) {
        let role = (id.to_string(), group.to_string());
        if !self.roles.contains(&role) {
            self.roles.push(role);
        }
    }

    pub fn leave(&mut self, id: i64, group: &str) {
        let id = id.to_string();
        self.roles.retain(|(user, g)| *user != id || g != group);
    }

    pub fn grant(&mut self, subject: &str, permission: &str) -> Result<()> {
        for policy in expand(subject, permission)? {
            if !self.policies.contains(&policy) {
                self.policies.push(policy);
            }
        }
        Ok(())
    }

    pub fn revoke(&mut self, subject: &str, permission: &str) -> Result<()> {
        let revoked = expand(subject, permission)?;
        self.policies.retain(|policy| !revoked.contains(policy));
        Ok(())
    }

    pub fn rename_group(&mut self, old: &str, new: &str) {
        for (_, group) in self.roles.iter_mut().filter(|(_, group)| group == old) {
            *group = new.into();
        }
        for policy in self.policies.iter_mut().filter(|policy| policy.subject == old) {
            policy.subject = new.into();
        }
    }
}

/// Expand `[-]root.name`; one `*` in the name matches registered commands.
fn expand(subject: &str, permission: &str) -> Result<Vec<Policy>> {
    let (name, ejection) = permission.strip_prefix('-').map_or((permission, false), |name| (name, true));
    let policy = |object: String| Policy { subject: subject.into(), object, ejection };
    let Some((before, after)) = name.split_once('*') else {
        return Ok(vec![policy(name.into())]);
    };
    ensure!(!after.contains('*'), "only one * is allowed");
    ensure!(ROOTS.iter().any(|root| before.starts_with(&format!("{root}."))), "* is not allowed in the root name");
    let matched: Vec<Policy> = COMMANDS
        .iter()
        .map(|command| command.permission())
        .filter(|p| p.len() >= before.len() + after.len() && p.starts_with(before) && p.ends_with(after))
        .map(policy)
        .collect();
    ensure!(!matched.is_empty(), "no permission matches {name}");
    Ok(matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_written_by_0_2_round_trips() {
        let text = "sudo_enabled=1\nsudo=5,-100\nrole=5\tdefault\npolicy=default\tplugins.dc\taccess\n\
                    policy=5\tplugins.x\tejection\navoid=denied.chat_id.-7\nalias=dc\td\nlanguage=en\n";
        assert_eq!(State::parse(text).serialize(), text.replace("language=en\n", ""));
    }

    #[test]
    fn authorization() {
        let mut state = State { sudo_enabled: true, sudo: vec![5, -100], ..State::default() };
        state.join(5, DEFAULT_GROUP);
        state.grant(DEFAULT_GROUP, "plugins").unwrap();
        state.grant("5", "-plugins.x").unwrap();
        state.grant("-100", "modules.ping").unwrap();
        assert!(state.authorizes(5, 1, "plugins.dc"));
        assert!(!state.authorizes(5, 1, "plugins.x"));
        assert!(!state.authorizes(5, 1, "modules.ping"));
        assert!(!state.authorizes(5, -100, "modules.ping"), "the sender's own entry wins");
        assert!(state.authorizes(6, -100, "modules.ping"));
        assert!(!state.authorizes(6, 1, "modules.ping"));
        state.sudo_enabled = false;
        assert!(!state.authorizes(5, 1, "plugins.dc"));
    }

    #[test]
    fn wildcards_match_registered_commands_only() {
        let mut state = State::default();
        state.grant("g", "modules.p*").unwrap();
        let mut granted: Vec<String> = state.policies_of("g").map(Policy::permission).collect();
        granted.sort();
        assert_eq!(granted, ["modules.ping", "modules.pingdc", "modules.profile"]);
        assert!(state.grant("g", "*.ping").is_err());
        assert!(state.grant("g", "modules.zz*").is_err());
        state.rename_group("g", "h");
        state.revoke("h", "modules.*").unwrap();
        assert!(state.policies.is_empty());
    }
}
