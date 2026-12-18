//! `ip` plugin pure logic: ip-api.com response model + formatting,
//! and target extraction from the command argument. Port of
//! plugins/ip.py; the HTTP fetch itself lands in a later phase.
//!
//! i18n: the plain consts are the zh text (byte-identical to the
//! Python original); every user-visible string also has a
//! `<name>_text(en)` selector and every text-producing function
//! takes `en: bool` as its last parameter.

pub const DESCRIPTION: &str = "IPINFO （或者回复一句话）";
pub const PARAMETERS: &str = "[ip/域名]";

pub fn description_text(en: bool) -> &'static str {
    if en { "IPINFO (or reply to a message)" } else { DESCRIPTION }
}

pub fn parameters_text(en: bool) -> &'static str {
    if en { "[ip/domain]" } else { PARAMETERS }
}

use musemaid_core::markdown::{
    escape as md_escape, escape_code as md_escape_code,
    escape_url as md_escape_url,
};
use serde::Deserialize;

/// Subset of ip-api.com `/json/{target}` with the fields the Python
/// plugin requests:
/// status,message,country,regionName,city,lat,lon,isp,org,as,
/// mobile,proxy,hosting,query
#[derive(Debug, Clone, Deserialize)]
pub struct IpApiResponse {
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub country: String,
    #[serde(default, rename = "regionName")]
    pub region_name: String,
    #[serde(default)]
    pub city: String,
    #[serde(default)]
    pub lat: f64,
    #[serde(default)]
    pub lon: f64,
    #[serde(default)]
    pub isp: String,
    #[serde(default)]
    pub org: String,
    #[serde(default, rename = "as")]
    pub as_: String,
    #[serde(default)]
    pub mobile: bool,
    #[serde(default)]
    pub proxy: bool,
    #[serde(default)]
    pub hosting: bool,
    #[serde(default)]
    pub query: String,
}

/// Format like plugins/ip.py `get_ip_info`. `None` on status=fail
/// (Python returns "" and the caller edits to empty / error text).
pub fn format_ip_info(target: &str, r: &IpApiResponse, en: bool) -> Option<String> {
    if r.status != "success" {
        return None;
    }
    let mut lines = vec![if en {
        format!("Target: `{}`", md_escape_code(target))
    } else {
        format!("查询目标： `{}`", md_escape_code(target))
    }];
    if r.query != target {
        lines.push(if en {
            format!("Resolved address: `{}`", md_escape_code(&r.query))
        } else {
            format!("解析地址： `{}`", md_escape_code(&r.query))
        });
    }
    lines.push(if en {
        format!("Region: `{} - {} - {}`", md_escape_code(&r.country), md_escape_code(&r.region_name), md_escape_code(&r.city))
    } else {
        format!("地区： `{} - {} - {}`", md_escape_code(&r.country), md_escape_code(&r.region_name), md_escape_code(&r.city))
    });
    lines.push(if en {
        format!("Coordinates: `{},{}`", fmt_num(r.lat), fmt_num(r.lon))
    } else {
        format!("经纬度： `{},{}`", fmt_num(r.lat), fmt_num(r.lon))
    });
    lines.push(if en {
        format!("ISP: `{}`", md_escape_code(&r.isp))
    } else {
        format!("ISP： `{}`", md_escape_code(&r.isp))
    });
    if !r.org.is_empty() {
        lines.push(if en {
            format!("Organization: `{}`", md_escape_code(&r.org))
        } else {
            format!("组织： `{}`", md_escape_code(&r.org))
        });
    }
    // Python: `contextlib.suppress(Exception)` around
    // `"[" + as + "](https://bgp.he.net/" + as.split()[0] + ")"` —
    // any non-empty `as` yields a line; empty/whitespace raises
    // IndexError and is suppressed.
    if let Some(asn) = r.as_.split_whitespace().next() {
        lines.push(format!("[{}](https://bgp.he.net/{})", md_escape(&r.as_), md_escape_url(asn)));
    }
    if r.mobile {
        lines.push(
            if en {
                "This IP may be a **cellular/mobile data IP**"
            } else {
                "此 IP 可能为**蜂窝移动数据 IP**"
            }
            .to_string(),
        );
    }
    if r.proxy {
        lines.push(
            if en {
                "This IP may be a **proxy IP**"
            } else {
                "此 IP 可能为**代理 IP**"
            }
            .to_string(),
        );
    }
    if r.hosting {
        lines.push(
            if en {
                "This IP may be a **datacenter IP**"
            } else {
                "此 IP 可能为**数据中心 IP**"
            }
            .to_string(),
        );
    }
    Some(lines.join("\n"))
}

