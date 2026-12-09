pub const SKILL_DOC: &str = r#"# ais manual (AI Session Search)

`ais` searches AI coding harness session transcripts directly on disk (stateless, no index, ripgrep-class speed) across all checkouts and harnesses:

- **Claude Code** (`claude`, alias `cc`): `~/.claude/projects/` (or `$CLAUDE_CONFIG_DIR/projects/`)
- **Codex** (`codex`, alias `cx`): `~/.codex/sessions/` & `archived_sessions/` (or `$CODEX_HOME`)
- **Grok** (`grok`, alias `gk`): `~/.grok/sessions/` (or `$GROK_HOME/sessions/`)
- **Antigravity** (`antigravity`, alias `agy`): `~/.gemini/antigravity-cli/brain/` & `~/.gemini/antigravity/brain/`

Subagent transcripts are searched automatically and rolled up to their parent resumable session (so a multi-term AND query matches even when one term is in the parent session and another is in a subagent).

## Rule for agents: always use non-interactive flags

When running `ais` from an agent shell tool, **always pass `--json` or `--no-tui` (`-l`)**.
If stdout and stdin are attached to a PTY without those flags, `ais` opens its interactive TUI and waits for keypresses.

## Common commands

```sh
# Search for sessions containing ALL words/phrases (returns JSON with match snippets)
ais --json -n 10 clickhouse "s3 per thread"

# List most recent sessions across all harnesses (no search terms)
ais --no-tui -n 20

# Filter by harness (repeatable or comma-separated: claude, codex, grok, antigravity)
ais --json -H claude,agy -n 10 "deploy failed"

# Filter by checkout directory substring or current working directory
ais --json -c my-repo -n 10 migration
ais --json --here -n 10

# Case sensitivity, regex, and subagent control
ais --json -i "panic"             # force case-insensitive (default is smart-case, like rg -S)
ais --json -s "ConfigError"       # force case-sensitive
ais --json -r "50[234]\s+error"   # treat each term as a regex
ais --json --no-subagents foo     # search primary transcripts only

# Print the shell command (`cd <cwd> && <resume-cmd>`) for the newest matching session
ais --no-tui --print-cmd "s3 per thread"
```

## JSON output schema (`ais --json`)

Results are sorted newest-first (`mtime_epoch_secs` descending):

```json
[
  {
    "harness": "claude | codex | grok | antigravity",
    "session_id": "<uuid>",
    "cwd": "/abs/path/to/checkout",
    "title": "Session title or first user prompt",
    "branch": "git-branch-or-null",
    "last_activity": "you: ... or ai: ... (omitted when identical to title)",
    "primary_path": "/abs/path/to/main/transcript.jsonl",
    "mtime_epoch_secs": 1700000000,
    "total_bytes": 1480000,
    "subagent_count": 3,
    "matched_in_subagent": false,
    "snippets": [
      {
        "term": "matched term",
        "text": "…surrounding human-readable transcript excerpt…",
        "is_subagent": false,
        "file_path": "/abs/path/to/file/where/term/matched.jsonl"
      }
    ]
  }
]
```

To inspect full conversation context after finding a session, read `primary_path` (or `snippets[].file_path` when `matched_in_subagent` is `true`).

## Resuming sessions & configuration

- Config lives at `~/.config/ais/config.toml` (generate a starter file with `ais --init-config`).
- By default, `shell = ["$SHELL", "-ic"]` (for zsh/bash) so shell aliases for harnesses expand automatically when resuming.
- Inside a Herdr terminal (`$HC_TERMINAL_ID` set), interactive resume opens a new tab in the same Herdr space via `herdr-app do tab.new` (with `hc run` + `hc attach` fallback). Override with `--herdr <auto|tab|split|in-place>` or `--in-place`.
- For non-interactive scripts or agents that only need the exact launch command, use `ais --no-tui --print-cmd <terms...>`.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_doc_covers_non_interactive_agent_usage() {
        assert!(SKILL_DOC.contains("--json"));
        assert!(SKILL_DOC.contains("--no-tui"));
        assert!(SKILL_DOC.contains("--print-cmd"));
        assert!(SKILL_DOC.contains("primary_path"));
    }
}
