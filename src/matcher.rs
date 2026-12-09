use anyhow::{Context, Result, bail};
use memchr::{memchr, memchr2, memmem};
use regex::bytes::{Regex, RegexBuilder};

use crate::harness::Harness;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseMode {
    Smart,
    Ignore,
    Sensitive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedQuery {
    pub terms: Vec<String>,
    pub harnesses: Vec<Harness>,
    pub cwd_substrings: Vec<String>,
}

/// Formats CLI positional terms into a live-query string that round-trips cleanly
/// through `parse_live_query` without triggering filter prefixes or quote merging.
pub fn format_query_terms(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| {
            let needs_quotes = term.is_empty()
                || term
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
                || has_filter_prefix(term);
            if needs_quotes {
                let escaped = term.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                term.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parses a live TUI query string supporting quoted phrases (`"foo bar"` / `'foo bar'`)
/// and unquoted inline filters `h:<harness>` / `harness:<harness>` / `cwd:<subpath>` / `dir:<subpath>`.
pub fn parse_live_query(input: &str) -> ParsedQuery {
    let tokens = tokenize_query_lenient(input);
    let mut terms = Vec::new();
    let mut harnesses = Vec::new();
    let mut cwd_substrings = Vec::new();

    for (token, was_quoted) in tokens {
        if !was_quoted {
            if let Some(rest) = token
                .strip_prefix("h:")
                .or_else(|| token.strip_prefix("harness:"))
                && let Ok(h) = rest.parse::<Harness>()
            {
                if !harnesses.contains(&h) {
                    harnesses.push(h);
                }
                continue;
            }
            if let Some(rest) = token
                .strip_prefix("cwd:")
                .or_else(|| token.strip_prefix("dir:"))
                && !rest.is_empty()
            {
                cwd_substrings.push(rest.to_owned());
                continue;
            }
        }
        if !token.is_empty() {
            terms.push(token);
        }
    }

    ParsedQuery {
        terms,
        harnesses,
        cwd_substrings,
    }
}

fn has_filter_prefix(token: &str) -> bool {
    token.starts_with("h:")
        || token.starts_with("harness:")
        || token.starts_with("cwd:")
        || token.starts_with("dir:")
}

fn tokenize_query_lenient(input: &str) -> Vec<(String, bool)> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut was_quoted = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    if let Some(&next) = chars.peek()
                        && (next == '"' || next == '\\')
                    {
                        current.push(chars.next().unwrap_or(next));
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    was_quoted = true;
                }
                c if c.is_whitespace() => {
                    if !current.is_empty() {
                        tokens.push((std::mem::take(&mut current), was_quoted));
                        was_quoted = false;
                    }
                }
                c => current.push(c),
            },
        }
    }

    if !current.is_empty() {
        tokens.push((current, was_quoted));
    }
    tokens
}

pub struct CompiledQuery {
    /// Terms ordered most-selective first so AND short-circuits as early as possible.
    pub matchers: Vec<TermMatcher>,
}

