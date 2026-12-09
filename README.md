# `ais` — AI Session Search

Fast, stateless CLI and TUI for searching and resuming AI coding harness sessions across all checkouts and harnesses, without maintaining any transcript copy or secondary index.

## Installation

Requires a Rust toolchain (Rust 1.85+ / edition 2024).

Install directly from GitHub:

```bash
cargo install --git https://github.com/megakid/ais
```

Or build and install from a local clone:

```bash
git clone https://github.com/megakid/ais.git
cd ais
cargo install --path .
```

Make sure `~/.cargo/bin` is on your `PATH`.

## Supported Harnesses

- **Claude Code** (`~/.claude/projects/` or `$CLAUDE_CONFIG_DIR/projects/`)
- **Codex** (`~/.codex/sessions/` and `archived_sessions/`, or `$CODEX_HOME`)
- **Grok** (`~/.grok/sessions/` or `$GROK_HOME/sessions/`)
- **Antigravity** (`~/.gemini/antigravity-cli/brain/` and `~/.gemini/antigravity/brain/`)

Subagent transcripts are automatically searched and rolled up to their parent resumable session (so a multi-term AND query where one term appears in the parent session and another in a subagent still matches and resumes the parent).

## Usage

```bash
# Search for sessions containing ALL terms/phrases (opens interactive TUI)
ais clickhouse "s3 per thread"

# Browse all recent sessions interactively (live search in TUI)
ais

# Filter by harness or checkout directory
ais -H claude,agy polymarket
ais --here "backfill"
ais -c my-app 503

# Non-interactive / scripting output (also automatic when piped)
ais --no-tui polymarket clickhouse
ais --json -n 5 polymarket
ais --no-tui --print-cmd polymarket
ais --skill                     # print an agent-readable usage manual and exit

# Control Herdr launch behaviour
ais --herdr tab polymarket      # open in a new tab in the current Herdr space
ais --herdr split polymarket    # open in a right split pane in Herdr
ais --in-place polymarket       # always replace the current terminal process
```

### TUI Keybindings

| Key | Action |
| --- | --- |
| `↑` / `↓`, `Ctrl-P` / `Ctrl-N`, or mouse click / wheel | Select session |
| `PageUp` / `PageDown` | Jump 10 sessions |
| `Shift-↑` / `Shift-↓`, `Ctrl-B` / `Ctrl-D`, or wheel over preview | Scroll preview pane |
| `Enter` or double-click | Resume selected session (opens a new tab in the same Herdr space when inside Herdr, else replaces current terminal) |
| `Ctrl-O` | Resume in-place in the current terminal (even when inside Herdr) |
| `Tab` | Cycle harness filter (`All → Claude → Codex → Grok → Agy`) |
| `Ctrl-H` | Toggle current directory (`--here`) filter |
| `Ctrl-Y` | Exit and print `cd <cwd> && <cmd>` |
| `Ctrl-U` | Clear search input |
| `Esc` / `Ctrl-C` | Quit |

Inside the TUI search bar, you can type quoted phrases (`"exact phrase"`) as well as unquoted inline filters like `h:claude` or `cwd:my-app`. Quote a literal prefix (`"h:claude"`) to search for it as plain text.

## Herdr (`hc` / `herdr-app`) Integration

When `ais` detects it is running inside a Herdr terminal or Herdr-hosted harness (`$HC_TERMINAL_ID` or Herdr.app), pressing `Enter` automatically:

1. Queries the current terminal's `herdr.space` label via `hc get --json $HC_TERMINAL_ID`.
2. Launches the resumed session in a new tab inside that **same Herdr space** via `herdr-app do tab.new`, rooted in the session's original checkout directory.
3. If `herdr-app` is unavailable (e.g. headless `hc` over SSH), falls back to `hc run --bg --no-parent --outlive-parent --keep` + `hc attach`, and finally to in-place `exec`.

Press `Ctrl-O` in the TUI or pass `--in-place` (or set `herdr = "in-place"` in config) to resume directly in the current terminal instead.

## Customizing Resume Commands & Shell Aliases

By default, when `$SHELL` is `zsh` or `bash`, `ais` executes resume commands via `$SHELL -ic` so your shell aliases (e.g. `claude`, `codex`, `agy`) expand automatically.

To customize commands, shell invocation, or Herdr mode, generate a starter config:

```bash
ais --init-config
```

This creates `~/.config/ais/config.toml`:

```toml
shell = ["zsh", "-ic"]
herdr = "auto"

[commands]
claude = "claude --resume {id}"
codex = "codex resume {id}"
grok = "grok --resume {id}"
antigravity = "agy --resume {id}"
```

Set `shell = ""` to execute commands directly without invoking a shell.
