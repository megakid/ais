use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::DateTime;
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use crate::harness::Harness;

const CODEX_HEADER_BUDGET: u64 = 64 * 1024;
const MAX_PARENT_CHAIN_DEPTH: usize = 16;

#[derive(Debug, Clone)]
pub struct DiscoveryRoots {
    pub claude_projects: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub grok_sessions: Option<PathBuf>,
    pub antigravity_homes: Vec<PathBuf>,
}

impl DiscoveryRoots {
    pub fn from_env() -> Self {
        let home = dirs::home_dir();

        let claude_projects = non_empty_env_path("CLAUDE_CONFIG_DIR")
            .or_else(|| home.as_ref().map(|h| h.join(".claude")))
            .map(|p| p.join("projects"));

        let codex_home =
            non_empty_env_path("CODEX_HOME").or_else(|| home.as_ref().map(|h| h.join(".codex")));

        let grok_sessions = non_empty_env_path("GROK_HOME")
            .or_else(|| home.as_ref().map(|h| h.join(".grok")))
            .map(|p| p.join("sessions"));

        let mut antigravity_homes = Vec::new();
        if let Some(h) = &home {
            for rel in ["antigravity-cli", "antigravity"] {
                antigravity_homes.push(h.join(".gemini").join(rel));
            }
        }

        Self {
            claude_projects,
            codex_home,
            grok_sessions,
            antigravity_homes,
        }
    }
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[derive(Debug, Clone)]
pub struct SessionFile {
    pub path: PathBuf,
    pub size: u64,
    pub is_subagent: bool,
}

#[derive(Debug, Clone)]
pub struct SessionTarget {
    pub harness: Harness,
    pub session_id: String,
    pub primary_path: PathBuf,
    pub files: Vec<SessionFile>,
    pub mtime: SystemTime,
    pub total_bytes: u64,
    /// Metadata populated during discovery when cheaply available; filled lazily by `metadata::load_metadata`.
    pub cwd: Option<PathBuf>,
    pub title: Option<String>,
    pub branch: Option<String>,
}

impl SessionTarget {
    pub fn new(
        harness: Harness,
        session_id: String,
        primary_path: PathBuf,
        primary_size: u64,
        mtime: SystemTime,
    ) -> Self {
        Self {
            harness,
            session_id,
            primary_path: primary_path.clone(),
            files: vec![SessionFile {
                path: primary_path,
                size: primary_size,
                is_subagent: false,
            }],
            mtime,
            total_bytes: primary_size,
            cwd: None,
            title: None,
            branch: None,
        }
    }

