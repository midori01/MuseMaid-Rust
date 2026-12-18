//! `account.py`: `-profile`, `-block`, `-unblock`.
//!
//! Target resolution and caption formatting are pure; user lookup,
//! photo download/send and block/unblock go through the local
//! [`AccountStore`] trait. `message.obtain_user()` is not defined
//! in this tree (injected by a dependency patch), so block/unblock
//! take its result as an input — see gaps in the module report.

use super::{Action, CommandSpec, Lang};
use musemaid_core::markdown::{
    escape as md_escape, escape_code as md_escape_code,
};

pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec { name: "profile", description_key: "profile_des", parameters: Some("<username>"), outgoing: false, need_admin: false },
    CommandSpec { name: "block", description_key: "block_des", parameters: Some("(username/uid/reply)"), outgoing: true, need_admin: true },
    CommandSpec { name: "unblock", description_key: "unblock_des", parameters: Some("<username/uid/reply>"), outgoing: true, need_admin: true },
];

/// pyrogram `User` reduced to the fields account.py reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserProfile {
    pub id: i64,
    pub is_bot: bool,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub is_verified: bool,
    pub is_restricted: bool,
    /// `user.photo.big_file_id`, when the user has a photo.
    pub photo_big_file_id: Option<String>,
}

/// What `-profile` resolved its argument to, before any lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileTarget {
    /// Already a `User` (reply target, text-mention entity, or
    /// `get_me()` result supplied by the caller as `me`).
    Resolved(UserProfile),
    /// `client.get_users(int)` — digit parameter / phone entity.
    ById(i64),
    /// `client.get_users(str)` — username parameter.
    ByUsername(String),
    /// Digit string too large for `i64`: Python `int()` succeeds
    /// and pyrogram raises `OverflowError` → `profile_e_long`.
    OverflowId,
}

/// First message entity, reduced to what profile checks.
/// Python inspects `message.entities[0]` only, and only on the
/// non-reply path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstEntity {
    TextMention(UserProfile),
    PhoneNumber,
    /// Any other entity type → `arg_error`.
    Other,
}

/// Inputs to `-profile` target resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileInput {
    pub params: Vec<String>,
    /// `Some(user)` = replied to a message from that user;
    /// `Some(None)` = replied, but no `from_user`;
    /// `None` = no reply.
    pub reply_from_user: Option<Option<UserProfile>>,
    pub first_entity: Option<FirstEntity>,
    /// `client.get_me()` result, used when there is no parameter
    /// and no entity overrides it. `None` = caller must fetch it
    /// first (see [`ProfileResolution::NeedMe`]).
    pub me: Option<UserProfile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileResolution {
    Target(ProfileTarget),
    /// Edit this text and stop.
    Edit(String),
    /// No parameter/entity: call `get_me()`, then re-resolve with
    /// `me` filled in. (Python awaits it inline.)
    NeedMe,
}

/// `len(parameter) > 1` gate shared by all three commands; the
/// error is `error_prefix` + `arg_error` with no separator.
pub fn too_many_params(lang: Lang, params: &[String]) -> Option<Action> {
    if params.len() > 1 {
        Some(Action::Edit(format!(
            "{}{}",
            lang.get("error_prefix"),
            lang.get("arg_error")
        )))
    } else {
        None
    }
}

/// Loading edit shown unless `Config.SILENT` (`profile_process` /
/// `block_process` / `unblock_process`).
pub fn loading_action(lang: Lang, key: &'static str, silent: bool) -> Option<Action> {
    if silent {
        None
    } else {
        Some(Action::Edit(lang.get(key).to_string()))
    }
}

/// Python `str.isdigit()` — ASCII digits plus other Unicode
/// decimal/digit characters. Approximated with `char::is_numeric`
/// for the non-ASCII tail; realistic parameters are ASCII.
fn py_isdigit(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || c.is_numeric())
}

