//! `dc` plugin pure logic: tally chat members by Telegram DC and
//! format the distribution report. Port of plugins/dc.py; the member
//! iteration itself (grammers) lands in a later phase.
//!
//! i18n: the plain consts are the zh text (byte-identical to the
//! Python original); every user-visible string also has a
//! `<name>_text(en)` selector and every text-producing function
//! takes `en: bool` as its last parameter.

pub const DESCRIPTION: &str = "查看本群dc分布, 查看你回复的人在哪个dc";
pub const PARAMETERS: &str = "";

pub fn description_text(en: bool) -> &'static str {
    if en {
        "View this group's DC distribution, or see which DC the person you replied to is on"
    } else {
        DESCRIPTION
    }
}

pub fn parameters_text(en: bool) -> &'static str {
    let _ = en;
    PARAMETERS
}

/// One chat member reduced to what the tally needs. `dc_id` comes from
/// the user's profile photo DC in Python (`user.dc_id`); `None` when
/// unavailable (no photo / not visible).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberSample {
    pub is_bot: bool,
    pub is_deleted: bool,
    pub dc_id: Option<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DcDistribution {
    /// Non-bot, non-deleted members (denominator for percentages).
    pub users: u64,
    pub bots: u64,
    pub deleted: u64,
    /// Index 0 = DC1 .. index 4 = DC5.
    pub per_dc: [u64; 5],
    /// Users whose DC could not be determined.
    pub failed: u64,
}

pub fn tally(members: impl IntoIterator<Item = MemberSample>) -> DcDistribution {
    let mut d = DcDistribution::default();
    for m in members {
        if m.is_bot {
            d.bots += 1;
        } else if m.is_deleted {
            d.deleted += 1;
        } else {
            d.users += 1;
            match m.dc_id {
                Some(dc @ 1..=5) => d.per_dc[(dc - 1) as usize] += 1,
                _ => d.failed += 1,
            }
        }
    }
    d
}

impl DcDistribution {
    /// Percentage of `users` in DC `dc` (1..=5), rounded to 2 decimals
    /// like Python `round(x, 2)`. Zero users -> 0.0 (Python would
    /// ZeroDivisionError; we deliberately diverge, see PLAN.md).
    pub fn percent(&self, dc: u8) -> f64 {
        if self.users == 0 || !(1..=5).contains(&dc) {
            return 0.0;
        }
        let raw = self.per_dc[(dc - 1) as usize] as f64 / self.users as f64 * 100.0;
        (raw * 100.0).round() / 100.0
    }
}

/// Python guard: refuse groups >= 10000 unless args == "force".
pub fn needs_force(member_count: i64, raw_args: &str) -> bool {
    member_count >= 10_000 && raw_args.trim() != "force"
}

/// Deliberate divergence from Python: the hinted command uses the
/// Rust prefix `~` (`-dc force`), not Python's `-dc force`.
pub const FORCE_HINT: &str = "太...太多人了... 我会...会...会坏掉的...\n\n\
    如果您执意要运行的的话，您可以使用指令 -dc force";

pub fn force_hint_text(en: bool) -> &'static str {
    if en {
        "S-so many people... I-I-I'll break...\n\n\
         If you really insist on running it, you can use the command -dc force"
    } else {
        FORCE_HINT
    }
}

/// Format the report exactly as plugins/dc.py does (including its
/// wording) so output parity can be diffed at cutover. `truncated`
/// appends the >10k disclaimer.
pub fn format_report(d: &DcDistribution, truncated: bool, en: bool) -> String {
    let mut lines = vec!["DC:".to_string()];
    for dc in 1..=5u8 {
        lines.push(if en {
            format!(
                "> DC{dc} users: **{}** share: **{}%**",
                d.per_dc[(dc - 1) as usize],
                format_percent(d.percent(dc))
            )
        } else {
            format!(
                "> DC{dc}用户: **{}** 分遗产占比: **{}%**",
                d.per_dc[(dc - 1) as usize],
                format_percent(d.percent(dc))
            )
        });
    }
    lines.push(if en {
        format!("> Users whose DC could not be determined: **{}**", d.failed)
    } else {
        format!("> 无法获取在哪个DC的用户: **{}**", d.failed)
    });
    lines.push(if en {
        format!(
            "> Automatically filtered out **{}** bots and **{}** deleted accounts",
            d.bots, d.deleted
        )
    } else {
        format!(
            "> 已自动过滤掉 **{}** 个 Bot, **{}** 个 死号",
            d.bots, d.deleted
        )
    });
    if truncated {
        lines.push(String::new());
        lines.push(
            if en {
                "***Note: due to Telegram limits we can only iterate over the first 10k members, so this data is incomplete***"
            } else {
                "***请注意: 由于tg限制 我们只能遍历前10k人 此次获得到的数据并不完整***"
            }
            .to_string(),
        );
    }
    lines.join("\n")
}

