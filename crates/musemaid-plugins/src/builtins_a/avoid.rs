//! `-ghost <true|false|status>` and `-deny <true|false|status>`.
//! Port of `musemaid/modules/avoid.py`.
//!
//! Python storage: sqlite keys `ghosted.chat_id.{id}` /
//! `denied.chat_id.{id}` = `True`, deleted to unset. Two incoming
//! (non-command) handlers ride along: ghosted chats get every
//! incoming message marked read (`read_chat_history`), denied chats
//! get every incoming message deleted (`safe_delete`). Both ignore
//! edited messages and outgoing ones — that filtering is the
//! transport's, the decision is [`on_incoming`].
//!
//! `-ghost` is outgoing-only; `-deny` additionally `need_admin`.
//! That gating lives in dispatch, not here.

use super::{Action, Lang};
use std::collections::HashSet;

pub const GHOST_COMMAND: &str = "ghost";
pub const DENY_COMMAND: &str = "deny";
pub const PARAMETERS: &str = "<true|false|status>";
pub const GHOST_DESCRIPTION_KEY: &str = "ghost_des";
pub const DENY_DESCRIPTION_KEY: &str = "deny_des";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AvoidKind {
    Ghost,
    Deny,
}

impl AvoidKind {
    /// sqlite key prefix, e.g. `ghosted.chat_id.-100123`.
    pub fn key(self, chat_id: i64) -> String {
        match self {
            AvoidKind::Ghost => format!("ghosted.chat_id.{chat_id}"),
            AvoidKind::Deny => format!("denied.chat_id.{chat_id}"),
        }
    }
}

/// The sqlite flag store. `delete` returns `false` when the key was
/// absent (Python `KeyError` branch).
pub trait AvoidStore {
    fn is_set(&self, kind: AvoidKind, chat_id: i64) -> bool;
    fn set(&mut self, kind: AvoidKind, chat_id: i64);
    fn delete(&mut self, kind: AvoidKind, chat_id: i64) -> bool;
}

#[derive(Debug, Default, Clone)]
pub struct InMemoryAvoidStore {
    pub keys: HashSet<String>,
}

impl AvoidStore for InMemoryAvoidStore {
    fn is_set(&self, kind: AvoidKind, chat_id: i64) -> bool {
        self.keys.contains(&kind.key(chat_id))
    }
    fn set(&mut self, kind: AvoidKind, chat_id: i64) {
        self.keys.insert(kind.key(chat_id));
    }
    fn delete(&mut self, kind: AvoidKind, chat_id: i64) -> bool {
        self.keys.remove(&kind.key(chat_id))
    }
}

/// Handle `-ghost ...` / `-deny ...`. `args` are the tokens after
/// the command name; `self_id` is `client.get_me().id` (the
/// Saved-Messages chat cannot be flagged). Anything other than
/// exactly `true`/`false`/`status` runs the parent handler, which
/// edits in `error_prefix + arg_error` — including a valid-looking
/// single unknown token, and any wrong arity.
pub fn handle(
    store: &mut dyn AvoidStore,
    lang: Lang,
    kind: AvoidKind,
    chat_id: i64,
    self_id: i64,
    args: &[String],
) -> Vec<Action> {
    let sub = if args.len() == 1 {
        args[0].as_str()
    } else {
        ""
    };
    match sub {
        "true" => {
            if chat_id == self_id {
                return vec![Action::Edit(lang.get("ghost_e_mark").into())];
            }
            store.set(kind, chat_id);
            vec![
                Action::SafeDelete,
                Action::Log(set_log(lang, kind, chat_id)),
            ]
        }
        "false" => {
            if chat_id == self_id {
                return vec![Action::Edit(lang.get("ghost_e_mark").into())];
            }
            if !store.delete(kind, chat_id) {
                let key = match kind {
                    AvoidKind::Ghost => "ghost_e_noexist",
                    AvoidKind::Deny => "deny_e_noexist",
                };
                return vec![Action::Edit(lang.get(key).into())];
            }
            vec![
                Action::SafeDelete,
                Action::Log(cancel_log(lang, kind, chat_id)),
            ]
        }
        "status" => {
            // Python status does not check for the self chat.
            let key = match (kind, store.is_set(kind, chat_id)) {
                (AvoidKind::Ghost, true) => "ghost_e_exist",
                (AvoidKind::Ghost, false) => "ghost_e_noexist",
                (AvoidKind::Deny, true) => "deny_e_exist",
                (AvoidKind::Deny, false) => "deny_e_noexist",
            };
            vec![Action::Edit(lang.get(key).into())]
        }
        _ => vec![Action::Edit(format!(
            "{}{}",
            lang.get("error_prefix"),
            lang.get("arg_error")
        ))],
    }
}

fn set_log(lang: Lang, kind: AvoidKind, chat_id: i64) -> String {
    match kind {
        // f"{ghost_set_f} ChatID {id} {ghost_set_l}"
        AvoidKind::Ghost => format!(
            "{} ChatID {} {}",
            lang.get("ghost_set_f"),
            chat_id,
            lang.get("ghost_set_l")
        ),
        // f"ChatID {id} {deny_set}"
        AvoidKind::Deny => format!("ChatID {} {}", chat_id, lang.get("deny_set")),
    }
}