    pub fn push_file(&mut self, path: PathBuf, size: u64, mtime: SystemTime, is_subagent: bool) {
        if mtime > self.mtime {
            self.mtime = mtime;
        }
        self.total_bytes += size;
        self.files.push(SessionFile {
            path,
            size,
            is_subagent,
        });
    }
}

pub fn discover_sessions(
    roots: &DiscoveryRoots,
    harness_filter: &[Harness],
    include_subagents: bool,
) -> Vec<SessionTarget> {
    let want = |h: Harness| harness_filter.is_empty() || harness_filter.contains(&h);

    enum Task<'a> {
        Claude(&'a Path),
        Codex(&'a Path),
        Grok(&'a Path),
        Antigravity(&'a Path),
    }

    let mut tasks = Vec::new();
    if want(Harness::Claude)
        && let Some(dir) = roots.claude_projects.as_deref()
    {
        tasks.push(Task::Claude(dir));
    }
    if want(Harness::Codex)
        && let Some(dir) = roots.codex_home.as_deref()
    {
        tasks.push(Task::Codex(dir));
    }
    if want(Harness::Grok)
        && let Some(dir) = roots.grok_sessions.as_deref()
    {
        tasks.push(Task::Grok(dir));
    }
    if want(Harness::Antigravity) {
        for home in &roots.antigravity_homes {
            tasks.push(Task::Antigravity(home));
        }
    }

    tasks
        .into_par_iter()
        .flat_map(|task| match task {
            Task::Claude(dir) => discover_claude(dir, include_subagents),
            Task::Codex(dir) => discover_codex(dir, include_subagents),
            Task::Grok(dir) => discover_grok(dir, include_subagents),
            Task::Antigravity(dir) => discover_antigravity(dir, include_subagents),
        })
        .collect()
}

fn file_stat(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
    Some((meta.len(), mtime))
}

fn attach_subagents(
    targets: &mut HashMap<String, SessionTarget>,
    pending: Vec<(String, PathBuf, u64, SystemTime)>,
) {
    for (root_id, path, size, mtime) in pending {
        if let Some(target) = targets.get_mut(&root_id) {
            target.push_file(path, size, mtime, true);
        }
    }
}

fn discover_claude(projects_dir: &Path, include_subagents: bool) -> Vec<SessionTarget> {
    let Ok(project_entries) = fs::read_dir(projects_dir) else {
        return Vec::new();
    };

    let project_dirs: Vec<PathBuf> = project_entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
        .map(|e| e.path())
        .collect();

    project_dirs
        .into_par_iter()
        .flat_map_iter(|project_dir| discover_claude_project(&project_dir, include_subagents))
        .collect()
}

fn discover_claude_project(project_dir: &Path, include_subagents: bool) -> Vec<SessionTarget> {
    #[derive(Default)]
    struct Group {
        primary: Option<(PathBuf, u64, SystemTime)>,
        subagents: Vec<(PathBuf, u64, SystemTime)>,
    }

    let Ok(entries) = fs::read_dir(project_dir) else {
        return Vec::new();
    };

    let mut groups: HashMap<String, Group> = HashMap::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };

        if file_type.is_file() {
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            // Older Claude versions wrote sidechain subagent logs at the project root as `agent-*.jsonl`.
            if stem.starts_with("agent-") {
                continue;
            }
            if let Some((size, mtime)) = file_stat(&path) {
                let session_id = stem.to_owned();
                groups.entry(session_id).or_default().primary = Some((path, size, mtime));
            }
        } else if file_type.is_dir() && include_subagents {
            let Some(dir_name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if dir_name == "memory" {
                continue;
            }
            let mut sub_files = Vec::new();
            collect_jsonl_recursive(&path.join("subagents"), &mut sub_files);
            if !sub_files.is_empty() {
                groups
                    .entry(dir_name.to_owned())
                    .or_default()
                    .subagents
                    .extend(sub_files);
            }
        }
    }

    let mut out = Vec::with_capacity(groups.len());
    for (session_id, group) in groups {
        let Some((primary_path, primary_size, primary_mtime)) = group.primary else {
            continue;
        };
        let mut target = SessionTarget::new(
            Harness::Claude,
            session_id,
            primary_path,
            primary_size,
            primary_mtime,
        );
        for (sub_path, sub_size, sub_mtime) in group.subagents {
            target.push_file(sub_path, sub_size, sub_mtime, true);
        }
        out.push(target);
    }
    out
}

fn collect_jsonl_recursive(dir: &Path, out: &mut Vec<(PathBuf, u64, SystemTime)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_jsonl_recursive(&path, out);
        } else if ft.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            && let Some((size, mtime)) = file_stat(&path)
        {
            out.push((path, size, mtime));
        }
    }
}

struct CodexHeader {
    path: PathBuf,
    size: u64,
    mtime: SystemTime,
    session_id: String,
    cwd: Option<PathBuf>,
    branch: Option<String>,
    parent_id: Option<String>,
}

#[derive(Deserialize)]
struct CodexMetaLine {
    #[serde(rename = "type")]
    record_type: Option<String>,
    payload: Option<CodexMetaPayload>,
}

#[derive(Deserialize)]
struct CodexMetaPayload {
    id: Option<String>,
    session_id: Option<String>,
    cwd: Option<String>,
    git: Option<CodexGit>,
    parent_thread_id: Option<String>,
    source: Option<CodexSource>,
}

#[derive(Deserialize)]
struct CodexGit {
    branch: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CodexSource {
    Structured { subagent: Option<CodexSubagent> },
    Other(serde::de::IgnoredAny),
}

#[derive(Deserialize)]
struct CodexSubagent {
    thread_spawn: Option<CodexThreadSpawn>,
}

#[derive(Deserialize)]
struct CodexThreadSpawn {
    parent_thread_id: Option<String>,
}

fn discover_codex(codex_home: &Path, include_subagents: bool) -> Vec<SessionTarget> {
    let mut raw_files = Vec::new();
    for sub in ["sessions", "archived_sessions"] {
        collect_jsonl_recursive(&codex_home.join(sub), &mut raw_files);
    }

    let headers: Vec<CodexHeader> = raw_files
        .into_par_iter()
        .filter_map(|(path, size, mtime)| parse_codex_header(path, size, mtime))
        .collect();

    let mut parent_map: HashMap<String, String> = HashMap::new();
    for h in &headers {
        if let Some(p) = &h.parent_id {
            parent_map.insert(h.session_id.clone(), p.clone());
        }
    }

    let mut targets: HashMap<String, SessionTarget> = HashMap::new();
    let mut pending_subagents: Vec<(String, PathBuf, u64, SystemTime)> = Vec::new();

    for h in headers {
        if let Some(root_id) =
            resolve_root_id(&h.session_id, |id| parent_map.get(id).map(String::as_str))
        {
            if include_subagents {
                pending_subagents.push((root_id.to_owned(), h.path, h.size, h.mtime));
            }
            continue;
        }

        if let Some(existing) = targets.get_mut(&h.session_id) {
            if h.mtime > existing.mtime {
                existing.primary_path = h.path.clone();
                if h.cwd.is_some() {
                    existing.cwd = h.cwd;
                }
                if h.branch.is_some() {
                    existing.branch = h.branch;
                }
            } else {
                if existing.cwd.is_none() {
                    existing.cwd = h.cwd;
                }
                if existing.branch.is_none() {
                    existing.branch = h.branch;
                }
            }
            existing.push_file(h.path, h.size, h.mtime, false);
        } else {
            let mut target = SessionTarget::new(
                Harness::Codex,
                h.session_id.clone(),
                h.path,
                h.size,
                h.mtime,
            );
            target.cwd = h.cwd;
            target.branch = h.branch;
            targets.insert(h.session_id, target);
        }
    }

    attach_subagents(&mut targets, pending_subagents);
    targets.into_values().collect()
}

fn parse_codex_header(path: PathBuf, size: u64, mtime: SystemTime) -> Option<CodexHeader> {
    let file = File::open(&path).ok()?;
    let mut reader = BufReader::new(file.take(CODEX_HEADER_BUDGET));
    let mut first_line = String::new();
    let _ = reader.read_line(&mut first_line);

    let mut session_id = extract_codex_filename_uuid(&path);
    let mut cwd = None;
    let mut branch = None;
    let mut parent_id = None;

    if let Ok(meta) = serde_json::from_str::<CodexMetaLine>(&first_line)
        && meta.record_type.as_deref() == Some("session_meta")
        && let Some(payload) = meta.payload
    {
        if let Some(id) = payload.id.or(payload.session_id).filter(|s| !s.is_empty()) {
            session_id = Some(id);
        }
        if let Some(c) = payload.cwd.filter(|s| !s.is_empty()) {
            cwd = Some(PathBuf::from(c));
        }
        if let Some(b) = payload.git.and_then(|g| g.branch).filter(|s| !s.is_empty()) {
            branch = Some(b);
        }
        parent_id = payload
            .parent_thread_id
            .filter(|s| !s.is_empty())
            .or_else(|| match payload.source {
                Some(CodexSource::Structured { subagent }) => subagent
                    .and_then(|s| s.thread_spawn)
                    .and_then(|t| t.parent_thread_id)
                    .filter(|s| !s.is_empty()),
                _ => None,
            });
    }

    let session_id = session_id?;
    Some(CodexHeader {
        path,
        size,
        mtime,
        session_id,
        cwd,
        branch,
        parent_id,
    })
}

fn extract_codex_filename_uuid(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    // rollout-YYYY-MM-DDTHH-MM-SS-<uuid>
    let stripped = stem.strip_prefix("rollout-")?;
    if stripped.len() > 20 && stripped.as_bytes().get(19) == Some(&b'-') {
        Some(stripped[20..].to_owned())
    } else {
        Some(stem.to_owned())
    }
}

#[derive(Debug, Deserialize)]
struct GrokSummary {
    info: Option<GrokSummaryInfo>,
    session_summary: Option<String>,
    updated_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GrokSummaryInfo {
    id: Option<String>,
    cwd: Option<String>,
}

fn discover_grok(sessions_dir: &Path, include_subagents: bool) -> Vec<SessionTarget> {
    let Ok(cwd_entries) = fs::read_dir(sessions_dir) else {
        return Vec::new();
    };

    let cwd_dirs: Vec<PathBuf> = cwd_entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
        .map(|e| e.path())
        .collect();

    cwd_dirs
        .into_par_iter()
        .flat_map_iter(|cwd_dir| discover_grok_cwd_dir(&cwd_dir, include_subagents))
        .collect()
}

fn discover_grok_cwd_dir(cwd_dir: &Path, include_subagents: bool) -> Vec<SessionTarget> {
    let fallback_cwd = cwd_dir
        .file_name()
        .and_then(|s| s.to_str())
        .map(percent_decode)
        .map(PathBuf::from);

    let Ok(session_entries) = fs::read_dir(cwd_dir) else {
        return Vec::new();
    };

    let mut targets = Vec::new();
    for session_entry in session_entries.flatten() {
        let session_dir = session_entry.path();
        if !session_entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let Some(dir_id) = session_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };

        let chat = session_dir.join("chat_history.jsonl");
        let events = session_dir.join("events.jsonl");
        let Some((primary_path, primary_size, mut mtime)) = file_stat(&chat)
            .map(|(s, m)| (chat, s, m))
            .or_else(|| file_stat(&events).map(|(s, m)| (events, s, m)))
        else {
            continue;
        };

        let mut session_id = dir_id.to_owned();
        let mut cwd = fallback_cwd.clone();
        let mut title = None;

        if let Ok(raw) = fs::read_to_string(session_dir.join("summary.json"))
            && let Ok(summary) = serde_json::from_str::<GrokSummary>(&raw)
        {
            if let Some(info) = summary.info {
                if let Some(id) = info.id.filter(|s| !s.is_empty()) {
                    session_id = id;
                }
                if let Some(c) = info.cwd.filter(|s| !s.is_empty()) {
                    cwd = Some(PathBuf::from(c));
                }
            }
            if let Some(t) = summary.session_summary.filter(|s| !s.trim().is_empty()) {
                title = Some(t.trim().to_owned());
            }
            if let Some(updated) = summary
                .updated_at
                .as_deref()
                .and_then(parse_rfc3339_system_time)
                && updated > mtime
            {
                mtime = updated;
            }
        }

        let mut target =
            SessionTarget::new(Harness::Grok, session_id, primary_path, primary_size, mtime);
        target.cwd = cwd;
        target.title = title;

        if include_subagents {
            let mut sub_files = Vec::new();
            collect_jsonl_recursive(&session_dir.join("subagents"), &mut sub_files);
            for (sub_path, sub_size, sub_mtime) in sub_files {
                target.push_file(sub_path, sub_size, sub_mtime, true);
            }
        }

        targets.push(target);
    }

