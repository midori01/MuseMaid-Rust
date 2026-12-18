//! `-sudo {on|off|add|remove|gaddp|gaddu|gdelp|gdelu|glist|grename|uaddp|udelp|list}`
//! Port of `musemaid/modules/sudo.py` plus the permission engine it
//! drives (`musemaid/group_manager.py`, casbin-backed in Python).
//!
//! Python storage: sqlite keys `sudo_list` (list of ids) and
//! `sudo_enable` (bool, key deleted when off); casbin policy CSV for
//! roles/permissions. Here both sit behind traits / an in-memory
//! engine with identical decision logic; persistence is the
//! transport's job. All sub-commands are `need_admin=True` in Python
//! (only the owner, or a sudo user holding the permission, may run
//! them) — that gate lives in dispatch, not here.

use super::{Action, Lang};
use musemaid_core::markdown::{escape as md_escape, escape_code as md_escape_code};
use std::fmt;

pub const COMMAND: &str = "sudo";
pub const PARAMETERS: &str =
    "{on|off|add|remove|gaddp|gaddu|gdelp|gdelu|glist|grename|uaddp|udelp|list}";
pub const DESCRIPTION_KEY: &str = "sudo_des";
/// Group every newly added sudo id joins (`add_user_to_group(id,
/// "default")`).
pub const DEFAULT_GROUP: &str = "default";

/// Python `dependence.get_sudo_list()` / `status_sudo()` + writes.
pub trait SudoStore {
    fn sudo_list(&self) -> Vec<i64>;
    fn set_sudo_list(&mut self, list: Vec<i64>);
    fn sudo_enabled(&self) -> bool;
    /// `true` sets `sudo_enable = True`; `false` deletes the key
    /// (Python `del sqlite["sudo_enable"]`).
    fn set_sudo_enabled(&mut self, enabled: bool);
}

#[derive(Debug, Default, Clone)]
pub struct InMemorySudoStore {
    pub list: Vec<i64>,
    pub enabled: bool,
}

impl SudoStore for InMemorySudoStore {
    fn sudo_list(&self) -> Vec<i64> {
        self.list.clone()
    }
    fn set_sudo_list(&mut self, list: Vec<i64>) {
        self.list = list;
    }
    fn sudo_enabled(&self) -> bool {
        self.enabled
    }
    fn set_sudo_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }
}

/// One casbin policy row: `p, subject, object, act, allow`.
/// `act` is `"access"` or `"ejection"` (see [`Permission`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub subject: String,
    pub object: String,
    pub act: String,
}

/// Python `group_manager.Permission`: a leading `-` means ejection
/// (deny) instead of access; `root`/`sub` split on the first `.`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permission {
    pub name: String,
    pub root: String,
    pub sub: String,
    pub enable: bool,
    pub act: &'static str,
}

impl Permission {
    pub fn new(name: &str) -> Self {
        let stripped = name.strip_prefix('-').unwrap_or(name);
        let mut parts = stripped.splitn(2, '.');
        let root = parts.next().unwrap_or("").to_string();
        let sub = parts.next().unwrap_or("").to_string();
        let enable = !name.starts_with('-');
        Permission {
            name: stripped.to_string(),
            root,
            sub,
            enable,
            act: if enable { "access" } else { "ejection" },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SudoError {
    /// Python `ValueError` from `parse_pen` / `enforce_permission`;
    /// the listener turns it into the generic run-error edit.
    InvalidPermission(String),
}

impl fmt::Display for SudoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SudoError::InvalidPermission(m) => write!(f, "invalid permission: {m}"),
        }
    }
}
impl std::error::Error for SudoError {}

/// In-memory equivalent of the casbin enforcer + `group_manager`
/// helpers. `all_permissions` is Python `static.all_permissions`
/// (one entry per registered command) and is only needed to expand
/// `root.*`-style wildcards in [`PermissionEngine::parse_pen`].
#[derive(Debug, Default, Clone)]
pub struct PermissionEngine {
    /// `g, user, group` rows, insertion-ordered like casbin's
    /// policy list (the sudo list prints roles/permissions in
    /// this order).
    pub roles: Vec<(String, String)>,
    pub policies: Vec<Policy>,
    pub all_permissions: Vec<Permission>,
}

