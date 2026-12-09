use std::cmp::Reverse;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use memmap2::Mmap;
use rayon::prelude::*;
use serde::{Serialize, Serializer};

use crate::discovery::{SessionFile, SessionTarget};
use crate::harness::Harness;
use crate::matcher::{CompiledQuery, TermMatcher};
use crate::metadata::{
    MatchSnippet, SessionMetadata, SessionPreview, extract_snippet_from_file, load_metadata,
    load_preview,
};

/// Files smaller than this threshold are read into a Vec instead of mmap'd to avoid
/// per-file VM mapping overhead on small transcripts.
const MMAP_THRESHOLD: u64 = 32 * 1024;

#[derive(Debug, Clone, Copy)]
pub struct CancelCheck<'a> {
    pub latest: &'a AtomicU64,
    pub expected: u64,
}

impl CancelCheck<'_> {
    #[inline]
    fn is_cancelled(self) -> bool {
        self.latest.load(Ordering::Relaxed) != self.expected
    }
}

#[derive(Debug, Clone)]
pub struct TermHit {
    pub term: String,
    pub file_path: PathBuf,
    pub byte_offset: usize,
    pub match_len: usize,
    pub is_subagent: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub harness: Harness,
    pub session_id: String,
    pub cwd: PathBuf,
    pub title: String,
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
    pub primary_path: PathBuf,
    #[serde(rename = "mtime_epoch_secs", serialize_with = "serialize_epoch_secs")]
    pub mtime: SystemTime,
    pub total_bytes: u64,
    pub subagent_count: usize,
    pub matched_in_subagent: bool,
    pub snippets: Vec<MatchSnippet>,
    #[serde(skip)]
    pub snippets_loaded: bool,
    #[serde(skip)]
    pub preview: Option<SessionPreview>,
    #[serde(skip)]
    pub hits: Vec<TermHit>,
}

fn serialize_epoch_secs<S: Serializer>(
    time: &SystemTime,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    serializer.serialize_u64(secs)
}

#[derive(Debug)]
pub struct SearchOutcome {
    pub results: Vec<SearchResult>,
    pub scanned_sessions: usize,
    pub scanned_bytes: u64,
    pub elapsed: Duration,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub harnesses: Vec<Harness>,
    cwd_substrings: Vec<String>,
    pub cwd_prefix: Option<PathBuf>,
}

impl SearchFilter {
    pub fn new(
        harnesses: Vec<Harness>,
        cwd_substrings: impl IntoIterator<Item = String>,
        cwd_prefix: Option<PathBuf>,
    ) -> Self {
        Self {
            harnesses,
            cwd_substrings: cwd_substrings
                .into_iter()
                .map(|s| s.to_ascii_lowercase())
                .collect(),
            cwd_prefix,
        }
    }

    pub fn extend_cwd_substrings(&mut self, extra: impl IntoIterator<Item = String>) {
        self.cwd_substrings
            .extend(extra.into_iter().map(|s| s.to_ascii_lowercase()));
    }

    fn has_cwd_filter(&self) -> bool {
        self.cwd_prefix.is_some() || !self.cwd_substrings.is_empty()
    }

    fn allows_harness(&self, harness: Harness) -> bool {
        self.harnesses.is_empty() || self.harnesses.contains(&harness)
    }

    fn allows_cwd(&self, cwd: &Path) -> bool {
        if let Some(prefix) = &self.cwd_prefix
            && !cwd.starts_with(prefix)
        {
            return false;
        }
        if !self.cwd_substrings.is_empty() {
            let lower = cwd.to_string_lossy().to_ascii_lowercase();
            if !self.cwd_substrings.iter().all(|sub| lower.contains(sub)) {
                return false;
            }
        }
        true
    }
}