    targets
}

#[derive(Debug, Default)]
struct AntigravitySummary {
    title: Option<String>,
    cwd: Option<PathBuf>,
    parent_id: Option<String>,
    mtime: Option<SystemTime>,
}

fn discover_antigravity(antigravity_home: &Path, include_subagents: bool) -> Vec<SessionTarget> {
    let brain_dir = antigravity_home.join("brain");
    let Ok(entries) = fs::read_dir(&brain_dir) else {
        return Vec::new();
    };

    let conv_dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
        .map(|e| e.path())
        .collect();

    if conv_dirs.is_empty() {
        return Vec::new();
    }

    let summaries = load_antigravity_summaries(&antigravity_home.join("conversation_summaries.db"));

    let discovered: Vec<(String, PathBuf, u64, SystemTime)> = conv_dirs
        .into_par_iter()
        .filter_map(|conv_dir| {
            let conv_id = conv_dir.file_name()?.to_str()?.to_owned();
            let logs = conv_dir.join(".system_generated").join("logs");
            let full = logs.join("transcript_full.jsonl");
            let compact = logs.join("transcript.jsonl");
            let (chosen, size, mtime) = file_stat(&full)
                .map(|(s, m)| (full, s, m))
                .or_else(|| file_stat(&compact).map(|(s, m)| (compact, s, m)))?;
            Some((conv_id, chosen, size, mtime))
        })
        .collect();

    let parent_of = |id: &str| summaries.get(id).and_then(|s| s.parent_id.as_deref());

    let mut targets: HashMap<String, SessionTarget> = HashMap::new();
    let mut subagents: Vec<(String, PathBuf, u64, SystemTime)> = Vec::new();

    for (conv_id, path, size, mut mtime) in discovered {
        if let Some(root_id) = resolve_root_id(&conv_id, parent_of) {
            if include_subagents {
                subagents.push((root_id.to_owned(), path, size, mtime));
            }
            continue;
        }

        let summary = summaries.get(&conv_id);
        if let Some(db_mtime) = summary.and_then(|s| s.mtime)
            && db_mtime > mtime
        {
            mtime = db_mtime;
        }

        let mut target =
            SessionTarget::new(Harness::Antigravity, conv_id.clone(), path, size, mtime);
        target.cwd = summary.and_then(|s| s.cwd.clone());
        target.title = summary.and_then(|s| s.title.clone());
        targets.insert(conv_id, target);
    }

    attach_subagents(&mut targets, subagents);
    targets.into_values().collect()
}

fn load_antigravity_summaries(db_path: &Path) -> HashMap<String, AntigravitySummary> {
    let mut map = HashMap::new();
    let Ok(conn) = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return map;
    };
    let _ = conn.busy_timeout(Duration::from_millis(200));

