//! Escaping helpers for MuseMaid's Telegram markdown dialect
//! (`**bold**`, `__italic__`, `--strike--`, `||spoiler||`,
//! `` `code` ``, fenced pre blocks, `[text](url)`), as parsed by
//! `musemaid-telegram`'s `parse_markdown`.
//!
//! Any dynamic / untrusted value interpolated into a markdown
//! template (user names, chat titles, API fields, error strings,
//! shell commands, ...) must go through one of these, otherwise
//! characters like `__`, `**`, `` ` `` or `[x](url)` in the value
//! break out of the intended formatting — or inject formatting /
//! links of their own. The parser honours `\`-escapes for exactly
//! the characters [`escape`] escapes, so escaped text renders
//! verbatim.

/// Characters that start (or end) a construct in the dialect and
/// therefore need a `\` prefix in plain text.
const ESCAPABLE: &[char] = &['\\', '`', '*', '_', '-', '|', '[', ']', '(', ')'];

/// Escape plain text for interpolation into a markdown template
/// (outside code spans and link URLs). Also suitable for link
/// labels: `\[` / `\]` keep a name containing `](...)` from
/// terminating the label early.
///
/// `-`, `_` and `|` are only markers in pairs (`--`, `__`,
/// `||`), so a lone one stays readable (`MuseMaid-Rust`,
/// `foo_bar`); they are escaped when doubled or at either end
/// of the value, where they could merge with a surrounding
/// template marker. Everything else escapable is always escaped.
pub fn escape(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (idx, &c) in chars.iter().enumerate() {
        let pair_marker = matches!(c, '-' | '_' | '|');
        let needs_escape = if pair_marker {
            idx == 0 || idx + 1 == chars.len() || chars[idx - 1] == c
        } else {
            ESCAPABLE.contains(&c)
        };
        if needs_escape {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Escape text placed inside an inline `` `code` `` span or a
/// fenced pre block. Only the backtick can break out of those;
/// the parser turns `` \` `` back into a literal backtick and
/// leaves every other backslash untouched, so paths / regexes
/// round-trip unchanged.
pub fn escape_code(s: &str) -> String {
    s.replace('`', "\\`")
}

/// Escape a URL placed inside `[text](...)`: `)` would end the
/// link early and a raw space makes the entity invalid, so both
/// are neutralised (`\)` is unescaped by the parser, space is
/// percent-encoded).
pub fn escape_url(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ')' => out.push_str("\\)"),
            ' ' => out.push_str("%20"),
            c => out.push(c),
        }
    }
    out
}

/// Escape plain text for interpolation into an HTML template
/// (Python `html.escape`, quote=True).
pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_neutralises_every_marker() {
        assert_eq!(
            escape(r"a**b__c--d||e`f[g](h)\i"),
            r"a\*\*b_\_c-\-d|\|e\`f\[g\]\(h\)\\i"
        );
        // Lone pair-markers stay readable; doubled or edge ones
        // are escaped so they cannot form/merge into a marker.
        assert_eq!(escape("MuseMaid-Rust foo_bar a|b"), "MuseMaid-Rust foo_bar a|b");
        assert_eq!(escape("-x"), r"\-x");
        assert_eq!(escape("x-"), r"x\-");
        assert_eq!(escape("_"), r"\_");
        assert_eq!(escape("a---b"), r"a-\-\-b");
        // Ordinary text (incl. CJK and single punctuation the
        // dialect does not parse) is untouched.
        assert_eq!(escape("阿绿 hello, world! #tag ~x~"), "阿绿 hello, world! #tag ~x~");
    }

    #[test]
    fn escape_code_only_touches_backticks() {
        assert_eq!(escape_code(r"C:\path `x` ```"), r"C:\path \`x\` \`\`\`");
        assert_eq!(escape_code("plain"), "plain");
    }

    #[test]
    fn escape_url_closes_no_link_early() {
        assert_eq!(
            escape_url(r"https://example.com/a b)c\d"),
            r"https://example.com/a%20b\)c\\d"
        );
    }

    #[test]
    fn escape_html_matches_python() {
        assert_eq!(
            escape_html("<a href=\"x\">&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&#x27;&lt;/a&gt;"
        );
    }
}