/// Python `str(float)`: 35.6895 -> "35.6895", 139.0 -> "139.0".
/// Note: Python joins lat/lon with "," (no space); we keep that.
fn fmt_num(v: f64) -> String {
    if v == v.trunc() {
        format!("{v:.1}")
    } else {
        format!("{v}")
    }
}

/// Extract the lookup target from a raw argument, mirroring the
/// Python urlparse logic: URL -> hostname (urlparse lowercases
/// it), bare host/IP -> itself, bare IPv6-ish (colons, no dots)
/// -> itself.
///
/// Deliberate divergences from literal urlparse quirks: Python
/// keeps the whole path for scheme-less `example.com/path` and
/// `1.2.3.4:8080`, and parses `example.com:8080` as
/// scheme=`example.com`, path=`8080` (querying `8080`). We strip
/// path/port to the host in those cases instead of querying a
/// target ip-api cannot resolve.
pub fn extract_target(arg: &str) -> String {
    let arg = arg.trim();
    if let Some((_, rest)) = arg.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        // Strip userinfo and port (keep bracketed IPv6 intact).
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        if let Some(end) = authority.find(']') {
            return authority[..=end]
                .trim_matches(['[', ']'])
                .to_ascii_lowercase();
        }
        return authority
            .split(':')
            .next()
            .unwrap_or(authority)
            .to_ascii_lowercase();
    }
    if arg.contains(':') && !arg.contains('.') {
        // Bare IPv6 literal, Python keeps the whole argument.
        return arg.to_string();
    }
    // host[:port][/path] -> host
    let host = arg.split('/').next().unwrap_or(arg);
    host.split(':').next().unwrap_or(host).to_string()
}

pub fn ip_api_url(target: &str) -> String {
    format!(
        "http://ip-api.com/json/{target}?fields=status,message,country,\
         regionName,city,lat,lon,isp,org,as,mobile,proxy,hosting,query"
    )
}

// ---- Handler decision logic (plugins/ip.py `ipinfo()`) ----
//
// Python flow: capture the reply, edit to SEARCHING_TEXT, then
// args branch, else reply-entity branch, else NOT_FOUND_TEXT.
// Any exception anywhere also lands on NOT_FOUND_TEXT. The
// transport layer performs the edit + HTTP GET; these functions
// decide the target and the exact terminal strings.

/// First edit, before any branch (`message.edit("正在查询中...")`).
pub const SEARCHING_TEXT: &str = "正在查询中...";

pub fn searching_text(en: bool) -> &'static str {
    if en { "Searching..." } else { SEARCHING_TEXT }
}

/// No target found, and the catch-all exception arm.
pub const NOT_FOUND_TEXT: &str = "没有找到要查询的 ip/域名 ...";

pub fn not_found_text(en: bool) -> &'static str {
    if en {
        "No ip/domain to look up was found ..."
    } else {
        NOT_FOUND_TEXT
    }
}

/// One message entity of the replied-to message. `offset` and
/// `length` are Telegram UTF-16 code units, as delivered by the
/// API. (Python slices the `str` by these numbers directly, which
/// is off by one per astral-plane character before the entity;
/// [`entity_text`] converts properly — deliberate divergence.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyEntity {
    pub offset: usize,
    pub length: usize,
}

/// The replied-to message, reduced to what Python reads:
/// `reply.text` (None for media without caption text) and
/// `reply.entities`.
#[derive(Debug, Clone, Copy)]
pub struct ReplyMessage<'a> {
    pub text: Option<&'a str>,
    pub entities: &'a [ReplyEntity],
}

/// What the transport layer should do after the SEARCHING_TEXT edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpAction {
    /// GET [`ip_api_url`] for this target, then feed the parsed
    /// response (or failure) to [`finish_lookup`].
    Lookup(String),
    /// Terminal edit with this exact text.
    Edit(String),
}

/// Branch selection, in Python's order:
/// 1. Non-empty args win over any reply; the target is
///    [`extract_target`] of the whole raw argument string.
/// 2. Else, if there is a reply, only its FIRST entity is ever
///    used (Python `return`s inside the entity loop) — even if
///    that entity turns out unusable. A reply with no entities,
///    or no text (Python raises on `None[...]`), is NOT_FOUND.
/// 3. Else NOT_FOUND.
pub fn decide(raw_args: &str, reply: Option<ReplyMessage>, en: bool) -> IpAction {
    if !raw_args.trim().is_empty() {
        return IpAction::Lookup(extract_target(raw_args));
    }
    if let Some(reply) = reply {
        if let (Some(text), Some(entity)) = (reply.text, reply.entities.first()) {
            let entity_str = entity_text(text, entity);
            return IpAction::Lookup(extract_target(&entity_str));
        }
    }
    IpAction::Edit(not_found_text(en).to_string())
}