/// Resolve `-profile`'s target in Python's exact order:
/// reply user → parameter (digit → id, else username) or `get_me`
/// → first-entity override (text-mention / phone-number / error).
pub fn resolve_profile_target(lang: Lang, input: &ProfileInput) -> ProfileResolution {
    if let Some(action) = too_many_params(lang, &input.params) {
        let Action::Edit(text) = action else { unreachable!() };
        return ProfileResolution::Edit(text);
    }
    if let Some(reply_user) = &input.reply_from_user {
        return match reply_user {
            Some(user) => {
                ProfileResolution::Target(ProfileTarget::Resolved(user.clone()))
            }
            None => ProfileResolution::Edit(format!(
                "{}{}",
                lang.get("error_prefix"),
                lang.get("profile_e_no")
            )),
        };
    }
    let mut target = if input.params.len() == 1 {
        let param = &input.params[0];
        if py_isdigit(param) {
            match param.parse::<i64>() {
                Ok(id) => ProfileTarget::ById(id),
                Err(_) => ProfileTarget::OverflowId,
            }
        } else {
            ProfileTarget::ByUsername(param.clone())
        }
    } else {
        match &input.me {
            Some(me) => ProfileTarget::Resolved(me.clone()),
            None => {
                // Entity override below can still replace `me`
                // before Python would need it — but Python awaits
                // get_me() *before* checking entities, so a
                // text-mention still costs a get_me call. We only
                // demand it when no entity overrides.
                match &input.first_entity {
                    Some(FirstEntity::TextMention(user)) => {
                        return ProfileResolution::Target(ProfileTarget::Resolved(
                            user.clone(),
                        ));
                    }
                    Some(FirstEntity::PhoneNumber) => {
                        // Python: int(message.parameter[0]) with no
                        // parameter → IndexError crash. Divergence:
                        // arg_error instead of crashing.
                        return ProfileResolution::Edit(format!(
                            "{}{}",
                            lang.get("error_prefix"),
                            lang.get("arg_error")
                        ));
                    }
                    Some(FirstEntity::Other) => {
                        return ProfileResolution::Edit(format!(
                            "{}{}",
                            lang.get("error_prefix"),
                            lang.get("arg_error")
                        ));
                    }
                    None => return ProfileResolution::NeedMe,
                }
            }
        }
    };
    if let Some(entity) = &input.first_entity {
        target = match entity {
            FirstEntity::TextMention(user) => ProfileTarget::Resolved(user.clone()),
            FirstEntity::PhoneNumber => match input.params[0].parse::<i64>() {
                Ok(id) => ProfileTarget::ById(id),
                Err(_) => ProfileTarget::OverflowId,
            },
            FirstEntity::Other => {
                return ProfileResolution::Edit(format!(
                    "{}{}",
                    lang.get("error_prefix"),
                    lang.get("arg_error")
                ));
            }
        };
    }
    ProfileResolution::Target(target)
}

/// pyrogram errors `-profile` maps to messages; anything else is
/// re-raised in Python (`raise exception`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LookupError {
    PeerIdInvalid,
    UsernameNotOccupied,
    Overflow,
    Other(String),
}

pub fn lookup_error_text(lang: Lang, err: &LookupError) -> Option<String> {
    let key = match err {
        LookupError::PeerIdInvalid => "profile_e_nof",
        LookupError::UsernameNotOccupied => "profile_e_nou",
        LookupError::Overflow => "profile_e_long",
        LookupError::Other(_) => return None,
    };
    Some(format!("{}{}", lang.get("error_prefix"), lang.get(key)))
}