impl PermissionEngine {
    pub fn new(all_permissions: Vec<Permission>) -> Self {
        PermissionEngine {
            all_permissions,
            ..Default::default()
        }
    }

    /// Casbin `get_roles_for_user`: direct groups only, in
    /// insertion order.
    pub fn roles_for_user(&self, user: &str) -> Vec<String> {
        self.roles
            .iter()
            .filter(|(u, _)| u == user)
            .map(|(_, g)| g.clone())
            .collect()
    }

    pub fn users_for_role(&self, group: &str) -> Vec<String> {
        self.roles
            .iter()
            .filter(|(_, g)| g == group)
            .map(|(u, _)| u.clone())
            .collect()
    }

    /// Casbin `get_permissions_for_user`: direct policies for the
    /// subject (a user id string, or a group name for `-sudo glist`,
    /// which passes the group as the subject — Python parity).
    pub fn permissions_for_user(&self, subject: &str) -> Vec<Policy> {
        self.policies
            .iter()
            .filter(|p| p.subject == subject)
            .cloned()
            .collect()
    }

    /// Casbin enforce with model `g(r.sub, p.sub) && r.obj == p.obj
    /// && r.act == p.act`: subject itself or any of its groups.
    pub fn enforce(&self, user: &str, object: &str, act: &str) -> bool {
        let mut subjects = vec![user.to_string()];
        subjects.extend(self.roles_for_user(user));
        self.policies.iter().any(|p| {
            subjects.contains(&p.subject) && p.object == object && p.act == act
        })
    }

    /// Python `enforce_permission(user, permission)`: granted when
    /// the root (`modules`/`system`/...) or the full permission is
    /// accessible, unless the full permission is ejected. Note the
    /// ejection check is only on the full name, never the root.
    pub fn enforce_permission(
        &self,
        user: i64,
        permission: &str,
    ) -> Result<bool, SudoError> {
        let data: Vec<&str> = permission.split('.').collect();
        if data.len() != 2 {
            return Err(SudoError::InvalidPermission(
                "Invalid permission format".into(),
            ));
        }
        let user = user.to_string();
        if self.enforce(&user, data[0], "access")
            && !self.enforce(&user, permission, "ejection")
        {
            return Ok(true);
        }
        Ok(self.enforce(&user, permission, "access")
            && !self.enforce(&user, permission, "ejection"))
    }

    /// Python `parse_pen`: expand a single-`*` wildcard against
    /// `all_permissions`. Python uses an unanchored regex search of
    /// the sub pattern; command names contain no regex metachars in
    /// practice, so this is a literal prefix/suffix search.
    pub fn parse_pen(&self, pen: &Permission) -> Result<Vec<Permission>, SudoError> {
        if pen.name.matches('*').count() != 1 {
            return Err(SudoError::InvalidPermission(
                "Invalid permission format".into(),
            ));
        }
        if !["modules", "system", "plugins", "plugins_root"].contains(&pen.root.as_str()) {
            return Err(SudoError::InvalidPermission(
                "Wildcard not allowed in root name".into(),
            ));
        }
        let (pre, post) = pen.sub.split_once('*').unwrap();
        let mut datas: Vec<Permission> = Vec::new();
        for i in &self.all_permissions {
            if pen.root == i.root
                && wildcard_search(pre, post, &i.sub)
                && !datas.contains(i)
            {
                datas.push(i.clone());
            }
        }
        if datas.is_empty() {
            return Err(SudoError::InvalidPermission("No permission found".into()));
        }
        Ok(datas)
    }

    fn expand(&self, permission: &Permission) -> Result<Vec<Permission>, SudoError> {
        if permission.name.contains('*') {
            self.parse_pen(permission)
        } else {
            Ok(vec![permission.clone()])
        }
    }

    pub fn add_user_to_group(&mut self, user: &str, group: &str) {
        let row = (user.to_string(), group.to_string());
        if !self.roles.contains(&row) {
            self.roles.push(row);
        }
    }