/// Python `round(x, 2)` then f-string: 50.0 -> "50.0", 33.33 -> "33.33".
fn format_percent(p: f64) -> String {
    if p == p.trunc() {
        format!("{p:.1}")
    } else {
        let s = format!("{p:.2}");
        s.trim_end_matches('0').to_string()
    }
}

// ---- Handler decision logic (plugins/dc.py `dc()`) ----
//
// Python flow: edit to WAIT_TEXT, then exactly one branch —
// reply target, private chat, or group tally. The transport layer
// performs the edits/lookups; these functions decide which branch
// and produce the exact terminal strings.

/// First edit, before any branch (`context.edit("Please wait...")`).
pub const WAIT_TEXT: &str = "Please wait...";

pub fn wait_text(en: bool) -> &'static str {
    let _ = en;
    WAIT_TEXT
}

/// Reply message has neither `from_user` nor `sender_chat`.
pub const REPLY_NO_USER_TEXT: &str = "出错啦！";

pub fn reply_no_user_text(en: bool) -> &'static str {
    if en { "Something went wrong!" } else { REPLY_NO_USER_TEXT }
}

/// DC lookup failed / unavailable (Python `except:` arm; the
/// author expects this when the user has no visible avatar).
pub const CANNOT_QUERY_TEXT: &str =
    "无法查询! 您是否设置了头像呢？我是否可以看到你的头像呢？";

pub fn cannot_query_text(en: bool) -> &'static str {
    if en {
        "Cannot query! Have you set a profile photo? Can I see your profile photo?"
    } else {
        CANNOT_QUERY_TEXT
    }
}

/// Member-count threshold for the force guard (`count >= 10000`).
pub const FORCE_THRESHOLD: i64 = 10_000;

/// `get_chat_members(limit=9999)` cap for the group tally.
pub const MEMBER_FETCH_LIMIT: u64 = 9_999;

/// Who sent the replied-to message, reduced to what Python reads:
/// `reply_to_message.from_user or reply_to_message.sender_chat`,
/// then `.dc_id` on whichever was present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplySender {
    User { dc_id: Option<u8> },
    Chat { dc_id: Option<u8> },
    /// Reply exists but has neither sender (Python `if not user`).
    Missing,
}

impl ReplySender {
    fn dc_id(self) -> Option<Option<u8>> {
        match self {
            ReplySender::User { dc_id } | ReplySender::Chat { dc_id } => Some(dc_id),
            ReplySender::Missing => None,
        }
    }
}

/// What the transport layer should do after the WAIT_TEXT edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DcAction {
    /// Terminal edit with this exact text.
    Edit(String),
    /// Private chat: `bot.get_users(chat_id)`, then feed the
    /// result (or failure) to [`resolve_private_lookup`].
    LookupPrivateUser,
    /// Group: `bot.get_chat_members_count(chat_id)`, then feed
    /// the count to [`decide_group`].
    CountMembers,
}

/// Branch selection, in Python's order: a reply wins over
/// everything (args are ignored), then private chat
/// (`chat.id > 0`; note id 0 falls into the group branch, as in
/// Python), otherwise group tally. Args play no part here; they
/// are only consulted later, by the group force guard.
pub fn decide(chat_id: i64, reply: Option<ReplySender>, en: bool) -> DcAction {
    if let Some(sender) = reply {
        return DcAction::Edit(match sender.dc_id() {
            None => reply_no_user_text(en).to_string(),
            Some(dc_id) => format_reply_dc(dc_id, en),
        });
    }
    if chat_id > 0 {
        DcAction::LookupPrivateUser
    } else {
        DcAction::CountMembers
    }
}

/// Reply-branch result: `您所在的位置: DC{dc_id}`. `None` (no
/// visible photo DC) maps to CANNOT_QUERY_TEXT — Python would
/// render `DCNone` if `dc_id` were `None` rather than raising;
/// we deliberately take the author's intended error arm instead.
pub fn format_reply_dc(dc_id: Option<u8>, en: bool) -> String {
    match dc_id {
        Some(dc) if en => format!("Your location: DC{dc}"),
        Some(dc) => format!("您所在的位置: DC{dc}"),
        None => cannot_query_text(en).to_string(),
    }
}