    if let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, title, workspace_uris, parent_conversation_id, last_modified_time FROM conversation_summaries",
    ) && let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1).unwrap_or_default(),
            row.get::<_, String>(2).unwrap_or_default(),
            row.get::<_, String>(3).unwrap_or_default(),
            row.get::<_, String>(4).unwrap_or_default(),
        ))
    }) {
        for (id, title, uris, parent, modified) in rows.flatten() {
            let cwd = parse_workspace_uris(&uris);
            let title = (!title.trim().is_empty()).then(|| title.trim().to_owned());
            let parent_id = (!parent.trim().is_empty()).then(|| parent.trim().to_owned());
            let mtime = parse_antigravity_timestamp(&modified);
            map.insert(
                id,
                AntigravitySummary {
                    title,
                    cwd,
                    parent_id,
                    mtime,
                },
            );
        }
    }

    if let Ok(mut stmt) =
        conn.prepare("SELECT conversation_id, parent_id FROM conversation_parents")
        && let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
    {
        for (id, parent) in rows.flatten() {
            if !parent.trim().is_empty() {
                map.entry(id).or_default().parent_id = Some(parent.trim().to_owned());
            }
        }
    }

    map
}

fn parse_workspace_uris(raw: &str) -> Option<PathBuf> {
    let uris: Vec<String> = serde_json::from_str(raw).ok()?;
    for uri in uris {
        if let Some(path) = uri.strip_prefix("file://") {
            let decoded = percent_decode(path);
            if !decoded.is_empty() {
                return Some(PathBuf::from(decoded));
            }
        }
    }
    None
}