pub fn execute_search(
    targets: &[SessionTarget],
    query: &CompiledQuery,
    filter: &SearchFilter,
    cancel: Option<CancelCheck<'_>>,
    metadata_cache: Option<&[OnceLock<SessionMetadata>]>,
    limit: Option<usize>,
) -> SearchOutcome {
    let started = Instant::now();
    let is_cancelled = || cancel.is_some_and(CancelCheck::is_cancelled);

    let mut candidates: Vec<(usize, &SessionTarget)> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| filter.allows_harness(t.harness))
        .filter(|(_, t)| match &t.cwd {
            Some(cwd) => filter.allows_cwd(cwd),
            None => true,
        })
        .collect();

    let scanned_sessions = candidates.len();
    let scanned_bytes: u64 = candidates.iter().map(|(_, t)| t.total_bytes).sum();

    let mut matched: Vec<(usize, &SessionTarget, Vec<TermHit>)> = if query.is_empty() {
        candidates
            .into_iter()
            .map(|(idx, t)| (idx, t, Vec::new()))
            .collect()
    } else {
        // Start largest sessions first so Rayon work-stealing avoids tail stragglers.
        candidates.sort_unstable_by_key(|(_, t)| Reverse(t.total_bytes));
        candidates
            .into_par_iter()
            .filter_map(|(idx, target)| {
                if is_cancelled() {
                    return None;
                }
                let hits = match_session(target, &query.matchers, &is_cancelled)?;
                Some((idx, target, hits))
            })
            .collect()
    };

    if is_cancelled() {
        return cancelled_outcome(scanned_sessions, scanned_bytes, started);
    }

    // Sort by most recently active BEFORE loading metadata so `--limit` / `--print-cmd`
    // avoids reading headers for sessions that will be truncated.
    matched.sort_unstable_by(|(_, a, _), (_, b, _)| {
        b.mtime
            .cmp(&a.mtime)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });

    if let Some(max) = limit
        && !filter.has_cwd_filter()
    {
        matched.truncate(max);
    }

    let load_cached = |idx: usize, target: &SessionTarget| -> SessionMetadata {
        match metadata_cache.and_then(|cache| cache.get(idx)) {
            Some(cell) => cell.get_or_init(|| load_metadata(target)).clone(),
            None => load_metadata(target),
        }
    };

    let results: Vec<SearchResult> = if let Some(max) = limit
        && filter.has_cwd_filter()
    {
        let mut collected = Vec::with_capacity(max);
        for (idx, target, hits) in matched {
            if is_cancelled() {
                return cancelled_outcome(scanned_sessions, scanned_bytes, started);
            }
            let meta = load_cached(idx, target);
            if !filter.allows_cwd(&meta.cwd) {
                continue;
            }
            collected.push(build_result(target, meta, hits));
            if collected.len() >= max {
                break;
            }
        }
        collected
    } else {
        matched
            .into_par_iter()
            .filter_map(|(idx, target, hits)| {
                if is_cancelled() {
                    return None;
                }
                let meta = load_cached(idx, target);
                if !filter.allows_cwd(&meta.cwd) {
                    return None;
                }
                Some(build_result(target, meta, hits))
            })
            .collect()
    };

    if is_cancelled() {
        return cancelled_outcome(scanned_sessions, scanned_bytes, started);
    }

    SearchOutcome {
        results,
        scanned_sessions,
        scanned_bytes,
        elapsed: started.elapsed(),
        cancelled: false,
    }
}

fn build_result(target: &SessionTarget, meta: SessionMetadata, hits: Vec<TermHit>) -> SearchResult {
    let matched_in_subagent = hits.iter().any(|h| h.is_subagent);
    let subagent_count = target.files.iter().filter(|f| f.is_subagent).count();
    SearchResult {
        harness: target.harness,
        session_id: target.session_id.clone(),
        cwd: meta.cwd,
        title: meta.title,
        branch: meta.branch,
        last_activity: meta.last_activity,
        primary_path: target.primary_path.clone(),
        mtime: target.mtime,
        total_bytes: target.total_bytes,
        subagent_count,
        matched_in_subagent,
        snippets: Vec::new(),
        snippets_loaded: false,
        preview: None,
        hits,
    }
}

pub fn populate_preview(result: &mut SearchResult) {
    if result.preview.is_some() {
        return;
    }
    result.preview = Some(load_preview(result.harness, &result.primary_path));
}

fn cancelled_outcome(
    scanned_sessions: usize,
    scanned_bytes: u64,
    started: Instant,
) -> SearchOutcome {
    SearchOutcome {
        results: Vec::new(),
        scanned_sessions,
        scanned_bytes,
        elapsed: started.elapsed(),
        cancelled: true,
    }
}