    pub fn remove_user_from_group(&mut self, user: &str, group: &str) {
        self.roles.retain(|(u, g)| !(u == user && g == group));
    }

    pub fn add_permission_for_group(
        &mut self,
        group: &str,
        permission: &Permission,
    ) -> Result<(), SudoError> {
        for i in self.expand(permission)? {
            let policy = Policy {
                subject: group.to_string(),
                object: i.name,
                act: permission.act.to_string(),
            };
            if !self.policies.contains(&policy) {
                self.policies.push(policy);
            }
        }
        Ok(())
    }

    pub fn remove_permission_for_group(
        &mut self,
        group: &str,
        permission: &Permission,
    ) -> Result<(), SudoError> {
        for i in self.expand(permission)? {
            self.policies.retain(|p| {
                !(p.subject == group && p.object == i.name && p.act == permission.act)
            });
        }
        Ok(())
    }

    pub fn add_permission_for_user(
        &mut self,
        user: &str,
        permission: &Permission,
    ) -> Result<(), SudoError> {
        self.add_permission_for_group(user, permission)
    }

    pub fn remove_permission_for_user(
        &mut self,
        user: &str,
        permission: &Permission,
    ) -> Result<(), SudoError> {
        self.remove_permission_for_group(user, permission)
    }

    /// Python `rename_group`: move every member and every policy
    /// from the old group name to the new one.
    pub fn rename_group(&mut self, old_group: &str, new_group: &str) {
        for user in self.users_for_role(old_group) {
            self.add_user_to_group(&user, new_group);
            self.remove_user_from_group(&user, old_group);
        }
        let old: Vec<Policy> = self
            .policies
            .iter()
            .filter(|p| p.subject == old_group)
            .cloned()
            .collect();
        for policy in old {
            let renamed = Policy {
                subject: new_group.to_string(),
                ..policy.clone()
            };
            if !self.policies.contains(&renamed) {
                self.policies.push(renamed);
            }
            self.policies.retain(|p| p != &policy);
        }
    }
}

fn wildcard_search(pre: &str, post: &str, haystack: &str) -> bool {
    match haystack.find(pre) {
        Some(idx) => haystack[idx + pre.len()..].contains(post),
        None => false,
    }
}

/// What `-sudo list` needs from Telegram per id: `client.get_users`
/// (mention + `is_deleted`) for positive ids, `client.get_chat`
/// (title) for negative ones. `Err` mirrors any Python exception,
/// which falls back to the raw id line.
pub trait PeerResolver {
    fn resolve(&self, id: i64) -> Result<PeerInfo, ()>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    /// `user.mention()` for users, `chat.title` for chats.
    pub display: String,
    pub is_deleted: bool,
}

/// Triggering-message facts. `reply_target_id` is Python
/// `from_msg_get_sudo_id`'s reply branch pre-resolved by the
/// transport (`reply.from_user.id`, else `reply.sender_chat.id`).
#[derive(Debug, Clone, Copy)]
pub struct SudoContext {
    pub chat_id: i64,
    pub reply_target_id: Option<i64>,
}

impl SudoContext {
    /// Python `from_msg_get_sudo_id(message)`.
    pub fn target_id(&self) -> i64 {
        self.reply_target_id.unwrap_or(self.chat_id)
    }
}

fn edit(text: String) -> Vec<Action> {
    vec![Action::Edit(text)]
}
fn edit_delete(text: &str) -> Vec<Action> {
    vec![Action::EditDelete(text.to_string())]
}