fn parse_antigravity_timestamp(raw: &str) -> Option<SystemTime> {
    let trimmed = raw.trim();
    // Antigravity SQLite stores Go's zero `time.Time` (`0001-...`) and space-separated RFC3339.
    if trimmed.is_empty() || trimmed.starts_with("0001-") {
        return None;
    }
    let normalized = trimmed.replacen(' ', "T", 1);
    parse_rfc3339_system_time(&normalized)
}

fn parse_rfc3339_system_time(raw: &str) -> Option<SystemTime> {
    let dt = DateTime::parse_from_rfc3339(raw).ok()?;
    let secs = dt.timestamp();
    if secs < 0 {
        return None;
    }
    Some(UNIX_EPOCH + Duration::from_secs(secs as u64))
}

/// Returns `Some(root_id)` if `id` is a descendant of another session, or `None` if `id` is a root.
fn resolve_root_id<'a>(id: &str, parent_of: impl Fn(&str) -> Option<&'a str>) -> Option<&'a str> {
    let mut current = parent_of(id)?;
    let mut seen: [&str; MAX_PARENT_CHAIN_DEPTH] = [""; MAX_PARENT_CHAIN_DEPTH];

    for seen_len in 0..MAX_PARENT_CHAIN_DEPTH {
        if current == id || seen[..seen_len].contains(&current) {
            return None;
        }
        seen[seen_len] = current;
        let Some(next) = parent_of(current) else {
            break;
        };
        current = next;
    }

    (current != id).then_some(current)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decodes_grok_and_file_uris() {
        assert_eq!(
            percent_decode("%2FUsers%2Fme%2Fsrc%2Fmy%20repo"),
            "/Users/me/src/my repo"
        );
    }

    #[test]
    fn rolls_up_claude_subagents_to_parent_session() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("-Users-me-repo");
        let sub_dir = proj.join("sess-123").join("subagents");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(
            proj.join("sess-123.jsonl"),
            r#"{"type":"user","cwd":"/Users/me/repo"}"#,
        )
        .unwrap();
        fs::write(
            sub_dir.join("agent-abc.jsonl"),
            r#"{"type":"user","message":"hello subagent"}"#,
        )
        .unwrap();

        let targets = discover_claude(tmp.path(), true);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].session_id, "sess-123");
        assert_eq!(targets[0].files.len(), 2);
        assert!(!targets[0].files[0].is_subagent);
        assert!(targets[0].files[1].is_subagent);

        let no_sub = discover_claude(tmp.path(), false);
        assert_eq!(no_sub.len(), 1);
        assert_eq!(no_sub[0].files.len(), 1);
    }

    #[test]
    fn discovers_grok_summary_and_chat_history() {
        let tmp = tempfile::tempdir().unwrap();
        let sess = tmp.path().join("%2FUsers%2Fme%2Fproj").join("grok-1");
        fs::create_dir_all(&sess).unwrap();
        fs::write(
            sess.join("summary.json"),
            r#"{"info":{"id":"grok-1","cwd":"/Users/me/proj"},"session_summary":"Fix router"}"#,
        )
        .unwrap();
        fs::write(
            sess.join("chat_history.jsonl"),
            r#"{"type":"user","content":"fix router"}"#,
        )
        .unwrap();

        let targets = discover_grok(tmp.path(), true);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].session_id, "grok-1");
        assert_eq!(targets[0].cwd, Some(PathBuf::from("/Users/me/proj")));
        assert_eq!(targets[0].title.as_deref(), Some("Fix router"));
    }

    #[test]
    fn codex_header_handles_huge_instructions_and_subagent_rollup() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();

        let parent = sessions.join("rollout-2026-12-01T10-00-00-parent-1.jsonl");
        let child = sessions.join("rollout-2026-12-01T10-01-00-child-1.jsonl");
        let big_instructions = "x".repeat(4096);
        fs::write(
            &parent,
            format!(
                r#"{{"type":"session_meta","payload":{{"id":"parent-1","cwd":"/tmp/repo","git":{{"branch":"main"}},"instructions":"{big_instructions}"}}}}"#
            ),
        )
        .unwrap();
        fs::write(
            &child,
            r#"{"type":"session_meta","payload":{"id":"child-1","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent-1"}}}}}"#,
        )
        .unwrap();

        let targets = discover_codex(tmp.path(), true);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].session_id, "parent-1");
        assert_eq!(targets[0].cwd, Some(PathBuf::from("/tmp/repo")));
        assert_eq!(targets[0].branch.as_deref(), Some("main"));
        assert_eq!(targets[0].files.len(), 2);
    }

    #[test]
    fn resolves_parent_chain_safely() {
        let mut map = HashMap::new();
        map.insert("child".to_owned(), "mid".to_owned());
        map.insert("mid".to_owned(), "root".to_owned());
        let parent_of = |id: &str| map.get(id).map(String::as_str);
        assert_eq!(resolve_root_id("root", parent_of), None);
        assert_eq!(resolve_root_id("child", parent_of), Some("root"));

        // Cycle guard
        let mut cyc = HashMap::new();
        cyc.insert("a".to_owned(), "b".to_owned());
        cyc.insert("b".to_owned(), "a".to_owned());
        assert_eq!(
            resolve_root_id("a", |id| cyc.get(id).map(String::as_str)),
            None
        );
    }
}
