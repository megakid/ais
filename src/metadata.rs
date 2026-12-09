use std::collections::VecDeque;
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
const METADATA_TAIL_BYTES: u64 = 48 * 1024;
const PREVIEW_HEAD_BYTES: u64 = 256 * 1024;
const PREVIEW_TAIL_BYTES: u64 = 192 * 1024;
const PREVIEW_INITIAL_CHARS: usize = 480;
const PREVIEW_TURN_CHARS: usize = 360;
const PREVIEW_MAX_TURNS: usize = 6;
const SNIPPET_BEFORE: usize = 140;
const SNIPPET_AFTER: usize = 220;
const SNIPPET_MAX_MATCH_LEN: usize = 256;

#[derive(Debug, Clone, Serialize)]
pub struct SessionMetadata {
    pub cwd: PathBuf,
    pub title: String,
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationTurn {
    pub role: TurnRole,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct SessionPreview {
    pub initial_prompt: Option<String>,
    pub recent_turns: Vec<ConversationTurn>,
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

/// Lazily loads expanded conversation context (full initial prompt + recent user/assistant turns)
/// for the currently highlighted session in the TUI.
pub fn load_preview(harness: Harness, primary_path: &Path) -> SessionPreview {
    let mut initial_prompt: Option<String> = None;
    let mut head_turns: VecDeque<ConversationTurn> = VecDeque::with_capacity(PREVIEW_MAX_TURNS);

    let scan = scan_jsonl_head(primary_path, 120, PREVIEW_HEAD_BYTES, |val| {
        if let Some(turn) = parse_turn(harness, val) {
            if initial_prompt.is_none() && turn.role == TurnRole::User {
                initial_prompt = Some(truncate_chars(&turn.text, PREVIEW_INITIAL_CHARS));
            }
            push_recent_turn(&mut head_turns, turn);
        }
        ControlFlow::Continue(())
    });

    let Some((mut file, reached_eof)) = scan else {
        return SessionPreview::default();
    };

    let mut recent_turns: Vec<ConversationTurn> = if reached_eof {
        head_turns.into_iter().collect()
    } else {
        let tail_turns = read_tail_turns(&mut file, harness, PREVIEW_TAIL_BYTES, PREVIEW_MAX_TURNS);
        if tail_turns.is_empty() {
            head_turns.into_iter().collect()
        } else {
            tail_turns
        }
    };

    // Avoid repeating the exact same text in both "Initial Prompt" and "Recent Conversation".
    if let Some(init) = &initial_prompt
        && let Some(first) = recent_turns.first()
        && first.role == TurnRole::User
        && same_text_prefix(init, &first.text)
    {
        recent_turns.remove(0);
    }

    SessionPreview {
        initial_prompt,
        recent_turns,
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

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2}G", b / GB)
    } else if b >= 10.0 * MB {
        format!("{:.0}M", b / MB)
    } else if b >= MB {
        format!("{:.1}M", b / MB)
    } else if b >= KB {
        format!("{:.0}K", b / KB)
    } else {
        format!("{bytes}B")
    }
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

fn read_tail_text(file: &mut File, max_bytes: u64) -> Option<String> {
    let meta = file.metadata().ok()?;
    let start = meta.len().saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity(max_bytes.min(meta.len()) as usize);
    file.by_ref().take(max_bytes).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn read_tail_turns(
    file: &mut File,
    harness: Harness,
    max_bytes: u64,
    max_turns: usize,
) -> Vec<ConversationTurn> {
    let Some(text) = read_tail_text(file, max_bytes) else {
        return Vec::new();
    };
    let mut turns: VecDeque<ConversationTurn> = VecDeque::with_capacity(max_turns);
    for line in text.lines() {
        if !line_might_be_turn(harness, line) {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(line)
            && let Some(turn) = parse_turn(harness, &val)
        {
            push_recent_turn(&mut turns, turn);
        }
    }
    turns.into_iter().collect()
}

fn push_recent_turn(turns: &mut VecDeque<ConversationTurn>, mut turn: ConversationTurn) {
    turn.text = truncate_chars(&turn.text, PREVIEW_TURN_CHARS);
    if turns
        .back()
        .is_some_and(|prev| prev.role == turn.role && prev.text == turn.text)
    {
        return;
    }
    if turns.len() == turns.capacity() {
        turns.pop_front();
    }
    turns.push_back(turn);
}

/// Fast byte-level pre-check so tail parsing skips tool results, snapshots, and telemetry lines.
fn line_might_be_turn(harness: Harness, line: &str) -> bool {
    match harness {
        Harness::Claude => line.contains("\"user\"") || line.contains("\"assistant\""),
        Harness::Codex => {
            line.contains("\"user_message\"")
                || line.contains("\"agent_message\"")
                || line.contains("\"response_item\"")
        }
        Harness::Grok => line.contains("\"user\"") || line.contains("\"assistant\""),
        Harness::Antigravity => {
            line.contains("\"USER_INPUT\"") || line.contains("\"PLANNER_RESPONSE\"")
        }
    }
}

fn parse_turn(harness: Harness, val: &Value) -> Option<ConversationTurn> {
    match harness {
        Harness::Claude => parse_claude_turn(val),
        Harness::Codex => parse_codex_turn(val),
        Harness::Grok => parse_grok_turn(val),
        Harness::Antigravity => parse_antigravity_turn(val),
    }
}

fn parse_claude_turn(val: &Value) -> Option<ConversationTurn> {
    let kind = val.get("type").and_then(Value::as_str)?;
    if kind == "user" && val.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let role = match kind {
        "user" => TurnRole::User,
        "assistant" => TurnRole::Assistant,
        _ => return None,
    };
    let msg = val.get("message")?;
    let raw = extract_joined_content_text(msg, true)?;
    let cleaned = collapse_whitespace(raw.trim());
    if role == TurnRole::User && !is_good_title_candidate(&cleaned) {
        return None;
    }
    if cleaned.is_empty() {
        return None;
    }
    Some(ConversationTurn {
        role,
        text: cleaned,
    })
}

fn parse_codex_turn(val: &Value) -> Option<ConversationTurn> {
    match val.get("type").and_then(Value::as_str)? {
        "event_msg" => {
            let p = val.get("payload")?;
            let role = match p.get("type").and_then(Value::as_str)? {
                "user_message" => TurnRole::User,
                "agent_message" => TurnRole::Assistant,
                _ => return None,
            };
            let raw = p.get("message").and_then(Value::as_str)?;
            let cleaned = collapse_whitespace(raw.trim());
            if cleaned.is_empty() || (role == TurnRole::User && !is_good_title_candidate(&cleaned))
            {
                return None;
            }
            Some(ConversationTurn {
                role,
                text: cleaned,
            })
        }
        "response_item" => {
            let p = val.get("payload")?;
            let role = match p.get("role").and_then(Value::as_str)? {
                "user" => TurnRole::User,
                "assistant" => TurnRole::Assistant,
                _ => return None,
            };
            let raw = extract_joined_content_text(p, false)?;
            let cleaned = collapse_whitespace(raw.trim());
            if cleaned.is_empty() || (role == TurnRole::User && !is_good_title_candidate(&cleaned))
            {
                return None;
            }
            Some(ConversationTurn {
                role,
                text: cleaned,
            })
        }
        _ => None,
    }
}

fn parse_grok_turn(val: &Value) -> Option<ConversationTurn> {
    let kind = val.get("type").and_then(Value::as_str)?;
    if kind == "user" && !val.get("synthetic_reason").is_none_or(Value::is_null) {
        return None;
    }
    let role = match kind {
        "user" => TurnRole::User,
        "assistant" => TurnRole::Assistant,
        _ => return None,
    };
    let raw = extract_joined_content_text(val, false)?;
    let body = if role == TurnRole::User {
        extract_tag_body(&raw, "user_query")
    } else {
        raw.as_str()
    };
    let cleaned = collapse_whitespace(body.trim());
    if cleaned.is_empty() || (role == TurnRole::User && !is_good_title_candidate(&cleaned)) {
        return None;
    }
    Some(ConversationTurn {
        role,
        text: cleaned,
    })
}

fn parse_antigravity_turn(val: &Value) -> Option<ConversationTurn> {
    match val.get("type").and_then(Value::as_str)? {
        "USER_INPUT" => {
            let raw = val.get("content").and_then(Value::as_str)?;
            let cleaned = collapse_whitespace(extract_tag_body(raw, "USER_REQUEST").trim());
            if cleaned.is_empty() || !is_good_title_candidate(&cleaned) {
                return None;
            }
            Some(ConversationTurn {
                role: TurnRole::User,
                text: cleaned,
            })
        }
        "PLANNER_RESPONSE" => {
            let raw = val
                .get("response")
                .or_else(|| val.get("content"))
                .and_then(Value::as_str)?;
            let cleaned = collapse_whitespace(raw.trim());
            if cleaned.is_empty() {
                return None;
            }
            Some(ConversationTurn {
                role: TurnRole::Assistant,
                text: cleaned,
            })
        }
        _ => None,
    }
}

fn format_turn_activity(turn: &ConversationTurn) -> String {
    let prefix = match turn.role {
        TurnRole::User => "you: ",
        TurnRole::Assistant => "ai: ",
    };
    let body = truncate_chars(&turn.text, MAX_TITLE_CHARS.saturating_sub(prefix.len()));
    format!("{prefix}{body}")
}

fn distinct_last_activity(title: &str, candidate: Option<String>) -> Option<String> {
    let text = candidate?;
    let stripped = text
        .strip_prefix("you: ")
        .or_else(|| text.strip_prefix("ai: "))
        .unwrap_or(&text);
    if same_text_prefix(title, stripped) {
        None
    } else {
        Some(text)
    }
}

fn same_text_prefix(a: &str, b: &str) -> bool {
    let a = a.trim().trim_end_matches('…');
    let b = b.trim().trim_end_matches('…');
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let min_len = a.len().min(b.len()).min(64);
    if min_len == 0 {
        return false;
    }
    let a_prefix: String = a.chars().take(48).collect();
    let b_prefix: String = b.chars().take(48).collect();
    a_prefix == b_prefix
}

#[derive(Default)]
struct ClaudeTitles {
    custom_title: Option<String>,
    summary: Option<String>,
    last_prompt: Option<String>,
    last_turn: Option<ConversationTurn>,
}

impl ClaudeTitles {
    fn record(&mut self, val: &Value) {
        if let Some(turn) = parse_claude_turn(val) {
            self.last_turn = Some(turn);
        }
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

    let scan_result = scan_jsonl_head(&target.primary_path, 80, PREVIEW_HEAD_BYTES, |val| {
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
            && let Some(turn) = parse_claude_turn(val)
            && turn.role == TurnRole::User
        {
            first_prompt = Some(truncate_chars(&turn.text, MAX_TITLE_CHARS));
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
        read_claude_tail(&mut file, &mut titles);
    }

    let title = titles
        .custom_title
        .or(titles.summary)
        .or(first_prompt)
        .or_else(|| titles.last_prompt.clone())
        .unwrap_or_else(|| "(untitled Claude session)".to_owned());

    let last_candidate = titles
        .last_turn
        .as_ref()
        .map(format_turn_activity)
        .or_else(|| {
            titles
                .last_prompt
                .map(|p| format!("you: {}", truncate_chars(&p, MAX_TITLE_CHARS - 5)))
        });
    let last_activity = distinct_last_activity(&title, last_candidate);

    let cwd = cwd
        .or_else(|| infer_claude_cwd_from_parent(&target.primary_path))
        .unwrap_or_else(fallback_home_dir);

    SessionMetadata {
        cwd,
        title,
        branch,
        last_activity,
    }
}

fn read_claude_tail(file: &mut File, titles: &mut ClaudeTitles) {
    let Some(text) = read_tail_text(file, METADATA_TAIL_BYTES) else {
        return;
    };
    for line in text.lines() {
        if !(line.contains("\"custom-title\"")
            || line.contains("\"summary\"")
            || line.contains("\"last-prompt\"")
            || line_might_be_turn(Harness::Claude, line))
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
    let mut last_turn: Option<ConversationTurn> = None;

    let scan = scan_jsonl_head(&target.primary_path, 80, 512 * 1024, |val| {
        if let Some(turn) = parse_codex_turn(val) {
            if title.is_none() && turn.role == TurnRole::User {
                title = Some(truncate_chars(&turn.text, MAX_TITLE_CHARS));
            }
            last_turn = Some(turn);
            if title.is_some() {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });

    if let Some((mut file, reached_eof)) = scan
        && !reached_eof
        && let Some(tail_turn) = read_tail_turns(&mut file, Harness::Codex, METADATA_TAIL_BYTES, 1)
            .into_iter()
            .last()
    {
        last_turn = Some(tail_turn);
    }

    let title = title.unwrap_or_else(|| "(untitled Codex session)".to_owned());
    let last_activity =
        distinct_last_activity(&title, last_turn.as_ref().map(format_turn_activity));

    SessionMetadata {
        cwd,
        title,
        branch,
        last_activity,
    }
}

fn load_grok_metadata(target: &SessionTarget) -> SessionMetadata {
    let cwd = target.cwd.clone().unwrap_or_else(fallback_home_dir);
    let mut title = target.title.clone();
    let mut last_turn: Option<ConversationTurn> = None;

    let scan = if title.is_none() {
        scan_jsonl_head(&target.primary_path, 40, 128 * 1024, |val| {
            if let Some(turn) = parse_grok_turn(val) {
                if title.is_none() && turn.role == TurnRole::User {
                    title = Some(truncate_chars(&turn.text, MAX_TITLE_CHARS));
                }
                last_turn = Some(turn);
            }
            ControlFlow::Continue(())
        })
    } else {
        File::open(&target.primary_path).ok().map(|f| (f, false))
    };

    if let Some((mut file, reached_eof)) = scan
        && !reached_eof
        && let Some(tail_turn) = read_tail_turns(&mut file, Harness::Grok, METADATA_TAIL_BYTES, 1)
            .into_iter()
            .last()
    {
        last_turn = Some(tail_turn);
    }

    let title = title.unwrap_or_else(|| "(untitled Grok session)".to_owned());
    let last_activity =
        distinct_last_activity(&title, last_turn.as_ref().map(format_turn_activity));

    SessionMetadata {
        cwd,
        title,
        branch: None,
        last_activity,
    }
}

fn load_antigravity_metadata(target: &SessionTarget) -> SessionMetadata {
    let cwd = target.cwd.clone().unwrap_or_else(fallback_home_dir);
    let mut title = target.title.clone();
    let mut last_turn: Option<ConversationTurn> = None;

    let scan = if title.is_none() {
        scan_jsonl_head(&target.primary_path, 30, 128 * 1024, |val| {
            if let Some(turn) = parse_antigravity_turn(val) {
                if title.is_none() && turn.role == TurnRole::User {
                    title = Some(truncate_chars(&turn.text, MAX_TITLE_CHARS));
                }
                last_turn = Some(turn);
            }
            ControlFlow::Continue(())
        })
    } else {
        File::open(&target.primary_path).ok().map(|f| (f, false))
    };

    if let Some((mut file, reached_eof)) = scan
        && !reached_eof
        && let Some(tail_turn) =
            read_tail_turns(&mut file, Harness::Antigravity, METADATA_TAIL_BYTES, 1)
                .into_iter()
                .last()
    {
        last_turn = Some(tail_turn);
    }

    let title = title.unwrap_or_else(|| "(untitled Antigravity session)".to_owned());
    let last_activity =
        distinct_last_activity(&title, last_turn.as_ref().map(format_turn_activity));

    SessionMetadata {
        cwd,
        title,
        branch: None,
        last_activity,
    }
}

fn extract_joined_content_text(container: &Value, require_text_type: bool) -> Option<String> {
    let content = container.get("content")?;
    if let Some(s) = content.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_owned());
    }
    let arr = content.as_array()?;
    let mut joined = String::new();
    for item in arr {
        if require_text_type && item.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            let t = text.trim();
            if !t.is_empty() {
                if !joined.is_empty() {
                    joined.push(' ');
                }
                joined.push_str(t);
            }
        }
    }
    (!joined.is_empty()).then_some(joined)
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

    #[test]
    fn loads_last_activity_and_recent_conversation_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("codex.jsonl");
        let content = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"c1\",\"cwd\":\"/tmp/repo\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"role\":\"user\",\"content\":[{\"text\":\"Review the pricing hot path\"}]}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"role\":\"assistant\",\"content\":[{\"text\":\"Ranked proposals for SSVI pricing: reuse tenor grids.\"}]}}\n"
        );
        std::fs::write(&file, content).unwrap();

        let target = SessionTarget::new(
            Harness::Codex,
            "c1".into(),
            file.clone(),
            content.len() as u64,
            SystemTime::now(),
        );
        let meta = load_metadata(&target);
        assert_eq!(meta.title, "Review the pricing hot path");
        assert_eq!(
            meta.last_activity.as_deref(),
            Some("ai: Ranked proposals for SSVI pricing: reuse tenor grids.")
        );

        let preview = load_preview(Harness::Codex, &file);
        assert_eq!(
            preview.initial_prompt.as_deref(),
            Some("Review the pricing hot path")
        );
        assert_eq!(preview.recent_turns.len(), 1);
        assert_eq!(preview.recent_turns[0].role, TurnRole::Assistant);
        assert!(preview.recent_turns[0].text.contains("SSVI pricing"));
    }

    #[test]
    fn formats_human_readable_byte_sizes() {
        assert_eq!(format_bytes(512), "512B");
        assert_eq!(format_bytes(42 * 1024), "42K");
        assert_eq!(format_bytes(3_500_000), "3.3M");
        assert_eq!(format_bytes(42 * 1024 * 1024), "42M");
    }
}