/// Handle `-sudo ...`. `args` are the tokens after `sudo`
/// (`args[0]` = sub-command). Unknown or missing sub-command runs
/// the parent handler: `edit_delete(arg_error)`.
pub fn handle(
    store: &mut dyn SudoStore,
    perms: &mut PermissionEngine,
    peers: &dyn PeerResolver,
    lang: Lang,
    ctx: SudoContext,
    args: &[String],
) -> Result<Vec<Action>, SudoError> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    // Python message.parameter for a sub-command: [sub, args...].
    let parameter_len = args.len();
    let target = ctx.target_id();
    match sub {
        "on" => {
            let sudo = store.sudo_list();
            if store.sudo_enabled() {
                return Ok(edit_delete(lang.get("sudo_has_enabled")));
            }
            store.set_sudo_enabled(true);
            let mut text = format!("__{}__\n", lang.get("sudo_enable"));
            if sudo.is_empty() {
                text += &format!("**{}**", lang.get("sudo_no_sudo"));
            }
            Ok(edit(text))
        }
        "off" => {
            let sudo = store.sudo_list();
            if store.sudo_enabled() {
                store.set_sudo_enabled(false);
                let mut text = format!("__{}__\n", lang.get("sudo_disable"));
                if sudo.is_empty() {
                    text += &format!("**{}**", lang.get("sudo_no_sudo"));
                }
                Ok(edit(text))
            } else {
                Ok(edit_delete(lang.get("sudo_has_disabled")))
            }
        }
        "add" => {
            let mut sudo = store.sudo_list();
            if sudo.contains(&target) {
                return Ok(edit_delete(&format!("__{}__", lang.get("sudo_add"))));
            }
            sudo.push(target);
            store.set_sudo_list(sudo);
            perms.add_user_to_group(&target.to_string(), DEFAULT_GROUP);
            let key = if target > 0 { "sudo_add" } else { "sudo_add_chat" };
            Ok(edit(format!("__{}__", lang.get(key))))
        }
        "remove" => {
            let mut sudo = store.sudo_list();
            if !sudo.contains(&target) {
                return Ok(edit_delete(&format!("__{}__", lang.get("sudo_no"))));
            }
            sudo.retain(|i| *i != target);
            store.set_sudo_list(sudo);
            let key = if target > 0 {
                "sudo_remove"
            } else {
                "sudo_remove_chat"
            };
            Ok(edit(format!("__{}__", lang.get(key))))
        }
        "list" => {
            if store.sudo_list().is_empty() {
                Ok(edit_delete(&format!("__{}__", lang.get("sudo_no_one"))))
            } else {
                Ok(edit(list_text(store, perms, peers, lang)))
            }
        }
        "glist" => {
            if parameter_len != 2 {
                return Ok(edit_delete(lang.get("arg_error")));
            }
            let group = &args[1];
            let data = perms.permissions_for_user(group);
            if data.is_empty() {
                return Ok(edit_delete(&format!(
                    "__{}__",
                    lang.get("sudo_group_list")
                )));
            }
            let mut text = format!("**{} {}**\n\n", md_escape(group), lang.get("sudo_group_list"));
            for i in &data {
                text += &format!(
                    "  • `{}{}`\n",
                    if i.act == "ejection" { "-" } else { "" },
                    md_escape_code(&i.object)
                );
            }
            Ok(edit(text))
        }
        "gaddu" | "gdelu" | "uaddp" | "udelp" => {
            if let Some(actions) = check_parameter(store, lang, target, parameter_len, 2) {
                return Ok(actions);
            }
            let arg = &args[1];
            let key = match sub {
                "gaddu" => {
                    perms.add_user_to_group(&target.to_string(), arg);
                    "sudo_group_add_user"
                }
                "gdelu" => {
                    perms.remove_user_from_group(&target.to_string(), arg);
                    "sudo_group_del_user"
                }
                "uaddp" => {
                    perms.add_permission_for_user(
                        &target.to_string(),
                        &Permission::new(arg),
                    )?;
                    "sudo_user_add_per"
                }
                _ => {
                    perms.remove_permission_for_user(
                        &target.to_string(),
                        &Permission::new(arg),
                    )?;
                    "sudo_user_del_per"
                }
            };
            Ok(edit(lang.get(key).to_string()))
        }
        "gaddp" | "gdelp" | "grename" => {
            if let Some(actions) = check_parameter(store, lang, target, parameter_len, 3) {
                return Ok(actions);
            }
            let key = match sub {
                "gaddp" => {
                    perms.add_permission_for_group(&args[1], &Permission::new(&args[2]))?;
                    "sudo_group_add_per"
                }
                "gdelp" => {
                    perms
                        .remove_permission_for_group(&args[1], &Permission::new(&args[2]))?;
                    "sudo_group_del_per"
                }
                _ => {
                    perms.rename_group(&args[1], &args[2]);
                    "sudo_group_rename_per"
                }
            };
            Ok(edit(lang.get(key).to_string()))
        }
        _ => Ok(edit_delete(lang.get("arg_error"))),
    }
}