/// The `-profile` caption. `Err(text)` = edit this instead
/// (missing/empty first name → `profile_e_no`). Word joiners
/// (U+2060) are stripped from names, as in Python.
pub fn format_profile_caption(lang: Lang, user: &UserProfile) -> Result<String, String> {
    let Some(first_raw) = &user.first_name else {
        return Err(format!(
            "{}{}",
            lang.get("error_prefix"),
            lang.get("profile_e_no")
        ));
    };
    if first_raw.is_empty() {
        return Err(format!(
            "{}{}",
            lang.get("error_prefix"),
            lang.get("profile_e_no")
        ));
    }
    // Names are user-controlled: escape so `__`/`**`/`[x](url)`
    // in a name cannot break the caption or the mention link.
    let first_name = md_escape(&first_raw.replace('\u{2060}', ""));
    let last_name = match &user.last_name {
        Some(name) => md_escape(&name.replace('\u{2060}', "")),
        None => lang.get("profile_noset").to_string(),
    };
    let username = match &user.username {
        Some(name) => format!("@{}", md_escape(name)),
        None => lang.get("profile_noset").to_string(),
    };
    let user_type = if user.is_bot { "Bot" } else { lang.get("profile_user") };
    let yes_no = |b: bool| if b { lang.get("profile_yes") } else { lang.get("profile_no") };
    Ok(format!(
        "**{}:** \n{}: {} \nID: {} \n{}: {} \n{}: {} \n{}: {} \n{}: {} \n{}: {} \n[{}](tg://user?id={})",
        lang.get("profile_name"),
        lang.get("profile_username"), username,
        user.id,
        lang.get("profile_fname"), first_name,
        lang.get("profile_lname"), last_name,
        lang.get("profile_verified"), yes_no(user.is_verified),
        lang.get("profile_restricted"), yes_no(user.is_restricted),
        lang.get("profile_type"), user_type,
        first_name, user.id,
    ))
}

/// Local trait for account's Telegram calls.
pub trait AccountStore {
    fn get_me(&mut self) -> UserProfile;
    fn get_users(&mut self, target: &ProfileTarget) -> Result<UserProfile, LookupError>;
    /// `client.download_media(file_id)` → local path, if any.
    fn download_media(&mut self, file_id: &str) -> Option<String>;
    /// `client.send_photo(...)`; `Err(TypeError)` mirrors Python's
    /// caught `TypeError` (falls back to editing the caption).
    fn send_photo(
        &mut self,
        chat_id: i64,
        photo_path: &str,
        caption: &str,
        reply_to_message_id: Option<i64>,
    ) -> Result<(), SendPhotoError>;
    fn delete_command(&mut self);
    fn remove_file(&mut self, path: &str);
    /// `client.block_user(user)` / `unblock_user(user)`; Python
    /// suppresses every exception and treats falsy as "already in
    /// the desired state".
    fn set_blocked(&mut self, user: &str, blocked: bool) -> Result<bool, String>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendPhotoError {
    TypeError,
    Other,
}

/// Full `-profile` flow. `Err` = Python would raise (unmapped
/// lookup error / non-TypeError send failure).
pub fn run_profile(
    store: &mut dyn AccountStore,
    lang: Lang,
    chat_id: i64,
    silent: bool,
    mut input: ProfileInput,
    reply_to_message_id: Option<i64>,
) -> Result<Vec<Action>, String> {
    let mut actions = Vec::new();
    // Python: param-count gate first, then loading edit.
    if let Some(action) = too_many_params(lang, &input.params) {
        return Ok(vec![action]);
    }
    if let Some(action) = loading_action(lang, "profile_process", silent) {
        actions.push(action);
    }
    let target = loop {
        match resolve_profile_target(lang, &input) {
            ProfileResolution::Target(t) => break t,
            ProfileResolution::Edit(text) => {
                actions.push(Action::Edit(text));
                return Ok(actions);
            }
            ProfileResolution::NeedMe => input.me = Some(store.get_me()),
        }
    };
    let user = match target {
        ProfileTarget::Resolved(user) => user,
        ProfileTarget::OverflowId => {
            actions.push(Action::Edit(
                lookup_error_text(lang, &LookupError::Overflow).expect("mapped"),
            ));
            return Ok(actions);
        }
        ref lookup => match store.get_users(lookup) {
            Ok(user) => user,
            Err(err) => match lookup_error_text(lang, &err) {
                Some(text) => {
                    actions.push(Action::Edit(text));
                    return Ok(actions);
                }
                None => return Err(format!("{err:?}")),
            },
        },
    };
    let caption = match format_profile_caption(lang, &user) {
        Ok(caption) => caption,
        Err(text) => {
            actions.push(Action::Edit(text));
            return Ok(actions);
        }
    };
    let photo = user
        .photo_big_file_id
        .as_deref()
        .and_then(|file_id| store.download_media(file_id));
    match photo {
        Some(path) => match store.send_photo(chat_id, &path, &caption, reply_to_message_id) {
            Ok(()) => {
                actions.push(Action::SendPhoto {
                    chat_id,
                    photo_path: path.clone(),
                    caption,
                    reply_to_message_id,
                });
                store.delete_command();
                actions.push(Action::DeleteCommand);
                store.remove_file(&path);
                actions.push(Action::RemoveFile(path));
            }
            Err(SendPhotoError::TypeError) => actions.push(Action::Edit(caption)),
            Err(SendPhotoError::Other) => return Err("send_photo failed".into()),
        },
        None => actions.push(Action::Edit(caption)),
    }
    Ok(actions)
}

// ----------------------------------------------------------- block/unblock

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    Block,
    Unblock,
}

