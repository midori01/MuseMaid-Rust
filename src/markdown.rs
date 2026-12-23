//! The Telegram markdown dialect used for all replies: `**bold**`,
//! `__italic__`, `--strike--`, `||spoiler||`, `` `code` ``, fenced blocks and
//! `[text](url)`, with `\` escaping any marker character.

use grammers_client::message::InputMessage;
use grammers_client::tl::{enums::MessageEntity, types};

const ESCAPABLE: &[u8] = b"\\`*_-|[]()";

/// Escape text for use outside code spans. `-`, `_` and `|` only form markers
/// in pairs, so a lone one inside the text stays as it is.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut previous = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let edge = previous.is_none() || previous == Some(c) || chars.peek().is_none();
        if (matches!(c, '-' | '_' | '|') && edge) || matches!(c, '\\' | '`' | '*' | '[' | ']' | '(' | ')') {
            out.push('\\');
        }
        out.push(c);
        previous = Some(c);
    }
    out
}

/// Escape text for use inside code spans and blocks.
pub fn escape_code(text: &str) -> String {
    text.replace('`', "\\`")
}

/// Escape a URL for use inside `[text](url)`.
pub fn escape_url(url: &str) -> String {
    url.replace('\\', "\\\\").replace(')', "\\)").replace(' ', "%20")
}

pub fn message(text: &str) -> InputMessage {
    let (text, entities) = parse(text);
    InputMessage::new().text(text).fmt_entities(entities)
}

pub fn parse(text: &str) -> (String, Vec<MessageEntity>) {
    let mut parser = Parser::default();
    parser.run(text);
    (parser.text, parser.entities)
}

#[derive(Default)]
struct Parser {
    text: String,
    /// Length of `text` in UTF-16 units, as Telegram counts offsets.
    units: i32,
    entities: Vec<MessageEntity>,
}

impl Parser {
    fn run(&mut self, mut rest: &str) {
        while let Some(c) = rest.chars().next() {
            let used = self.construct(rest).unwrap_or_else(|| {
                self.push(c);
                c.len_utf8()
            });
            rest = &rest[used..];
        }
    }

    /// Telegram drops the formatting of messages with control characters.
    fn push(&mut self, c: char) {
        if !c.is_control() || matches!(c, '\n' | '\t') {
            self.text.push(c);
            self.units += c.len_utf16() as i32;
        }
    }

    /// Append `text`; returns its offset and length.
    fn append(&mut self, text: &str) -> (i32, i32) {
        let offset = self.units;
        text.chars().for_each(|c| self.push(c));
        (offset, self.units - offset)
    }

    /// Render the construct at the start of `rest`; returns its byte length.
    fn construct(&mut self, rest: &str) -> Option<usize> {
        match rest.as_bytes()[0] {
            b'\\' if is_escape(rest) => {
                self.push(rest.as_bytes()[1] as char);
                Some(2)
            }
            b'`' if rest.starts_with("```") => self.block(rest),
            b'`' => {
                let close = find_unescaped_backtick(rest, 1, "`").filter(|close| *close > 1)?;
                let (offset, length) = self.append(&unescape_code(&rest[1..close]));
                self.entity(length, types::MessageEntityCode { offset, length });
                Some(close + 1)
            }
            b'[' => self.link(rest),
            b'*' | b'_' | b'-' | b'|' => {
                ["***", "**", "__", "--", "||"].into_iter().find_map(|marker| self.emphasis(rest, marker))
            }
            _ => None,
        }
    }

    fn entity(&mut self, length: i32, entity: impl Into<MessageEntity>) {
        if length > 0 {
            self.entities.push(entity.into());
        }
    }

    fn block(&mut self, rest: &str) -> Option<usize> {
        let close = find_unescaped_backtick(rest, 3, "```")?;
        let inner = &rest[3..close];
        let (language, body) = match inner.split_once('\n') {
            Some((first, body)) if !first.contains(' ') && first.len() <= 20 => (first, body),
            _ => ("", inner),
        };
        // An entity that reaches into trailing newlines, which Telegram
        // trims, would be dropped.
        let (offset, length) = self.append(unescape_code(body).trim_end_matches(['\n', '\r']));
        self.entity(length, types::MessageEntityPre { offset, length, language: language.into() });
        Some(close + 3)
    }

    fn link(&mut self, rest: &str) -> Option<usize> {
        let label_end = find_unescaped(rest, 1, "](")?;
        let url_end = find_unescaped(rest, label_end + 2, ")")?;
        let (label, url) = (unescape(&rest[1..label_end]), unescape(&rest[label_end + 2..url_end]));
        if label.is_empty() || url.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        let (offset, length) = self.append(&label);
        self.entity(length, types::MessageEntityTextUrl { offset, length, url });
        Some(url_end + 1)
    }