/// Python `check_parameter_length(length, check_permission=True)`:
/// exact parameter count, and the reply/chat target must already be
/// a sudo id (even for group-only ops like `gaddp`/`grename`).
fn check_parameter(
    store: &dyn SudoStore,
    lang: Lang,
    target: i64,
    parameter_len: usize,
    length: usize,
) -> Option<Vec<Action>> {
    if parameter_len != length {
        return Some(edit_delete(lang.get("arg_error")));
    }
    if !store.sudo_list().contains(&target) {
        return Some(edit_delete(&format!("__{}__", lang.get("sudo_no"))));
    }
    None
}

/// `-sudo list` body. Deleted users are pruned from the stored list
/// as a side effect, exactly like Python.
fn list_text(
    store: &mut dyn SudoStore,
    perms: &PermissionEngine,
    peers: &dyn PeerResolver,
    lang: Lang,
) -> String {
    let mut sudo = store.sudo_list();
    debug_assert!(!sudo.is_empty());
    let mut text = format!("**{}**\n\n", lang.get("sudo_list"));
    for i in sudo.clone() {
        let roles = perms.roles_for_user(&i.to_string()).join(" ");
        match peers.resolve(i) {
            Ok(peer) => {
                if i > 0 && peer.is_deleted {
                    sudo.retain(|x| *x != i);
                    store.set_sudo_list(sudo.clone());
                    continue;
                }
                text += &format!("• {} - {}\n", peer.display, md_escape(&roles));
                for j in perms.permissions_for_user(&i.to_string()) {
                    text += &format!(
                        "    • {}{}\n",
                        if j.act == "ejection" { "-" } else { "" },
                        md_escape(&j.object)
                    );
                }
            }
            Err(()) => {
                text += &format!("• `{i}` - {}\n", md_escape(&roles));
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct MockPeers(HashMap<i64, Result<PeerInfo, ()>>);
    impl PeerResolver for MockPeers {
        fn resolve(&self, id: i64) -> Result<PeerInfo, ()> {
            self.0.get(&id).cloned().unwrap_or(Err(()))
        }
    }

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn ctx(chat: i64, reply: Option<i64>) -> SudoContext {
        SudoContext {
            chat_id: chat,
            reply_target_id: reply,
        }
    }
    fn run(
        store: &mut InMemorySudoStore,
        perms: &mut PermissionEngine,
        c: SudoContext,
        a: &[&str],
    ) -> Vec<Action> {
        handle(
            store,
            perms,
            &MockPeers(HashMap::new()),
            Lang::zh_cn(),
            c,
            &args(a),
        )
        .unwrap()
    }

    #[test]
    fn on_off_cycle_and_no_sudo_warning() {
        let (mut s, mut p) = (InMemorySudoStore::default(), PermissionEngine::default());
        assert_eq!(
            run(&mut s, &mut p, ctx(1, None), &["on"]),
            vec![Action::Edit(
                "__Sudo 模式开启成功__\n**请注意：你还没有添加 Sudo 管理员**".into()
            )]
        );
        assert!(s.enabled);
        assert_eq!(
            run(&mut s, &mut p, ctx(1, None), &["on"]),
            vec![Action::EditDelete("Sudo 模式没有关闭".into())]
        );
        assert_eq!(
            run(&mut s, &mut p, ctx(1, None), &["off"]),
            vec![Action::Edit(
                "__Sudo 模式关闭成功__\n**请注意：你还没有添加 Sudo 管理员**".into()
            )]
        );
        assert!(!s.enabled);
        assert_eq!(
            run(&mut s, &mut p, ctx(1, None), &["off"]),
            vec![Action::EditDelete("Sudo 模式没有开启".into())]
        );
    }

    #[test]
    fn add_remove_user_and_chat() {
        let (mut s, mut p) = (InMemorySudoStore::default(), PermissionEngine::default());
        // Reply target wins over chat id.
        assert_eq!(
            run(&mut s, &mut p, ctx(-100, Some(42)), &["add"]),
            vec![Action::Edit("__成功添加此用户到 Sudo 管理员列表__".into())]
        );
        assert_eq!(s.list, vec![42]);
        assert_eq!(p.roles_for_user("42"), vec!["default"]);
        // Duplicate add: edit_delete with the same success text.
        assert_eq!(
            run(&mut s, &mut p, ctx(-100, Some(42)), &["add"]),
            vec![Action::EditDelete("__成功添加此用户到 Sudo 管理员列表__".into())]
        );
        // No reply: the chat itself, negative id -> chat wording.
        assert_eq!(
            run(&mut s, &mut p, ctx(-100, None), &["add"]),
            vec![Action::Edit("__成功添加此会话到 Sudo 管理员列表__".into())]
        );
        assert_eq!(
            run(&mut s, &mut p, ctx(-100, None), &["remove"]),
            vec![Action::Edit("__成功将此会话移出 Sudo 管理员列表__".into())]
        );
        assert_eq!(
            run(&mut s, &mut p, ctx(7, None), &["remove"]),
            vec![Action::EditDelete("__此用户不存在于 Sudo 管理员列表__".into())]
        );
        // Unknown / missing sub-command -> parent arg_error.
        assert_eq!(
            run(&mut s, &mut p, ctx(7, None), &[]),
            vec![Action::EditDelete("您好像输入了一个无效的参数。".into())]
        );
        assert_eq!(
            run(&mut s, &mut p, ctx(7, None), &["bogus"]),
            vec![Action::EditDelete("您好像输入了一个无效的参数。".into())]
        );
    }

    #[test]
    fn list_formats_prunes_deleted_and_falls_back() {
        let mut s = InMemorySudoStore {
            list: vec![42, 43, -100],
            enabled: true,
        };
        let mut p = PermissionEngine::default();
        p.add_user_to_group("42", "default");
        p.add_permission_for_user("42", &Permission::new("modules.help")).unwrap();
        p.add_permission_for_user("42", &Permission::new("-modules.sudo")).unwrap();
        let mut peers = HashMap::new();
        peers.insert(
            42,
            Ok(PeerInfo {
                display: "[Alice](tg://user?id=42)".into(),
                is_deleted: false,
            }),
        );
        peers.insert(
            43,
            Ok(PeerInfo {
                display: "Deleted".into(),
                is_deleted: true,
            }),
        );
        // -100 unresolved -> raw id fallback, no permission lines.
        let out = handle(
            &mut s,
            &mut p,
            &MockPeers(peers),
            Lang::zh_cn(),
            ctx(1, None),
            &args(&["list"]),
        )
        .unwrap();
        assert_eq!(
            out,
            vec![Action::Edit(
                "**Sudo 管理员列表：**\n\n\
                 • [Alice](tg://user?id=42) - default\n    \
                 • modules.help\n    • -modules.sudo\n\
                 • `-100` - \n"
                    .into()
            )]
        );
        assert_eq!(s.list, vec![42, -100], "deleted user pruned + persisted");
    }

    #[test]
    fn group_and_user_permission_ops() {
        let mut s = InMemorySudoStore {
            list: vec![42],
            enabled: true,
        };
        let mut p = PermissionEngine::default();
        let c = ctx(-100, Some(42));
        assert_eq!(
            run(&mut s, &mut p, c, &["gaddu", "admins"]),
            vec![Action::Edit("添加此用户到此权限组成功".into())]
        );
        assert_eq!(
            run(&mut s, &mut p, c, &["gaddp", "admins", "modules.help"]),
            vec![Action::Edit("从此权限组中添加此权限成功".into())]
        );
        assert!(p.enforce_permission(42, "modules.help").unwrap());
        assert_eq!(
            run(&mut s, &mut p, c, &["glist", "admins"]),
            vec![Action::Edit(
                "**admins 权限组有以下权限：**\n\n  • `modules.help`\n".into()
            )]
        );
        assert_eq!(
            run(&mut s, &mut p, c, &["glist", "nope"]),
            vec![Action::EditDelete("__权限组有以下权限：__".into())]
        );
        // Ejection beats group access.
        run(&mut s, &mut p, c, &["uaddp", "-modules.help"]);
        assert!(!p.enforce_permission(42, "modules.help").unwrap());
        run(&mut s, &mut p, c, &["udelp", "-modules.help"]);
        assert!(p.enforce_permission(42, "modules.help").unwrap());
        // Rename moves members + policies.
        run(&mut s, &mut p, c, &["grename", "admins", "ops"]);
        assert_eq!(p.roles_for_user("42"), vec!["ops"]);
        assert!(p.enforce_permission(42, "modules.help").unwrap());
        run(&mut s, &mut p, c, &["gdelp", "ops", "modules.help"]);
        assert!(!p.enforce_permission(42, "modules.help").unwrap());
        run(&mut s, &mut p, c, &["gdelu", "ops"]);
        assert!(p.roles_for_user("42").is_empty());
    }

    #[test]
    fn parameter_checks_match_python() {
        let mut s = InMemorySudoStore {
            list: vec![42],
            enabled: true,
        };
        let mut p = PermissionEngine::default();
        // Wrong arity -> arg_error (parameter includes sub-command).
        assert_eq!(
            run(&mut s, &mut p, ctx(1, Some(42)), &["gaddu"]),
            vec![Action::EditDelete("您好像输入了一个无效的参数。".into())]
        );
        assert_eq!(
            run(&mut s, &mut p, ctx(1, Some(42)), &["gaddp", "g"]),
            vec![Action::EditDelete("您好像输入了一个无效的参数。".into())]
        );
        // Target not in sudo list -> sudo_no, even for gaddp.
        assert_eq!(
            run(&mut s, &mut p, ctx(1, Some(99)), &["gaddp", "g", "modules.help"]),
            vec![Action::EditDelete("__此用户不存在于 Sudo 管理员列表__".into())]
        );
        // glist has check_permission=False: non-sudo target is fine.
        assert_eq!(
            run(&mut s, &mut p, ctx(1, Some(99)), &["glist", "g"]),
            vec![Action::EditDelete("__权限组有以下权限：__".into())]
        );
    }

    #[test]
    fn enforce_root_and_wildcard_expansion() {
        let mut p = PermissionEngine::new(vec![
            Permission::new("modules.help"),
            Permission::new("modules.sudo"),
            Permission::new("system.sh"),
        ]);
        p.add_user_to_group("42", "default");
        // Root access grants every sub-permission...
        p.add_permission_for_group("default", &Permission::new("modules")).unwrap();
        assert!(p.enforce_permission(42, "modules.sudo").unwrap());
        // ...unless that exact permission is ejected.
        p.add_permission_for_user("42", &Permission::new("-modules.sudo")).unwrap();
        assert!(!p.enforce_permission(42, "modules.sudo").unwrap());
        assert!(p.enforce_permission(42, "modules.help").unwrap());
        // Bad format raises like Python.
        assert!(p.enforce_permission(42, "modules").is_err());
        assert!(p.enforce_permission(42, "a.b.c").is_err());
        // Wildcard expansion over all_permissions.
        let mut q = PermissionEngine::new(p.all_permissions.clone());
        q.add_permission_for_user("42", &Permission::new("modules.*")).unwrap();
        assert!(q.enforce_permission(42, "modules.help").unwrap());
        assert!(q.enforce_permission(42, "modules.sudo").unwrap());
        assert!(!q.enforce_permission(42, "system.sh").unwrap());
        assert!(q
            .add_permission_for_user("42", &Permission::new("bogus.*"))
            .is_err());
        assert!(q
            .add_permission_for_user("42", &Permission::new("modules.nope*"))
            .is_err());
    }
}