fn cancel_log(lang: Lang, kind: AvoidKind, chat_id: i64) -> String {
    match kind {
        AvoidKind::Ghost => format!(
            "{} ChatID {} {}",
            lang.get("ghost_set_f"),
            chat_id,
            lang.get("ghost_cancel")
        ),
        AvoidKind::Deny => format!("ChatID {} {}", chat_id, lang.get("deny_cancel")),
    }
}

/// Incoming-message handlers (`set_read_acknowledgement` +
/// `message_removal`). A chat can be both ghosted and denied; both
/// actions then fire, read first (registration order in Python).
pub fn on_incoming(store: &dyn AvoidStore, chat_id: i64) -> Vec<Action> {
    let mut actions = Vec::new();
    if store.is_set(AvoidKind::Ghost, chat_id) {
        actions.push(Action::ReadChatHistory(chat_id));
    }
    if store.is_set(AvoidKind::Deny, chat_id) {
        actions.push(Action::SafeDelete);
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn ghost_true_false_status_cycle() {
        let mut s = InMemoryAvoidStore::default();
        let lang = Lang::zh_cn();
        assert_eq!(
            handle(&mut s, lang, AvoidKind::Ghost, -100, 42, &args(&["status"])),
            vec![Action::Edit("emm...当前对话不存在于自动已读对话列表中。".into())]
        );
        assert_eq!(
            handle(&mut s, lang, AvoidKind::Ghost, -100, 42, &args(&["true"])),
            vec![
                Action::SafeDelete,
                Action::Log("已成功将 ChatID -100 添加到自动已读对话列表中。".into()),
            ]
        );
        assert!(s.keys.contains("ghosted.chat_id.-100"));
        assert_eq!(
            handle(&mut s, lang, AvoidKind::Ghost, -100, 42, &args(&["status"])),
            vec![Action::Edit("emm...当前对话存在于自动已读对话列表中。".into())]
        );
        assert_eq!(
            handle(&mut s, lang, AvoidKind::Ghost, -100, 42, &args(&["false"])),
            vec![
                Action::SafeDelete,
                Action::Log("已成功将 ChatID -100 从自动已读对话列表中移除。".into()),
            ]
        );
        // Second false: KeyError branch.
        assert_eq!(
            handle(&mut s, lang, AvoidKind::Ghost, -100, 42, &args(&["false"])),
            vec![Action::Edit("emm...当前对话不存在于自动已读对话列表中。".into())]
        );
    }

    #[test]
    fn deny_cycle_and_self_chat_guard() {
        let mut s = InMemoryAvoidStore::default();
        let lang = Lang::zh_cn();
        // Saved Messages (chat_id == self id) cannot be flagged,
        // for either command, either direction.
        for kind in [AvoidKind::Ghost, AvoidKind::Deny] {
            for sub in ["true", "false"] {
                assert_eq!(
                    handle(&mut s, lang, kind, 42, 42, &args(&[sub])),
                    vec![Action::Edit("在？为什么要在收藏夹里面用？".into())]
                );
            }
        }
        assert!(s.keys.is_empty());
        assert_eq!(
            handle(&mut s, lang, AvoidKind::Deny, 7, 42, &args(&["true"])),
            vec![
                Action::SafeDelete,
                Action::Log("ChatID 7 已被添加到自动拒绝对话列表中。".into()),
            ]
        );
        assert_eq!(
            handle(&mut s, lang, AvoidKind::Deny, 7, 42, &args(&["status"])),
            vec![Action::Edit("emm...当前对话在自动拒绝对话列表中。".into())]
        );
        assert_eq!(
            handle(&mut s, lang, AvoidKind::Deny, 7, 42, &args(&["false"])),
            vec![
                Action::SafeDelete,
                Action::Log("ChatID 7 已从自动拒绝对话列表中移除。".into()),
            ]
        );
        assert_eq!(
            handle(&mut s, lang, AvoidKind::Deny, 7, 42, &args(&["false"])),
            vec![Action::Edit("emm...当前对话不在自动拒绝对话列表中。".into())]
        );
    }

    #[test]
    fn bad_args_edit_error_prefix() {
        let mut s = InMemoryAvoidStore::default();
        for a in [&[][..], &["yes"][..], &["true", "extra"][..]] {
            assert_eq!(
                handle(&mut s, Lang::zh_cn(), AvoidKind::Ghost, 7, 42, &args(a)),
                vec![Action::Edit(
                    "出错了呜呜呜 ~您好像输入了一个无效的参数。".into()
                )]
            );
        }
    }

    #[test]
    fn incoming_handlers() {
        let mut s = InMemoryAvoidStore::default();
        assert!(on_incoming(&s, 7).is_empty());
        s.set(AvoidKind::Ghost, 7);
        assert_eq!(on_incoming(&s, 7), vec![Action::ReadChatHistory(7)]);
        s.set(AvoidKind::Deny, 7);
        assert_eq!(
            on_incoming(&s, 7),
            vec![Action::ReadChatHistory(7), Action::SafeDelete]
        );
        assert!(on_incoming(&s, 8).is_empty());
    }
}