    /// The content must not start or end with whitespace, so that text like
    /// `a || b || c` or `--help --version` stays literal.
    fn emphasis(&mut self, rest: &str, marker: &str) -> Option<usize> {
        let content = rest.strip_prefix(marker)?;
        if content.starts_with(char::is_whitespace) {
            return None;
        }
        let mut from = 0;
        let end = loop {
            let end = find_unescaped(content, from, marker)?;
            if end > 0 && !content[..end].ends_with(char::is_whitespace) {
                break end;
            }
            from = end + marker.len();
        };
        let offset = self.units;
        self.run(&content[..end]);
        let length = self.units - offset;
        if marker.starts_with("**") {
            self.entity(length, types::MessageEntityBold { offset, length });
        }
        match marker {
            "***" | "__" => self.entity(length, types::MessageEntityItalic { offset, length }),
            "--" => self.entity(length, types::MessageEntityStrike { offset, length }),
            "||" => self.entity(length, types::MessageEntitySpoiler { offset, length }),
            _ => {}
        }
        Some(end + 2 * marker.len())
    }
}

fn is_escape(text: &str) -> bool {
    matches!(text.as_bytes(), [b'\\', next, ..] if ESCAPABLE.contains(next))
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if is_escape(rest) {
            out.push(rest.as_bytes()[1] as char);
            rest = &rest[2..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

fn unescape_code(text: &str) -> String {
    text.replace("\\`", "`")
}

fn find_unescaped(text: &str, from: usize, marker: &str) -> Option<usize> {
    find_skipping(text, from, marker, is_escape)
}

/// Inside code only the backtick can be escaped.
fn find_unescaped_backtick(text: &str, from: usize, marker: &str) -> Option<usize> {
    find_skipping(text, from, marker, |rest| rest.starts_with("\\`"))
}

fn find_skipping(text: &str, from: usize, marker: &str, escaped: impl Fn(&str) -> bool) -> Option<usize> {
    let mut at = from;
    while let Some(c) = text[at..].chars().next() {
        if text[at..].starts_with(marker) {
            return Some(at);
        }
        at += if escaped(&text[at..]) { 2 } else { c.len_utf8() };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parsed text plus `kind:content` for each entity.
    fn render(text: &str) -> (String, Vec<String>) {
        let (plain, entities) = parse(text);
        let units: Vec<u16> = plain.encode_utf16().collect();
        let entities = entities.iter().map(|entity| {
            let (kind, offset, length) = match entity {
                MessageEntity::Bold(e) => ("bold", e.offset, e.length),
                MessageEntity::Italic(e) => ("italic", e.offset, e.length),
                MessageEntity::Strike(e) => ("strike", e.offset, e.length),
                MessageEntity::Spoiler(e) => ("spoiler", e.offset, e.length),
                MessageEntity::Code(e) => ("code", e.offset, e.length),
                MessageEntity::Pre(e) => (e.language.as_str(), e.offset, e.length),
                MessageEntity::TextUrl(e) => (e.url.as_str(), e.offset, e.length),
                _ => unreachable!(),
            };
            let content = &units[offset as usize..(offset + length) as usize];
            format!("{kind}:{}", String::from_utf16(content).unwrap())
        });
        let entities = entities.collect();
        (plain, entities)
    }

    #[test]
    fn constructs() {
        for (input, plain, entities) in [
            ("😀 **b __i__** x", "😀 b i x", vec!["italic:i", "bold:b i"]),
            ("***n*** --s-- ||p||", "n s p", vec!["bold:n", "italic:n", "strike:s", "spoiler:p"]),
            ("`a\\`b\\n`", "a`b\\n", vec!["code:a`b\\n"]),
            ("```sh\nls\n\n```", "ls", vec!["sh:ls"]),
            ("```one line```", "one line", vec![":one line"]),
            ("[a\\]](http://x/\\)y)", "a]", vec!["http://x/)y:a]"]),
            ("a\u{1b}[0m", "a[0m", vec![]),
        ] {
            assert_eq!(render(input), (plain.into(), entities.into_iter().map(String::from).collect()), "{input}");
        }
    }

    #[test]
    fn plain_text_stays_literal() {
        for text in ["--help --version", "a || b || c", "2 ** 3 ** 4", "[x](a b)", "**", "``", "```x", "C:\\dir"] {
            assert_eq!(render(text), (text.into(), vec![]));
        }
    }

    #[test]
    fn escaped_text_round_trips() {
        for text in ["*x*", "_a_", "a__b--c||", "[l](u)", "\\`", "MuseMaid-Rust", "日本*", "x\\"] {
            assert_eq!(render(&escape(text)), (text.into(), vec![]));
            assert_eq!(render(&format!("**{}**", escape(text))), (text.into(), vec![format!("bold:{text}")]));
        }
        assert_eq!(escape("MuseMaid-Rust foo_bar"), "MuseMaid-Rust foo_bar");
    }
}