pub fn populate_snippets(result: &mut SearchResult) {
    if result.snippets_loaded || result.hits.is_empty() {
        result.snippets_loaded = true;
        return;
    }
    result.snippets_loaded = true;

    let mut open_file: Option<(PathBuf, File, usize)> = None;
    let mut snippets = Vec::with_capacity(result.hits.len());

    for hit in &result.hits {
        let reuse = open_file
            .as_ref()
            .is_some_and(|(p, _, _)| p == &hit.file_path);
        if !reuse {
            open_file = File::open(&hit.file_path).ok().and_then(|f| {
                let len = f.metadata().ok()?.len() as usize;
                Some((hit.file_path.clone(), f, len))
            });
        }
        if let Some((_, file, file_len)) = open_file.as_mut()
            && let Some(snip) = extract_snippet_from_file(
                file,
                *file_len,
                &hit.file_path,
                hit.byte_offset,
                hit.match_len,
                &hit.term,
                hit.is_subagent,
            )
        {
            snippets.push(snip);
        }
    }

    result.snippets = snippets;
}

/// Checks whether ALL `matchers` appear somewhere across `target.files` (parent + rolled-up subagents).
///
/// Strategy:
/// 1. Scan files sequentially for `matchers[0]` (the rarest/longest term) with zero heap allocation.
///    If absent from every file, reject immediately after 1 SIMD pass per file.
/// 2. As soon as `matchers[0]` hits in file `k`, check all remaining terms while file `k` is
///    still mapped and hot in cache. If all terms match there, return without opening later files.
/// 3. For any still-missing terms, scan files `k+1..` and finally revisit `0..k` if needed,
///    preserving exact cross-file AND semantics while keeping at most 1 file open per thread.
fn match_session(
    target: &SessionTarget,
    matchers: &[TermMatcher],
    is_cancelled: &impl Fn() -> bool,
) -> Option<Vec<TermHit>> {
    if matchers.is_empty() || target.files.is_empty() {
        return None;
    }

    let term_count = matchers.len();
    let mut raw_hits: Option<Vec<Option<(usize, usize, usize)>>> = None;
    let mut remaining = term_count;
    let mut anchor_file_idx = None;

    for (file_idx, sf) in target.files.iter().enumerate() {
        if is_cancelled() {
            return None;
        }
        let Some(bytes) = MappedBytes::open(sf) else {
            continue;
        };
        let slice = bytes.as_slice();
        let Some((start, end)) = matchers[0].find(slice) else {
            continue;
        };

        if term_count == 1 {
            return Some(vec![materialize_hit(&matchers[0], sf, start, end - start)]);
        }

        let mut slots = vec![None; term_count];
        slots[0] = Some((file_idx, start, end - start));
        remaining -= 1;
        anchor_file_idx = Some(file_idx);

        // Check remaining terms while this file is already mapped and hot.
        scan_missing_terms(file_idx, slice, matchers, &mut slots, &mut remaining);
        raw_hits = Some(slots);
        break;
    }

    let anchor_idx = anchor_file_idx?;
    let mut slots = raw_hits?;

    if remaining > 0 {
        let rest_indices = (anchor_idx + 1..target.files.len()).chain(0..anchor_idx);
        for file_idx in rest_indices {
            if remaining == 0 {
                break;
            }
            if is_cancelled() {
                return None;
            }
            let sf = &target.files[file_idx];
            let Some(bytes) = MappedBytes::open(sf) else {
                continue;
            };
            scan_missing_terms(
                file_idx,
                bytes.as_slice(),
                matchers,
                &mut slots,
                &mut remaining,
            );
        }
    }

    if remaining != 0 {
        return None;
    }

    Some(
        slots
            .into_iter()
            .enumerate()
            .filter_map(|(t, slot)| {
                let (file_idx, start, len) = slot?;
                Some(materialize_hit(
                    &matchers[t],
                    &target.files[file_idx],
                    start,
                    len,
                ))
            })
            .collect(),
    )
}

fn scan_missing_terms(
    file_idx: usize,
    slice: &[u8],
    matchers: &[TermMatcher],
    slots: &mut [Option<(usize, usize, usize)>],
    remaining: &mut usize,
) {
    for t in 1..matchers.len() {
        if slots[t].is_some() {
            continue;
        }
        if let Some((s, e)) = matchers[t].find(slice) {
            slots[t] = Some((file_idx, s, e - s));
            *remaining -= 1;
            if *remaining == 0 {
                break;
            }
        }
    }
}

fn materialize_hit(
    matcher: &TermMatcher,
    sf: &SessionFile,
    byte_offset: usize,
    match_len: usize,
) -> TermHit {
    TermHit {
        term: matcher.term().to_owned(),
        file_path: sf.path.clone(),
        byte_offset,
        match_len,
        is_subagent: sf.is_subagent,
    }
}

enum MappedBytes {
    Mapped(Mmap),
    Owned(Vec<u8>),
}

