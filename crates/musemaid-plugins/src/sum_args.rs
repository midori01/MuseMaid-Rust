//! `sum` plugin argument parsing (pure logic only in Phase 1).
//! Port of `_parse_args` in plugins/sum.py:
//! `sum [n] [zh|en|ja]` in any order, default n=100, clamp 1..=1000.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SumLang {
    Zh,
    En,
    Ja,
}

impl SumLang {
    pub fn code(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
            Self::Ja => "ja",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SumArgs {
    pub n: u32,
    pub lang: SumLang,
}

pub const SUM_DEFAULT_N: u32 = 100;
pub const SUM_MAX_N: u32 = 1000;
pub const SUM_USAGE: &str = "用法: ,sum [n] [zh|en|ja]（默认 100，上限 1000）";

/// Returns `None` on invalid input (unknown token, duplicate count,
/// duplicate language) — caller edits the message to [`SUM_USAGE`].
pub fn parse_sum_args(raw: &str) -> Option<SumArgs> {
    let mut n = SUM_DEFAULT_N;
    let mut lang = SumLang::Zh;
    let mut seen_n = false;
    let mut seen_lang = false;
    for tok in raw.split_whitespace() {
        match tok.to_ascii_lowercase().as_str() {
            "zh" | "en" | "ja" => {
                if seen_lang {
                    return None;
                }
                lang = match tok.to_ascii_lowercase().as_str() {
                    "en" => SumLang::En,
                    "ja" => SumLang::Ja,
                    _ => SumLang::Zh,
                };
                seen_lang = true;
            }
            _ if !tok.is_empty() && tok.bytes().all(|b| b.is_ascii_digit()) => {
                if seen_n {
                    return None;
                }
                // Absurdly long digit strings clamp instead of erroring,
                // matching Python int() + clamp behaviour.
                n = tok.parse::<u64>().unwrap_or(u64::MAX).min(u32::MAX as u64) as u32;
                seen_n = true;
            }
            _ => return None,
        }
    }
    Some(SumArgs {
        n: n.clamp(1, SUM_MAX_N),
        lang,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults() {
        assert_eq!(parse_sum_args(""), Some(SumArgs { n: 100, lang: SumLang::Zh }));
    }

    #[test]
    fn count_and_lang_any_order() {
        assert_eq!(parse_sum_args("200 ja"), Some(SumArgs { n: 200, lang: SumLang::Ja }));
        assert_eq!(parse_sum_args("en 50"), Some(SumArgs { n: 50, lang: SumLang::En }));
        assert_eq!(parse_sum_args("JA"), Some(SumArgs { n: 100, lang: SumLang::Ja }));
    }

    #[test]
    fn clamping() {
        assert_eq!(parse_sum_args("0").unwrap().n, 1);
        assert_eq!(parse_sum_args("5000").unwrap().n, 1000);
        assert_eq!(parse_sum_args("99999999999999999999").unwrap().n, 1000);
    }

    #[test]
    fn invalid_inputs() {
        assert_eq!(parse_sum_args("abc"), None);
        assert_eq!(parse_sum_args("10 20"), None);
        assert_eq!(parse_sum_args("zh en"), None);
        assert_eq!(parse_sum_args("-5"), None);
        assert_eq!(parse_sum_args("1.5"), None);
    }
}
