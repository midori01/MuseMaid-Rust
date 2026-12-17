//! Command parsing: `<prefix><name> [args...]`.
//!
//! Mirrors Python MuseMaid semantics: the message must start with the
//! configured prefix, the first whitespace-delimited token after it is
//! the command name, and `arguments` in Python is the raw remainder.
//! We keep both the raw remainder and a whitespace-split view.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommand {
    /// Prefix that matched (e.g. "-" or ",").
    pub prefix: String,
    /// Command name, lower-cased (Python listener names are lowercase).
    pub name: String,
    /// Raw remainder after the name, trimmed. Python `context.arguments`.
    pub raw_args: String,
    /// `raw_args` split on whitespace.
    pub args: Vec<String>,
}

impl ParsedCommand {
    pub fn arg(&self, idx: usize) -> Option<&str> {
        self.args.get(idx).map(String::as_str)
    }
}

/// Parse `text` against a single prefix. Returns `None` when the text
/// is not a command for this prefix (including a bare prefix).
pub fn parse_command(text: &str, prefix: &str) -> Option<ParsedCommand> {
    if prefix.is_empty() {
        return None;
    }
    let rest = text.strip_prefix(prefix)?;
    // "- dc" / ", sum" are not commands in Python; name must be glued
    // to the prefix.
    if rest.starts_with(char::is_whitespace) {
        return None;
    }
    let mut split = rest.splitn(2, char::is_whitespace);
    let name = split.next()?.trim();
    if name.is_empty() {
        return None;
    }
    let raw_args = split.next().unwrap_or("").trim().to_string();
    let args = raw_args.split_whitespace().map(str::to_string).collect();
    Some(ParsedCommand {
        prefix: prefix.to_string(),
        name: name.to_ascii_lowercase(),
        raw_args,
        args,
    })
}

/// Try several prefixes in order (e.g. accept both "-" and "," during
/// the prefix transition). Longest match wins so multi-char prefixes
/// are not shadowed by their first character.
pub fn parse_any(text: &str, prefixes: &[&str]) -> Option<ParsedCommand> {
    let mut sorted: Vec<&&str> = prefixes.iter().collect();
    sorted.sort_by_key(|p| std::cmp::Reverse(p.len()));
    sorted.iter().find_map(|p| parse_command(text, p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dash_prefix_no_args() {
        let c = parse_command("-dc", "-").unwrap();
        assert_eq!(c.name, "dc");
        assert_eq!(c.raw_args, "");
        assert!(c.args.is_empty());
    }

    #[test]
    fn comma_prefix_with_args() {
        let c = parse_command(",sum 200 ja", ",").unwrap();
        assert_eq!(c.name, "sum");
        assert_eq!(c.raw_args, "200 ja");
        assert_eq!(c.args, vec!["200", "ja"]);
        assert_eq!(c.arg(0), Some("200"));
    }

    #[test]
    fn wrong_prefix_is_not_a_command() {
        assert!(parse_command(",dc", "-").is_none());
        assert!(parse_command("-dc", ",").is_none());
        assert!(parse_command("dc", "-").is_none());
        assert!(parse_command("hello -dc", "-").is_none());
    }

    #[test]
    fn bare_prefix_and_space_after_prefix() {
        assert!(parse_command("-", "-").is_none());
        assert!(parse_command("- dc", "-").is_none());
        assert!(parse_command("", "-").is_none());
    }

    #[test]
    fn name_lowercased_args_preserved() {
        let c = parse_command("-IP Example.COM", "-").unwrap();
        assert_eq!(c.name, "ip");
        assert_eq!(c.args, vec!["Example.COM"]);
    }

    #[test]
    fn extra_whitespace_collapsed_in_args_not_raw() {
        let c = parse_command("-sum   50    en  ", "-").unwrap();
        assert_eq!(c.raw_args, "50    en");
        assert_eq!(c.args, vec!["50", "en"]);
    }

    #[test]
    fn parse_any_accepts_both_prefixes() {
        assert_eq!(parse_any("-dc", &["-", ","]).unwrap().prefix, "-");
        assert_eq!(parse_any(",dc", &["-", ","]).unwrap().prefix, ",");
        assert!(parse_any(".dc", &["-", ","]).is_none());
    }
}