impl BlockKind {
    fn process_key(self) -> &'static str {
        match self {
            BlockKind::Block => "block_process",
            BlockKind::Unblock => "unblock_process",
        }
    }
    fn success_key(self) -> &'static str {
        match self {
            BlockKind::Block => "block_success",
            BlockKind::Unblock => "unblock_success",
        }
    }
    fn exist_key(self) -> &'static str {
        match self {
            BlockKind::Block => "block_exist",
            BlockKind::Unblock => "unblock_exist",
        }
    }
}

/// `-block`/`-unblock` flow. `obtained_user` is
/// `message.obtain_user()`'s result rendered as Python would
/// interpolate it (`f"`{user}`"`); `None`/empty is falsy →
/// `error_prefix` + `arg_error`. A truthy API result edits to
/// `"{success} `{user}`"`; falsy or any exception edits to
/// "`` `{user}` {exist} ``".
pub fn run_block(
    store: &mut dyn AccountStore,
    lang: Lang,
    kind: BlockKind,
    params: &[String],
    silent: bool,
    obtained_user: Option<String>,
) -> Vec<Action> {
    if let Some(action) = too_many_params(lang, params) {
        return vec![action];
    }
    let mut actions = Vec::new();
    if let Some(action) = loading_action(lang, kind.process_key(), silent) {
        actions.push(action);
    }
    let Some(user) = obtained_user.filter(|u| !u.is_empty() && u != "0") else {
        actions.push(Action::Edit(format!(
            "{}{}",
            lang.get("error_prefix"),
            lang.get("arg_error")
        )));
        return actions;
    };
    let done = matches!(
        store.set_blocked(&user, kind == BlockKind::Block),
        Ok(true)
    );
    if done {
        actions.push(Action::Edit(format!(
            "{} `{}`",
            lang.get(kind.success_key()),
            md_escape_code(&user)
        )));
    } else {
        actions.push(Action::Edit(format!(
            "`{}` {}",
            md_escape_code(&user),
            lang.get(kind.exist_key())
        )));
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user() -> UserProfile {
        UserProfile {
            id: 42,
            is_bot: false,
            username: Some("midori".into()),
            first_name: Some("Mi\u{2060}dori".into()),
            last_name: None,
            is_verified: true,
            is_restricted: false,
            photo_big_file_id: None,
        }
    }

    fn input(params: &[&str]) -> ProfileInput {
        ProfileInput {
            params: params.iter().map(|s| s.to_string()).collect(),
            reply_from_user: None,
            first_entity: None,
            me: None,
        }
    }

    #[derive(Default)]
    struct MockStore {
        lookup: Option<Result<UserProfile, LookupError>>,
        photo_path: Option<String>,
        send_photo: Option<Result<(), SendPhotoError>>,
        blocked_result: Option<Result<bool, String>>,
        removed: Vec<String>,
    }

    impl AccountStore for MockStore {
        fn get_me(&mut self) -> UserProfile {
            user()
        }
        fn get_users(&mut self, _t: &ProfileTarget) -> Result<UserProfile, LookupError> {
            self.lookup.clone().unwrap_or(Ok(user()))
        }
        fn download_media(&mut self, _f: &str) -> Option<String> {
            self.photo_path.clone()
        }
        fn send_photo(
            &mut self,
            _c: i64,
            _p: &str,
            _cap: &str,
            _r: Option<i64>,
        ) -> Result<(), SendPhotoError> {
            self.send_photo.unwrap_or(Ok(()))
        }
        fn delete_command(&mut self) {}
        fn remove_file(&mut self, path: &str) {
            self.removed.push(path.to_string());
        }
        fn set_blocked(&mut self, _u: &str, _b: bool) -> Result<bool, String> {
            self.blocked_result.clone().unwrap_or(Ok(true))
        }
    }

    #[test]
    fn profile_resolution_order() {
        let lang = Lang::zh_cn();
        // Too many params beats everything.
        assert!(matches!(
            resolve_profile_target(lang, &input(&["a", "b"])),
            ProfileResolution::Edit(_)
        ));
        // Reply user wins over parameter.
        let mut i = input(&["999"]);
        i.reply_from_user = Some(Some(user()));
        assert_eq!(
            resolve_profile_target(lang, &i),
            ProfileResolution::Target(ProfileTarget::Resolved(user()))
        );
        // Reply without from_user.
        let mut i = input(&[]);
        i.reply_from_user = Some(None);
        assert_eq!(
            resolve_profile_target(lang, &i),
            ProfileResolution::Edit("出错了呜呜呜 ~指定的用户不存在。".into())
        );
        // Digit → id, name → username, huge digit → overflow.
        assert_eq!(
            resolve_profile_target(lang, &input(&["123"])),
            ProfileResolution::Target(ProfileTarget::ById(123))
        );
        assert_eq!(
            resolve_profile_target(lang, &input(&["someone"])),
            ProfileResolution::Target(ProfileTarget::ByUsername("someone".into()))
        );
        assert_eq!(
            resolve_profile_target(lang, &input(&["99999999999999999999999"])),
            ProfileResolution::Target(ProfileTarget::OverflowId)
        );
        // No param → NeedMe; entity overrides.
        assert_eq!(resolve_profile_target(lang, &input(&[])), ProfileResolution::NeedMe);
        let mut i = input(&["+12345"]);
        i.first_entity = Some(FirstEntity::PhoneNumber);
        // "+12345" is not isdigit, but phone entity int()s it.
        assert_eq!(
            resolve_profile_target(lang, &i),
            ProfileResolution::Target(ProfileTarget::ById(12345))
        );
        let mut i = input(&["x"]);
        i.first_entity = Some(FirstEntity::Other);
        assert!(matches!(
            resolve_profile_target(lang, &i),
            ProfileResolution::Edit(_)
        ));
        let mut i = input(&[]);
        i.first_entity = Some(FirstEntity::TextMention(user()));
        assert_eq!(
            resolve_profile_target(lang, &i),
            ProfileResolution::Target(ProfileTarget::Resolved(user()))
        );
    }

    #[test]
    fn profile_caption_exact() {
        assert_eq!(
            format_profile_caption(Lang::zh_cn(), &user()).unwrap(),
            "**用户简介:** \n道纹: @midori \nID: 42 \n名字: Midori \n\
             姓氏: 喵喵喵 ~ 好像没有设置 \n官方认证: 是 \n受限制: 否 \n\
             类型: 用户 \n[Midori](tg://user?id=42)"
        );
        let mut bot = user();
        bot.is_bot = true;
        bot.username = None;
        assert!(format_profile_caption(Lang::en(), &bot)
            .unwrap()
            .contains("Type: Bot"));
        // A name full of markers cannot break the caption or
        // inject its own link over the mention.
        let mut evil = user();
        evil.first_name = Some("a**b](https://evil.example) __c__".into());
        let caption = format_profile_caption(Lang::en(), &evil).unwrap();
        assert!(caption.contains(r"a\*\*b\]\(https://evil.example\) _\_c_\_"), "{caption}");
        assert!(caption.ends_with(r"[a\*\*b\]\(https://evil.example\) _\_c_\_](tg://user?id=42)"), "{caption}");
        let mut noname = user();
        noname.first_name = None;
        assert_eq!(
            format_profile_caption(Lang::zh_cn(), &noname),
            Err("出错了呜呜呜 ~指定的用户不存在。".into())
        );
    }

    #[test]
    fn run_profile_paths() {
        let lang = Lang::zh_cn();
        // Silent, no photo → single caption edit.
        let mut store = MockStore::default();
        let actions = run_profile(&mut store, lang, 1, true, input(&["42"]), None).unwrap();
        assert_eq!(actions.len(), 1);
        assert!(matches!(&actions[0], Action::Edit(t) if t.contains("ID: 42")));
        // Not silent → loading edit first.
        let actions = run_profile(&mut store, lang, 1, false, input(&["42"]), None).unwrap();
        assert_eq!(actions[0], Action::Edit("正在生成用户简介摘要中 . . .".into()));
        // Lookup errors map to texts; Other propagates.
        let mut store = MockStore {
            lookup: Some(Err(LookupError::UsernameNotOccupied)),
            ..Default::default()
        };
        let actions = run_profile(&mut store, lang, 1, true, input(&["nope"]), None).unwrap();
        assert_eq!(actions, vec![Action::Edit("出错了呜呜呜 ~指定的道纹不存在。".into())]);
        let mut store = MockStore {
            lookup: Some(Err(LookupError::Other("x".into()))),
            ..Default::default()
        };
        assert!(run_profile(&mut store, lang, 1, true, input(&["nope"]), None).is_err());
        // Photo: send, delete command, remove file.
        let mut with_photo = user();
        with_photo.photo_big_file_id = Some("file123".into());
        let mut store = MockStore {
            lookup: Some(Ok(with_photo)),
            photo_path: Some("/tmp/p.jpg".into()),
            ..Default::default()
        };
        let actions = run_profile(&mut store, lang, 1, true, input(&["42"]), Some(7)).unwrap();
        assert!(matches!(&actions[0], Action::SendPhoto { reply_to_message_id: Some(7), .. }));
        assert_eq!(actions[1], Action::DeleteCommand);
        assert_eq!(actions[2], Action::RemoveFile("/tmp/p.jpg".into()));
        assert_eq!(store.removed, vec!["/tmp/p.jpg"]);
        // TypeError on send → caption edit fallback.
        let mut with_photo = user();
        with_photo.photo_big_file_id = Some("file123".into());
        let mut store = MockStore {
            lookup: Some(Ok(with_photo)),
            photo_path: Some("/tmp/p.jpg".into()),
            send_photo: Some(Err(SendPhotoError::TypeError)),
            ..Default::default()
        };
        let actions = run_profile(&mut store, lang, 1, true, input(&["42"]), None).unwrap();
        assert!(matches!(&actions[0], Action::Edit(t) if t.contains("ID: 42")));
    }

    #[test]
    fn block_unblock_paths() {
        let lang = Lang::zh_cn();
        let mut store = MockStore::default();
        assert_eq!(
            run_block(&mut store, lang, BlockKind::Block, &[], true, Some("42".into())),
            vec![Action::Edit("成功拉黑 `42`".into())]
        );
        let mut store = MockStore {
            blocked_result: Some(Ok(false)),
            ..Default::default()
        };
        assert_eq!(
            run_block(&mut store, lang, BlockKind::Block, &[], true, Some("42".into())),
            vec![Action::Edit("`42` 已存在黑名单中。".into())]
        );
        // Exception → same "exist" text (suppressed).
        let mut store = MockStore {
            blocked_result: Some(Err("boom".into())),
            ..Default::default()
        };
        assert_eq!(
            run_block(&mut store, lang, BlockKind::Unblock, &[], false, Some("42".into())),
            vec![
                Action::Edit("正在取消拉黑中 . . .".into()),
                Action::Edit("`42` 不存在黑名单中。".into()),
            ]
        );
        // No obtainable user / too many params.
        let mut store = MockStore::default();
        assert_eq!(
            run_block(&mut store, lang, BlockKind::Block, &[], true, None),
            vec![Action::Edit("出错了呜呜呜 ~您好像输入了一个无效的参数。".into())]
        );
        assert_eq!(
            run_block(
                &mut store, lang, BlockKind::Block,
                &["a".into(), "b".into()], true, Some("42".into())
            ),
            vec![Action::Edit("出错了呜呜呜 ~您好像输入了一个无效的参数。".into())]
        );
    }
}