impl CompiledQuery {
    pub fn compile(terms: &[String], case_mode: CaseMode, use_regex: bool) -> Result<Self> {
        let mut indexed: Vec<(usize, usize, TermMatcher)> = terms
            .iter()
            .filter(|t| !t.is_empty())
            .enumerate()
            .map(|(idx, term)| {
                let (matcher, score) = TermMatcher::compile_with_score(term, case_mode, use_regex)?;
                Ok((idx, score, matcher))
            })
            .collect::<Result<Vec<_>>>()?;

        // Check longest / rarest terms first to minimize full-file scans across multi-term AND.
        indexed.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        Ok(Self {
            matchers: indexed.into_iter().map(|(_, _, m)| m).collect(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.matchers.is_empty()
    }
}

pub struct TermMatcher {
    term: String,
    kind: MatcherKind,
}

enum MatcherKind {
    LiteralSensitive(memmem::Finder<'static>),
    LiteralAsciiIgnoreCase(AsciiCaseInsensitiveFinder),
    Regex(Regex),
}

impl TermMatcher {
    pub fn compile(term: &str, case_mode: CaseMode, use_regex: bool) -> Result<Self> {
        let (matcher, _) = Self::compile_with_score(term, case_mode, use_regex)?;
        Ok(matcher)
    }

    fn compile_with_score(
        term: &str,
        case_mode: CaseMode,
        use_regex: bool,
    ) -> Result<(Self, usize)> {
        if term.is_empty() {
            bail!("search term cannot be empty");
        }

        let case_insensitive = match case_mode {
            CaseMode::Ignore => true,
            CaseMode::Sensitive => false,
            CaseMode::Smart => !term.chars().any(char::is_uppercase),
        };

        if use_regex {
            let re = RegexBuilder::new(term)
                .case_insensitive(case_insensitive)
                .build()
                .with_context(|| format!("invalid regex pattern: {term}"))?;
            return Ok((
                Self {
                    term: term.to_owned(),
                    kind: MatcherKind::Regex(re),
                },
                term.len(),
            ));
        }

        let score = term.len() * 2 + rarest_byte_weight(term.as_bytes());
        if !case_insensitive {
            let finder = memmem::Finder::new(term.as_bytes()).into_owned();
            return Ok((
                Self {
                    term: term.to_owned(),
                    kind: MatcherKind::LiteralSensitive(finder),
                },
                score,
            ));
        }

        if term.is_ascii() {
            let finder = AsciiCaseInsensitiveFinder::new(term.as_bytes());
            return Ok((
                Self {
                    term: term.to_owned(),
                    kind: MatcherKind::LiteralAsciiIgnoreCase(finder),
                },
                score,
            ));
        }

        let escaped = regex::escape(term);
        let re = RegexBuilder::new(&escaped)
            .case_insensitive(true)
            .build()
            .with_context(|| format!("failed to compile unicode pattern: {term}"))?;
        Ok((
            Self {
                term: term.to_owned(),
                kind: MatcherKind::Regex(re),
            },
            term.len(),
        ))
    }

    pub fn term(&self) -> &str {
        &self.term
    }

    #[inline]
    pub fn find(&self, haystack: &[u8]) -> Option<(usize, usize)> {
        match &self.kind {
            MatcherKind::LiteralSensitive(finder) => {
                let start = finder.find(haystack)?;
                Some((start, start + finder.needle().len()))
            }
            MatcherKind::LiteralAsciiIgnoreCase(finder) => finder.find(haystack),
            MatcherKind::Regex(re) => re.find(haystack).map(|m| (m.start(), m.end())),
        }
    }

    /// Finds all non-overlapping non-empty match byte spans inside a text slice (for TUI highlights).
    pub fn find_all_in_str(&self, text: &str) -> Vec<(usize, usize)> {
        let bytes = text.as_bytes();
        if let MatcherKind::Regex(re) = &self.kind {
            return re
                .find_iter(bytes)
                .filter(|m| m.start() < m.end())
                .map(|m| (m.start(), m.end()))
                .collect();
        }

        let mut out = Vec::new();
        let mut offset = 0;
        while offset < bytes.len() {
            let Some((rel_start, rel_end)) = self.find(&bytes[offset..]) else {
                break;
            };
            let start = offset + rel_start;
            let end = offset + rel_end;
            out.push((start, end));
            offset = end.max(start + 1);
        }
        out
    }
}

/// Fast SIMD-prefiltered ASCII case-insensitive substring matcher.
/// Anchors on the rarest byte in the needle (using a JSON+English byte frequency table)
/// and scans via `memchr` / `memchr2`, verifying candidates with `eq_ignore_ascii_case`.
struct AsciiCaseInsensitiveFinder {
    needle_lower: Vec<u8>,
    anchor_pos: usize,
    anchor_lower: u8,
    anchor_upper: Option<u8>,
}

impl AsciiCaseInsensitiveFinder {
    fn new(needle: &[u8]) -> Self {
        let needle_lower: Vec<u8> = needle.iter().map(u8::to_ascii_lowercase).collect();
        let (anchor_pos, &anchor_lower) = needle_lower
            .iter()
            .enumerate()
            .max_by_key(|&(_, &b)| byte_rarity(b))
            .expect("TermMatcher::compile rejects empty terms");
        let anchor_upper = if anchor_lower.is_ascii_lowercase() {
            Some(anchor_lower.to_ascii_uppercase())
        } else {
            None
        };

        Self {
            needle_lower,
            anchor_pos,
            anchor_lower,
            anchor_upper,
        }
    }

    #[inline]
    fn find(&self, haystack: &[u8]) -> Option<(usize, usize)> {
        let len = self.needle_lower.len();
        if len == 0 || haystack.len() < len {
            return None;
        }
        if len == 1 {
            let pos = match self.anchor_upper {
                Some(upper) => memchr2(self.anchor_lower, upper, haystack)?,
                None => memchr(self.anchor_lower, haystack)?,
            };
            return Some((pos, pos + 1));
        }

        let anchor_pos = self.anchor_pos;
        let tail_len = len - anchor_pos;
        let mut search_from = anchor_pos;
        let search_limit = haystack.len() - tail_len + 1;

        while search_from < search_limit {
            let slice = &haystack[search_from..search_limit];
            let rel = match self.anchor_upper {
                Some(upper) => memchr2(self.anchor_lower, upper, slice)?,
                None => memchr(self.anchor_lower, slice)?,
            };
            let hit = search_from + rel;
            let start = hit - anchor_pos;
            let end = start + len;
            if haystack[start..end].eq_ignore_ascii_case(&self.needle_lower) {
                return Some((start, end));
            }
            search_from = hit + 1;
        }
        None
    }
}

/// Higher weight = rarer byte in English + JSON transcripts (better SIMD anchor).
#[inline]
fn byte_rarity(b: u8) -> usize {
    match b.to_ascii_lowercase() {
        b' ' | b'"' | b',' | b':' | b'{' | b'}' | b'\\' | b'\n' => 1,
        b'e' | b't' | b'a' | b'o' | b'i' | b'n' | b's' | b'r' => 5,
        b'h' | b'l' | b'd' | b'c' | b'u' | b'm' | b'p' | b'f' => 12,
        b'g' | b'y' | b'w' | b'b' | b'v' | b'k' => 24,
        b'j' | b'x' | b'q' | b'z' => 45,
        b'0'..=b'9' => 20,
        b'/' | b'-' | b'_' | b'.' => 16,
        _ => 55,
    }
}

fn rarest_byte_weight(bytes: &[u8]) -> usize {
    bytes.iter().map(|&b| byte_rarity(b)).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_query_with_quotes_and_filters() {
        let q = parse_live_query(r#"h:claude "s3 per thread" cwd:MyRepo "h:codex" clickhouse"#);
        assert_eq!(q.harnesses, vec![Harness::Claude]);
        assert_eq!(q.cwd_substrings, vec!["MyRepo"]);
        assert_eq!(q.terms, vec!["s3 per thread", "h:codex", "clickhouse"]);
    }

    #[test]
    fn format_and_parse_round_trip_special_cli_terms() {
        let original = vec![
            "don't".to_owned(),
            r#"a"b"#.to_owned(),
            r#"a\" b"#.to_owned(),
            r"c:\path".to_owned(),
            "h:claude".to_owned(),
            "cwd:repo".to_owned(),
            "plain".to_owned(),
        ];
        let formatted = format_query_terms(&original);
        let parsed = parse_live_query(&formatted);
        assert_eq!(parsed.terms, original);
        assert!(parsed.harnesses.is_empty());
        assert!(parsed.cwd_substrings.is_empty());
    }

    #[test]
    fn smart_case_and_ascii_ignore_case_matching() {
        let lower = TermMatcher::compile("polymarket", CaseMode::Smart, false).unwrap();
        assert_eq!(lower.find(b"hello PolyMarket world"), Some((6, 16)));
        assert_eq!(lower.find(b"hello world"), None);

        let upper = TermMatcher::compile("PolyMarket", CaseMode::Smart, false).unwrap();
        assert_eq!(upper.find(b"hello polymarket world"), None);
        assert_eq!(upper.find(b"hello PolyMarket world"), Some((6, 16)));
    }

    #[test]
    fn rejects_empty_term_and_preserves_regex_anchors() {
        assert!(TermMatcher::compile("", CaseMode::Smart, false).is_err());

        let anchored = TermMatcher::compile("^foo", CaseMode::Smart, true).unwrap();
        assert_eq!(anchored.find_all_in_str("foo foo"), vec![(0, 3)]);

        let boundary = TermMatcher::compile(r"\bfoo", CaseMode::Smart, true).unwrap();
        assert_eq!(boundary.find_all_in_str("barfoo foo"), vec![(7, 10)]);

        let zero_len = TermMatcher::compile("a*", CaseMode::Smart, true).unwrap();
        assert_eq!(zero_len.find_all_in_str("éaa…a"), vec![(2, 4), (7, 8)]);
    }

    #[test]
    fn rarest_anchor_handles_boundaries_and_short_needles() {
        let m1 = TermMatcher::compile("z", CaseMode::Ignore, false).unwrap();
        assert_eq!(m1.find(b"abZcd"), Some((2, 3)));

        let m2 = TermMatcher::compile("foo_bar", CaseMode::Ignore, false).unwrap();
        assert_eq!(m2.find(b"FOO_BAR"), Some((0, 7)));
        assert_eq!(m2.find(b"xxfoo_ba"), None);
        assert_eq!(m2.find(b"xxFoo_Bar"), Some((2, 9)));
    }

    #[test]
    fn orders_most_selective_terms_first() {
        let compiled = CompiledQuery::compile(
            &["the".into(), "clickhouse_backfill".into()],
            CaseMode::Smart,
            false,
        )
        .unwrap();
        assert_eq!(compiled.matchers[0].term(), "clickhouse_backfill");
    }
}