/// Slice `text` by a Telegram entity's UTF-16 offset/length.
/// Out-of-range spans clamp to the text, like Python slicing;
/// a span boundary inside a surrogate pair rounds outward to
/// the containing character.
pub fn entity_text(text: &str, entity: &ReplyEntity) -> String {
    let start = entity.offset;
    let end = entity.offset.saturating_add(entity.length);
    let mut out = String::new();
    let mut pos = 0usize; // UTF-16 code-unit position
    for ch in text.chars() {
        let next = pos + ch.len_utf16();
        if next > start && pos < end {
            out.push(ch);
        }
        pos = next;
        if pos >= end {
            break;
        }
    }
    out
}

/// Terminal edit after the HTTP lookup. `None` is a transport/
/// parse failure (Python exception arm). A parsed response with
/// status != "success" makes Python's `get_ip_info` return `""`
/// (or `None` for an unrecognised status); editing a message to
/// empty text is rejected by Telegram, raising into the same
/// exception arm — so every failure lands on NOT_FOUND_TEXT.
pub fn finish_lookup(
    target: &str,
    response: Option<&IpApiResponse>,
    en: bool,
) -> String {
    match response.and_then(|r| format_ip_info(target, r, en)) {
        Some(text) => text,
        None => not_found_text(en).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUCCESS: &str = include_str!("../tests/fixtures/ip_api_success.json");
    const FAIL: &str = include_str!("../tests/fixtures/ip_api_fail.json");

    #[test]
    fn format_success_fixture() {
        let r: IpApiResponse = serde_json::from_str(SUCCESS).unwrap();
        let out = format_ip_info("example.com", &r, false).unwrap();
        assert!(out.starts_with("查询目标： `example.com`"));
        assert!(out.contains("解析地址： `93.184.215.14`"));
        assert!(out.contains("地区： `United States - California - Los Angeles`"));
        assert!(out.contains("经纬度： `34.0544,-118.2441`"));
        assert!(out.contains("ISP： `Edgecast Inc.`"));
        assert!(out.contains("[AS15133 Edgecast Inc.](https://bgp.he.net/AS15133)"));
        assert!(out.contains("此 IP 可能为**数据中心 IP**"));
        assert!(!out.contains("蜂窝"));
        assert!(!out.contains("代理"));
    }

    #[test]
    fn format_same_query_omits_resolved_line() {
        let r: IpApiResponse = serde_json::from_str(SUCCESS).unwrap();
        let out = format_ip_info("93.184.215.14", &r, false).unwrap();
        assert!(!out.contains("解析地址"));
    }

    #[test]
    fn format_fail_fixture_is_none() {
        let r: IpApiResponse = serde_json::from_str(FAIL).unwrap();
        assert_eq!(format_ip_info("256.0.0.1", &r, false), None);
    }

    #[test]
    fn extract_target_cases() {
        assert_eq!(extract_target("example.com"), "example.com");
        assert_eq!(extract_target("https://example.com/path?q=1"), "example.com");
        assert_eq!(extract_target("https://user@example.com:8443/x"), "example.com");
        assert_eq!(extract_target("1.2.3.4"), "1.2.3.4");
        assert_eq!(extract_target("1.2.3.4:8080"), "1.2.3.4");
        assert_eq!(extract_target("2001:db8::1"), "2001:db8::1");
        assert_eq!(extract_target("https://[2001:db8::1]:443/x"), "2001:db8::1");
        // urlparse hostname is lowercased; bare host is kept as-is.
        assert_eq!(extract_target("https://EXAMPLE.com/X"), "example.com");
        assert_eq!(extract_target("EXAMPLE.com"), "EXAMPLE.com");
        assert_eq!(extract_target("example.com/path"), "example.com");
        assert_eq!(extract_target(""), "");
    }

    #[test]
    fn format_as_line_any_nonempty() {
        let mut r: IpApiResponse = serde_json::from_str(SUCCESS).unwrap();
        r.as_ = "15133 Edgecast Inc.".to_string();
        let out = format_ip_info("example.com", &r, false).unwrap();
        assert!(out.contains("[15133 Edgecast Inc.](https://bgp.he.net/15133)"));
        r.as_ = String::new();
        let out = format_ip_info("example.com", &r, false).unwrap();
        assert!(!out.contains("bgp.he.net"));
        // Unknown status: Python returns None implicitly.
        r.status = "weird".to_string();
        assert_eq!(format_ip_info("example.com", &r, false), None);
    }

    #[test]
    fn decide_args_win_over_reply() {
        let reply = ReplyMessage {
            text: Some("see 1.2.3.4"),
            entities: &[ReplyEntity { offset: 4, length: 7 }],
        };
        assert_eq!(
            decide("https://EXAMPLE.com/x", Some(reply), false),
            IpAction::Lookup("example.com".to_string())
        );
        assert_eq!(
            decide("2001:db8::1", None, false),
            IpAction::Lookup("2001:db8::1".to_string())
        );
        assert_eq!(SEARCHING_TEXT, "正在查询中...");
    }

    #[test]
    fn decide_reply_first_entity_only() {
        let reply = ReplyMessage {
            text: Some("a.example b.example"),
            entities: &[
                ReplyEntity { offset: 0, length: 9 },
                ReplyEntity { offset: 10, length: 9 },
            ],
        };
        assert_eq!(
            decide("", Some(reply), false),
            IpAction::Lookup("a.example".to_string())
        );
        // Whitespace-only args fall through to the reply branch
        // (the command parser trims raw_args).
        assert_eq!(
            decide("  ", Some(reply), false),
            IpAction::Lookup("a.example".to_string())
        );
    }

    #[test]
    fn decide_not_found_cases() {
        let want = IpAction::Edit("没有找到要查询的 ip/域名 ...".to_string());
        assert_eq!(decide("", None, false), want);
        // Reply without entities.
        assert_eq!(
            decide("", Some(ReplyMessage { text: Some("hi"), entities: &[] }), false),
            want
        );
        // Reply without text (media): Python raises -> not found.
        assert_eq!(
            decide(
                "",
                Some(ReplyMessage {
                    text: None,
                    entities: &[ReplyEntity { offset: 0, length: 1 }],
                }),
                false
            ),
            want
        );
    }

    #[test]
    fn entity_text_utf16_offsets() {
        // 🍙 is 2 UTF-16 units; entity after it starts at offset 3.
        let text = "🍙 1.2.3.4 end";
        assert_eq!(
            entity_text(text, &ReplyEntity { offset: 3, length: 7 }),
            "1.2.3.4"
        );
        // Clamping, like Python slicing.
        assert_eq!(
            entity_text("abc", &ReplyEntity { offset: 1, length: 99 }),
            "bc"
        );
        assert_eq!(
            entity_text("abc", &ReplyEntity { offset: 99, length: 1 }),
            ""
        );
        // Full decide() path through an emoji-prefixed reply.
        let reply = ReplyMessage {
            text: Some(text),
            entities: &[ReplyEntity { offset: 3, length: 7 }],
        };
        assert_eq!(
            decide("", Some(reply), false),
            IpAction::Lookup("1.2.3.4".to_string())
        );
    }

    #[test]
    fn finish_lookup_outcomes() {
        let ok: IpApiResponse = serde_json::from_str(SUCCESS).unwrap();
        assert!(finish_lookup("example.com", Some(&ok), false)
            .starts_with("查询目标： `example.com`"));
        let fail: IpApiResponse = serde_json::from_str(FAIL).unwrap();
        assert_eq!(finish_lookup("256.0.0.1", Some(&fail), false), NOT_FOUND_TEXT);
        assert_eq!(finish_lookup("example.com", None, false), NOT_FOUND_TEXT);
    }

    #[test]
    fn english_output() {
        let mut r: IpApiResponse = serde_json::from_str(SUCCESS).unwrap();
        r.mobile = true;
        r.proxy = true;
        let out = format_ip_info("example.com", &r, true).unwrap();
        assert!(out.starts_with("Target: `example.com`"));
        assert!(out.contains("Resolved address: `93.184.215.14`"));
        assert!(out.contains("Region: `United States - California - Los Angeles`"));
        assert!(out.contains("Coordinates: `34.0544,-118.2441`"));
        assert!(out.contains("ISP: `Edgecast Inc.`"));
        assert!(out.contains("This IP may be a **cellular/mobile data IP**"));
        assert!(out.contains("This IP may be a **proxy IP**"));
        assert!(out.contains("This IP may be a **datacenter IP**"));
        assert_eq!(searching_text(true), "Searching...");
        assert_eq!(searching_text(false), SEARCHING_TEXT);
        assert_eq!(
            decide("", None, true),
            IpAction::Edit("No ip/domain to look up was found ...".to_string())
        );
        assert_eq!(finish_lookup("example.com", None, true), not_found_text(true));
        assert!(finish_lookup("example.com", Some(&r), true).starts_with("Target:"));
        assert_eq!(description_text(true), "IPINFO (or reply to a message)");
        assert_eq!(parameters_text(true), "[ip/domain]");
        assert_eq!(description_text(false), DESCRIPTION);
    }
}
