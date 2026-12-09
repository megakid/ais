use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use chrono::{DateTime, Local};
use serde::Serialize;
use serde_json::Value;

use crate::discovery::SessionTarget;
use crate::harness::Harness;

const MAX_TITLE_CHARS: usize = 120;
const CLAUDE_TAIL_BYTES: u64 = 24 * 1024;
const SNIPPET_BEFORE: usize = 140;
const SNIPPET_AFTER: usize = 220;
const SNIPPET_MAX_MATCH_LEN: usize = 256;

#[derive(Debug, Clone, Serialize)]
pub struct SessionMetadata {
    pub cwd: PathBuf,
    pub title: String,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MatchSnippet {
    pub term: String,
    pub text: String,
    pub is_subagent: bool,
    pub file_path: PathBuf,
}

pub fn load_metadata(target: &SessionTarget) -> SessionMetadata {
    match target.harness {
        Harness::Claude => load_claude_metadata(target),
        Harness::Codex => load_codex_metadata(target),
        Harness::Grok => load_grok_metadata(target),
        Harness::Antigravity => load_antigravity_metadata(target),
    }
}

/// Seeks directly to a recorded byte hit inside a JSONL transcript and extracts
/// a clean, human-readable window centered around the match.
pub fn extract_snippet_at(
    path: &Path,
    byte_offset: usize,
    match_len: usize,
    term: &str,
    is_subagent: bool,
) -> Option<MatchSnippet> {
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len() as usize;
    extract_snippet_from_file(
        &mut file,
        file_len,
        path,
        byte_offset,
        match_len,
        term,
        is_subagent,
    )
}

pub(crate) fn extract_snippet_from_file(
    file: &mut File,
    file_len: usize,
    path: &Path,
    byte_offset: usize,
    match_len: usize,
    term: &str,
    is_subagent: bool,
) -> Option<MatchSnippet> {
    if file_len == 0 || byte_offset >= file_len {
        return None;
    }

    let capped_len = match_len.min(SNIPPET_MAX_MATCH_LEN);
    let read_start = byte_offset.saturating_sub(SNIPPET_BEFORE);
    let read_end = byte_offset
        .saturating_add(capped_len)
        .saturating_add(SNIPPET_AFTER)
        .min(file_len);
    let read_len = read_end.saturating_sub(read_start);

    file.seek(SeekFrom::Start(read_start as u64)).ok()?;
    let mut buf = Vec::with_capacity(read_len);
    file.by_ref()
        .take(read_len as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.is_empty() {
        return None;
    }

    let rel_hit = byte_offset.saturating_sub(read_start).min(buf.len());
    let newline_before = buf[..rel_hit].iter().rposition(|&b| b == b'\n');
    let newline_after = buf[rel_hit..].iter().position(|&b| b == b'\n');

    let mut line_start = newline_before.map_or(0, |i| i + 1);
    let mut line_end = newline_after.map_or(buf.len(), |i| rel_hit + i);

    let truncated_left = newline_before.is_none() && read_start > 0;
    let truncated_right = newline_after.is_none() && read_start + line_end < file_len;

    // Trim partial UTF-8 bytes at window edges so `from_utf8_lossy` doesn't inject `\u{FFFD}`.
    if truncated_left {
        while line_start < line_end && (buf[line_start] & 0b1100_0000) == 0b1000_0000 {
            line_start += 1;
        }
    }
    if truncated_right {
        line_end = trim_incomplete_utf8_tail(&buf[line_start..line_end]) + line_start;
    }

    let slice = String::from_utf8_lossy(&buf[line_start..line_end]);
    let unescaped = unescape_json_fragment(&slice);
    let cleaned = collapse_whitespace(&unescaped);

    let prefix = if truncated_left { "…" } else { "" };
    let suffix = if truncated_right { "…" } else { "" };

    Some(MatchSnippet {
        term: term.to_owned(),
        text: format!("{prefix}{cleaned}{suffix}"),
        is_subagent,
        file_path: path.to_path_buf(),
    })
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn shorten_path(path: &Path) -> String {
    if let Some(home) = cached_home_dir()
        && let Ok(rel) = path.strip_prefix(home)
    {
        if rel.as_os_str().is_empty() {
            return "~".to_owned();
        }
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

pub fn format_relative_time(time: SystemTime) -> String {
    let elapsed = SystemTime::now()
        .duration_since(time)
        .unwrap_or_default()
        .as_secs();
    if elapsed < 60 {
        format!("{elapsed}s ago")
    } else if elapsed < 3600 {
        format!("{}m ago", elapsed / 60)
    } else if elapsed < 86_400 {
        format!("{}h ago", elapsed / 3600)
    } else if elapsed < 14 * 86_400 {
        format!("{}d ago", elapsed / 86_400)
    } else {
        DateTime::<Local>::from(time).format("%b %d").to_string()
    }
}

pub fn format_absolute_time(time: SystemTime) -> String {
    DateTime::<Local>::from(time)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

fn cached_home_dir() -> Option<&'static Path> {
    static HOME_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOME_DIR.get_or_init(dirs::home_dir).as_deref()
}

fn fallback_home_dir() -> PathBuf {
    cached_home_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Scans up to `max_lines` lines within a hard `max_bytes` read budget (via `Read::take`),
/// returning the underlying `File` and whether EOF was reached before the budget.
fn scan_jsonl_head(
    path: &Path,
    max_lines: usize,
    max_bytes: u64,
    mut visit: impl FnMut(&Value) -> ControlFlow<()>,
) -> Option<(File, bool)> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file.take(max_bytes));
    let mut line = String::new();
    let mut reached_eof = false;

    for _ in 0..max_lines {
        line.clear();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            reached_eof = reader.get_ref().limit() > 0;
            break;
        }
        if let Ok(val) = serde_json::from_str::<Value>(&line)
            && visit(&val).is_break()
        {
            break;
        }
    }

    Some((reader.into_inner().into_inner(), reached_eof))
}

#[derive(Default)]
struct ClaudeTitles {
    custom_title: Option<String>,
    summary: Option<String>,
    last_prompt: Option<String>,
}

impl ClaudeTitles {
    fn record(&mut self, val: &Value) {
        let Some(kind) = val.get("type").and_then(Value::as_str) else {
            return;
        };
        let (field, slot) = match kind {
            "custom-title" => ("customTitle", &mut self.custom_title),
            "summary" => ("summary", &mut self.summary),
            "last-prompt" => ("lastPrompt", &mut self.last_prompt),
            _ => return,
        };
        if let Some(raw) = val.get(field).and_then(Value::as_str) {
            let cleaned = collapse_whitespace(raw.trim());
            if !cleaned.is_empty() {
                *slot = Some(truncate_chars(&cleaned, MAX_TITLE_CHARS));
            }
        }
    }
}

fn load_claude_metadata(target: &SessionTarget) -> SessionMetadata {
    let mut cwd = target.cwd.clone();
    let mut branch = target.branch.clone();
    let mut first_prompt: Option<String> = None;
    let mut titles = ClaudeTitles::default();

    let scan_result = scan_jsonl_head(&target.primary_path, 80, 256 * 1024, |val| {
        if cwd.is_none()
            && let Some(c) = val.get("cwd").and_then(Value::as_str)
            && !c.is_empty()
        {
            cwd = Some(PathBuf::from(c));
        }
        if branch.is_none()
            && let Some(b) = val.get("gitBranch").and_then(Value::as_str)
            && !b.is_empty()
        {
            branch = Some(b.to_owned());
        }
        if first_prompt.is_none()
            && val.get("type").and_then(Value::as_str) == Some("user")
            && val.get("isMeta").and_then(Value::as_bool) != Some(true)
            && let Some(msg) = val.get("message")
            && let Some(text) = extract_content_text(msg, true)
        {
            first_prompt = title_candidate(text);
        }
        titles.record(val);

        if cwd.is_some() && branch.is_some() && first_prompt.is_some() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });

    // Only read the tail if the head pass did not already cover the entire file.
    if let Some((mut file, reached_eof)) = scan_result
        && !reached_eof
    {
        read_claude_tail_titles(&mut file, &mut titles);
    }

    let title = titles
        .custom_title
        .or(titles.summary)
        .or(first_prompt)
        .or(titles.last_prompt)
        .unwrap_or_else(|| "(untitled Claude session)".to_owned());

    let cwd = cwd
        .or_else(|| infer_claude_cwd_from_parent(&target.primary_path))
        .unwrap_or_else(fallback_home_dir);

    SessionMetadata { cwd, title, branch }
}

fn read_claude_tail_titles(file: &mut File, titles: &mut ClaudeTitles) {
    let Ok(meta) = file.metadata() else {
        return;
    };
    let start = meta.len().saturating_sub(CLAUDE_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let mut buf = Vec::with_capacity(CLAUDE_TAIL_BYTES as usize);
    if file.take(CLAUDE_TAIL_BYTES).read_to_end(&mut buf).is_err() {
        return;
    }
    let text = String::from_utf8_lossy(&buf);

    for line in text.lines() {
        if !(line.contains("\"custom-title\"")
            || line.contains("\"summary\"")
            || line.contains("\"last-prompt\""))
        {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            titles.record(&val);
        }
    }
}

fn infer_claude_cwd_from_parent(path: &Path) -> Option<PathBuf> {
    let encoded = path.parent()?.file_name()?.to_str()?;
    let trimmed = encoded.strip_prefix('-')?;
    // Filesystem-guided reconstruction: greedily join hyphenated directory names that exist.
    let parts: Vec<&str> = trimmed.split('-').collect();
    let mut current = PathBuf::from("/");
    let mut i = 0;
    while i < parts.len() {
        let mut matched = None;
        for end in (i + 1..=parts.len()).rev() {
            let candidate = parts[i..end].join("-");
            let next = current.join(&candidate);
            if next.exists() {
                matched = Some((end, next));
                break;
            }
        }
        if let Some((end, next)) = matched {
            current = next;
            i = end;
        } else {
            current.push(parts[i]);
            i += 1;
        }
    }
    Some(current)
}

fn load_codex_metadata(target: &SessionTarget) -> SessionMetadata {
    let cwd = target.cwd.clone().unwrap_or_else(fallback_home_dir);
    let branch = target.branch.clone();
    let mut title = target.title.clone();

    if title.is_none() {
        let _ = scan_jsonl_head(&target.primary_path, 80, 512 * 1024, |val| {
            match val.get("type").and_then(Value::as_str) {
                Some("event_msg") => {
                    if let Some(p) = val.get("payload")
                        && p.get("type").and_then(Value::as_str) == Some("user_message")
                        && let Some(msg) = p.get("message").and_then(Value::as_str)
                        && let Some(candidate) = title_candidate(msg)
                    {
                        title = Some(candidate);
                        return ControlFlow::Break(());
                    }
                }
                Some("response_item") => {
                    if let Some(p) = val.get("payload")
                        && p.get("role").and_then(Value::as_str) == Some("user")
                        && let Some(content) = p.get("content").and_then(Value::as_array)
                    {
                        for block in content {
                            if let Some(text) = block.get("text").and_then(Value::as_str)
                                && let Some(candidate) = title_candidate(text)
                            {
                                title = Some(candidate);
                                return ControlFlow::Break(());
                            }
                        }
                    }
                }
                _ => {}
            }
            ControlFlow::Continue(())
        });
    }

    SessionMetadata {
        cwd,
        title: title.unwrap_or_else(|| "(untitled Codex session)".to_owned()),
        branch,
    }
}

fn load_grok_metadata(target: &SessionTarget) -> SessionMetadata {
    let cwd = target.cwd.clone().unwrap_or_else(fallback_home_dir);
    let mut title = target.title.clone();

    if title.is_none() {
        let _ = scan_jsonl_head(&target.primary_path, 40, 128 * 1024, |val| {
            if val.get("type").and_then(Value::as_str) == Some("user")
                && val.get("synthetic_reason").is_none_or(Value::is_null)
                && let Some(text) = extract_content_text(val, false)
                && let Some(candidate) = title_candidate(extract_tag_body(text, "user_query"))
            {
                title = Some(candidate);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
    }

    SessionMetadata {
        cwd,
        title: title.unwrap_or_else(|| "(untitled Grok session)".to_owned()),
        branch: None,
    }
}

fn load_antigravity_metadata(target: &SessionTarget) -> SessionMetadata {
    let cwd = target.cwd.clone().unwrap_or_else(fallback_home_dir);
    let mut title = target.title.clone();

    if title.is_none() {
        let _ = scan_jsonl_head(&target.primary_path, 30, 128 * 1024, |val| {
            if val.get("type").and_then(Value::as_str) == Some("USER_INPUT")
                && let Some(content) = val.get("content").and_then(Value::as_str)
                && let Some(candidate) = title_candidate(extract_tag_body(content, "USER_REQUEST"))
            {
                title = Some(candidate);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
    }

    SessionMetadata {
        cwd,
        title: title.unwrap_or_else(|| "(untitled Antigravity session)".to_owned()),
        branch: None,
    }
}

fn extract_content_text(container: &Value, require_text_type: bool) -> Option<&str> {
    let content = container.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s);
    }
    for item in content.as_array()? {
        if require_text_type && item.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            return Some(text);
        }
    }
    None
}

fn title_candidate(raw: &str) -> Option<String> {
    let cleaned = collapse_whitespace(raw.trim());
    if is_good_title_candidate(&cleaned) {
        Some(truncate_chars(&cleaned, MAX_TITLE_CHARS))
    } else {
        None
    }
}

fn is_good_title_candidate(cleaned: &str) -> bool {
    if cleaned.is_empty() {
        return false;
    }
    // Harnesses inject internal context/instruction messages with `role/type = user`; skip them for titles.
    const SKIP_PREFIXES: &[&str] = &[
        "<local-command-caveat>",
        "<command-name>",
        "<system-reminder>",
        "<environment_context>",
        "<permissions instructions>",
        "<user_info>",
        "# AGENTS.md instructions",
    ];
    !SKIP_PREFIXES.iter().any(|p| cleaned.starts_with(p))
}

fn extract_tag_body<'a>(raw: &'a str, tag: &str) -> &'a str {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    if let Some(start) = raw.find(&open) {
        let after = &raw[start + open.len()..];
        if let Some(end) = after.find(&close) {
            return &after[..end];
        }
        return after;
    }
    raw
}

fn trim_incomplete_utf8_tail(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    // Walk back up to 3 continuation bytes to inspect the final leading byte.
    let mut start = len - 1;
    let mut cont = 0;
    while start > 0 && cont < 3 && (bytes[start] & 0b1100_0000) == 0b1000_0000 {
        start -= 1;
        cont += 1;
    }
    let lead = bytes[start];
    let expected = if lead < 0x80 {
        1
    } else if (lead & 0b1110_0000) == 0b1100_0000 {
        2
    } else if (lead & 0b1111_0000) == 0b1110_0000 {
        3
    } else if (lead & 0b1111_1000) == 0b1111_0000 {
        4
    } else {
        return start;
    };
    if len - start < expected { start } else { len }
}

fn unescape_json_fragment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') | Some('r') | Some('t') => out.push(' '),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => {}
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescapes_and_extracts_snippet_without_false_ellipsis() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("t.jsonl");
        let content = "{\"line\":1}\n{\"type\":\"user\",\"content\":\"line1\\nwe need clickhouse backfill now\\nline3\"}\n{\"line\":3}\n";
        std::fs::write(&file, content).unwrap();
        let offset = content.find("clickhouse").unwrap();
        let snip =
            extract_snippet_at(&file, offset, "clickhouse".len(), "clickhouse", false).unwrap();
        assert!(snip.text.contains("we need clickhouse backfill now"));
        assert!(!snip.text.contains("\\n"));
        assert!(!snip.text.starts_with('…'));
        assert!(!snip.text.ends_with('…'));
    }

    #[test]
    fn snippet_trims_split_utf8_boundaries_and_caps_huge_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("utf8.jsonl");
        let pad = "—".repeat(250); // 750 bytes of 3-byte UTF-8 (> SNIPPET_BEFORE and > MAX_MATCH + AFTER)
        let content = format!("{pad}clickhouse{pad}");
        std::fs::write(&file, &content).unwrap();
        let offset = content.find("clickhouse").unwrap();
        let snip = extract_snippet_at(&file, offset, 100_000, "clickhouse", false).unwrap();
        assert!(!snip.text.contains('\u{FFFD}'));
        assert!(snip.text.starts_with('…'));
        assert!(snip.text.ends_with('…'));
        assert!(snip.text.len() < 1024);
    }

    #[test]
    fn extracts_user_request_tag_body() {
        assert_eq!(
            extract_tag_body(
                "<USER_REQUEST>\nHello world\n</USER_REQUEST>",
                "USER_REQUEST"
            )
            .trim(),
            "Hello world"
        );
    }

    #[test]
    fn truncates_chars_safely_including_zero_width() {
        assert_eq!(truncate_chars("hello", 0), "");
        assert_eq!(truncate_chars("hello", 5), "hello");
        assert_eq!(truncate_chars("héllo world", 5), "héll…");
    }

    #[test]
    fn head_scan_respects_hard_byte_budget_on_giant_single_line() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("huge.jsonl");
        let huge = format!(
            r#"{{"type":"attachment","blob":"{}"}}"#,
            "A".repeat(1_000_000)
        );
        std::fs::write(&file, huge).unwrap();
        let target = SessionTarget::new(
            Harness::Claude,
            "s1".into(),
            file,
            1_000_030,
            SystemTime::now(),
        );
        let meta = load_metadata(&target);
        assert_eq!(meta.title, "(untitled Claude session)");
    }
}