impl MappedBytes {
    fn open(sf: &SessionFile) -> Option<Self> {
        if sf.size == 0 {
            return None;
        }
        if sf.size < MMAP_THRESHOLD {
            let data = std::fs::read(&sf.path).ok()?;
            return Some(Self::Owned(data));
        }
        let file = File::open(&sf.path).ok()?;
        // SAFETY: AI harness transcript JSONL files are append-only logs; read-only mmap
        // maps up to the file's current length. If mapping fails, fall back to `fs::read`.
        match unsafe { Mmap::map(&file) } {
            Ok(mmap) => Some(Self::Mapped(mmap)),
            Err(_) => std::fs::read(&sf.path).ok().map(Self::Owned),
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Mapped(m) => m.as_ref(),
            Self::Owned(v) => v.as_slice(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matcher::CaseMode;

    #[test]
    fn cross_subagent_and_query_rolls_up_to_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("sess-1.jsonl");
        let sub = tmp.path().join("agent-1.jsonl");
        std::fs::write(
            &parent,
            r#"{"type":"user","cwd":"/tmp/myrepo","message":{"content":"let us check clickhouse schema"}}"#,
        )
        .unwrap();
        std::fs::write(
            &sub,
            r#"{"type":"assistant","message":{"content":"found tardis_backfill_unique gap in worker"}}"#,
        )
        .unwrap();

        let mut target = SessionTarget::new(
            Harness::Claude,
            "sess-1".into(),
            parent,
            100,
            SystemTime::now(),
        );
        target.cwd = Some(PathBuf::from("/tmp/myrepo"));
        target.push_file(sub, 100, SystemTime::now(), true);

        // `tardis_backfill_unique` is longer -> runs first -> matches subagent -> revisits parent for `clickhouse`.
        let query = CompiledQuery::compile(
            &["clickhouse".into(), "tardis_backfill_unique".into()],
            CaseMode::Smart,
            false,
        )
        .unwrap();
        let filter = SearchFilter::new(vec![], vec!["MyRepo".into()], None);

        let outcome = execute_search(&[target], &query, &filter, None, None, None);
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].session_id, "sess-1");
        assert!(outcome.results[0].matched_in_subagent);

        let json = serde_json::to_value(&outcome.results[0]).unwrap();
        assert!(
            json.get("mtime_epoch_secs")
                .and_then(|v| v.as_u64())
                .is_some()
        );
    }

    #[test]
    fn requires_all_terms_to_match() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = tmp.path().join("sess-2.jsonl");
        std::fs::write(
            &parent,
            r#"{"type":"user","cwd":"/tmp/myrepo","message":{"content":"only clickhouse here"}}"#,
        )
        .unwrap();

        let mut target = SessionTarget::new(
            Harness::Claude,
            "sess-2".into(),
            parent,
            100,
            SystemTime::now(),
        );
        target.cwd = Some(PathBuf::from("/tmp/myrepo"));

        let query = CompiledQuery::compile(
            &["clickhouse".into(), "nonexistent phrase".into()],
            CaseMode::Smart,
            false,
        )
        .unwrap();
        let filter = SearchFilter::default();

        let outcome = execute_search(&[target], &query, &filter, None, None, None);
        assert!(outcome.results.is_empty());
    }

    #[test]
    fn respects_limit_and_mtime_ordering_on_empty_query() {
        let tmp = tempfile::tempdir().unwrap();
        let f1 = tmp.path().join("a.jsonl");
        let f2 = tmp.path().join("b.jsonl");
        std::fs::write(
            &f1,
            r#"{"type":"user","cwd":"/tmp/repo","message":{"content":"older"}}"#,
        )
        .unwrap();
        std::fs::write(
            &f2,
            r#"{"type":"user","cwd":"/tmp/repo","message":{"content":"newer"}}"#,
        )
        .unwrap();

        let older = UNIX_EPOCH + Duration::from_secs(1000);
        let newer = UNIX_EPOCH + Duration::from_secs(2000);
        let t1 = SessionTarget::new(Harness::Claude, "old".into(), f1, 80, older);
        let t2 = SessionTarget::new(Harness::Claude, "new".into(), f2, 80, newer);

        let query = CompiledQuery::compile(&[], CaseMode::Smart, false).unwrap();
        let filter = SearchFilter::default();
        let cache = vec![OnceLock::new(), OnceLock::new()];
        let outcome = execute_search(&[t1, t2], &query, &filter, None, Some(&cache), Some(1));
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].session_id, "new");
    }
}