/// Private-branch result after `get_users`: `他所在的位置: DC{dc_id}`,
/// with lookup failure (`None` outer) and missing DC (`Some(None)`)
/// both landing on Python's `except:` text.
pub fn resolve_private_lookup(lookup: Option<Option<u8>>, en: bool) -> String {
    match lookup {
        Some(Some(dc)) if en => format!("Their location: DC{dc}"),
        Some(Some(dc)) => format!("他所在的位置: DC{dc}"),
        _ => cannot_query_text(en).to_string(),
    }
}

/// Group branch after the member count is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupAction {
    /// Terminal edit (the force hint).
    Edit(String),
    /// Iterate up to `limit` members, tally, then
    /// [`finish_group`]. `truncated` is Python's
    /// `count >= 10000` disclaimer condition.
    Tally { limit: u64, truncated: bool },
}

pub fn decide_group(member_count: i64, raw_args: &str, en: bool) -> GroupAction {
    if needs_force(member_count, raw_args) {
        GroupAction::Edit(force_hint_text(en).to_string())
    } else {
        GroupAction::Tally {
            limit: MEMBER_FETCH_LIMIT,
            truncated: member_count >= FORCE_THRESHOLD,
        }
    }
}

/// Terminal group edit: the distribution report, with the >10k
/// disclaimer iff the chat has at least FORCE_THRESHOLD members
/// (even when `force` was given — Python keys it off `count`).
pub fn finish_group(d: &DcDistribution, member_count: i64, en: bool) -> String {
    format_report(d, member_count >= FORCE_THRESHOLD, en)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(dc: Option<u8>) -> MemberSample {
        MemberSample { is_bot: false, is_deleted: false, dc_id: dc }
    }

    #[test]
    fn tally_counts_and_filters() {
        let d = tally([
            user(Some(1)),
            user(Some(5)),
            user(Some(5)),
            user(None),
            user(Some(9)), // out of range -> failed
            MemberSample { is_bot: true, is_deleted: false, dc_id: Some(2) },
            MemberSample { is_bot: false, is_deleted: true, dc_id: Some(2) },
        ]);
        assert_eq!(d.users, 5);
        assert_eq!(d.bots, 1);
        assert_eq!(d.deleted, 1);
        assert_eq!(d.per_dc, [1, 0, 0, 0, 2]);
        assert_eq!(d.failed, 2);
    }

    #[test]
    fn percent_rounding() {
        let d = tally([user(Some(1)), user(Some(2)), user(Some(2))]);
        assert_eq!(d.percent(1), 33.33);
        assert_eq!(d.percent(2), 66.67);
        assert_eq!(d.percent(3), 0.0);
        assert_eq!(DcDistribution::default().percent(1), 0.0);
    }

    #[test]
    fn report_format_matches_python() {
        let d = tally([user(Some(1)), user(Some(5))]);
        let out = format_report(&d, false, false);
        assert!(out.starts_with("DC:\n> DC1用户: **1** 分遗产占比: **50.0%**"));
        assert!(out.contains("> DC5用户: **1** 分遗产占比: **50.0%**"));
        assert!(out.contains("> 无法获取在哪个DC的用户: **0**"));
        assert!(out.contains("> 已自动过滤掉 **0** 个 Bot, **0** 个 死号"));
        assert!(!out.contains("并不完整"));
        assert!(format_report(&d, true, false).contains("并不完整"));
    }

    #[test]
    fn force_guard() {
        assert!(needs_force(10_000, ""));
        assert!(!needs_force(10_000, "force"));
        assert!(!needs_force(9_999, ""));
        // Exact match only (Python `arguments != "force"`), modulo
        // the parser's trimming of raw_args.
        assert!(needs_force(10_000, "Force"));
        assert!(needs_force(10_000, "force now"));
        assert!(!needs_force(10_000, " force "));
    }

    #[test]
    fn tally_bot_and_deleted_counts_as_bot() {
        // Python: `elif m.user.is_bot` before the deleted else-arm.
        let d = tally([MemberSample {
            is_bot: true,
            is_deleted: true,
            dc_id: Some(1),
        }]);
        assert_eq!((d.users, d.bots, d.deleted), (0, 1, 0));
    }

    #[test]
    fn decide_reply_branch_wins() {
        // Reply in a group, reply in private: same branch, exact text.
        assert_eq!(
            decide(-1001, Some(ReplySender::User { dc_id: Some(5) }), false),
            DcAction::Edit("您所在的位置: DC5".to_string())
        );
        assert_eq!(
            decide(42, Some(ReplySender::Chat { dc_id: Some(1) }), false),
            DcAction::Edit("您所在的位置: DC1".to_string())
        );
        assert_eq!(
            decide(-1001, Some(ReplySender::Missing), false),
            DcAction::Edit("出错啦！".to_string())
        );
        assert_eq!(
            decide(-1001, Some(ReplySender::User { dc_id: None }), false),
            DcAction::Edit(
                "无法查询! 您是否设置了头像呢？我是否可以看到你的头像呢？".to_string()
            )
        );
    }

    #[test]
    fn decide_private_vs_group() {
        assert_eq!(decide(42, None, false), DcAction::LookupPrivateUser);
        assert_eq!(decide(-1001, None, false), DcAction::CountMembers);
        // Python `chat.id > 0`: id 0 is not private.
        assert_eq!(decide(0, None, false), DcAction::CountMembers);
        assert_eq!(WAIT_TEXT, "Please wait...");
    }

    #[test]
    fn private_lookup_resolution() {
        assert_eq!(resolve_private_lookup(Some(Some(2)), false), "他所在的位置: DC2");
        assert_eq!(resolve_private_lookup(Some(None), false), CANNOT_QUERY_TEXT);
        assert_eq!(resolve_private_lookup(None, false), CANNOT_QUERY_TEXT);
    }

    #[test]
    fn group_decision_and_finish() {
        assert_eq!(
            decide_group(9_999, "", false),
            GroupAction::Tally { limit: 9_999, truncated: false }
        );
        assert_eq!(
            decide_group(10_000, "", false),
            GroupAction::Edit(
                "太...太多人了... 我会...会...会坏掉的...\n\n\
                 如果您执意要运行的的话，您可以使用指令 -dc force"
                    .to_string()
            )
        );
        assert_eq!(
            decide_group(25_000, "force", false),
            GroupAction::Tally { limit: 9_999, truncated: true }
        );
        // Disclaimer keys off member count, not the force arg.
        let d = tally([user(Some(1))]);
        assert!(!finish_group(&d, 9_999, false).contains("并不完整"));
        assert!(finish_group(&d, 10_000, false).contains(
            "***请注意: 由于tg限制 我们只能遍历前10k人 此次获得到的数据并不完整***"
        ));
    }

    #[test]
    fn english_output() {
        let d = tally([user(Some(1)), user(Some(5))]);
        let out = format_report(&d, true, true);
        assert!(out.starts_with("DC:\n> DC1 users: **1** share: **50.0%**"));
        assert!(out.contains("> Users whose DC could not be determined: **0**"));
        assert!(out.contains(
            "> Automatically filtered out **0** bots and **0** deleted accounts"
        ));
        assert!(out.contains("this data is incomplete"));
        assert_eq!(
            decide(-1001, Some(ReplySender::User { dc_id: Some(5) }), true),
            DcAction::Edit("Your location: DC5".to_string())
        );
        assert_eq!(
            decide(-1001, Some(ReplySender::Missing), true),
            DcAction::Edit("Something went wrong!".to_string())
        );
        assert_eq!(
            decide(-1001, Some(ReplySender::User { dc_id: None }), true),
            DcAction::Edit(
                "Cannot query! Have you set a profile photo? Can I see your profile photo?"
                    .to_string()
            )
        );
        assert_eq!(resolve_private_lookup(Some(Some(2)), true), "Their location: DC2");
        assert_eq!(resolve_private_lookup(None, true), cannot_query_text(true));
        assert_eq!(
            decide_group(10_000, "", true),
            GroupAction::Edit(force_hint_text(true).to_string())
        );
        assert!(force_hint_text(true).contains("-dc force"));
        assert_eq!(wait_text(true), "Please wait...");
        assert!(description_text(true).starts_with("View this group's DC"));
        assert_eq!(description_text(false), DESCRIPTION);
        assert_eq!(force_hint_text(false), FORCE_HINT);
        assert!(finish_group(&d, 10_000, true).contains("incomplete"));
    }
}
