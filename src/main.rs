use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;

use ais::config::{Config, HerdrMode};
use ais::discovery::{DiscoveryRoots, discover_sessions};
use ais::harness::Harness;
use ais::launch::{HerdrEnv, format_shell_oneliner, resume_session};
use ais::matcher::{CaseMode, CompiledQuery, format_query_terms};
use ais::metadata::{format_relative_time, shorten_path};
use ais::search::{SearchFilter, execute_search, populate_snippets};
use ais::skill::SKILL_DOC;
use ais::tui::{TuiAction, TuiInitialState, run_tui};

#[derive(Debug, Parser)]
#[command(
    name = "ais",
    version,
    about = "Fast stateless search & resume for AI coding harness sessions (Claude Code, Codex, Grok, Antigravity)"
)]
struct Cli {
    /// Words or quoted phrases that a session must contain ALL of.
    /// Omit to browse and live-search all recent sessions.
    terms: Vec<String>,

    /// Filter by harness (repeatable or comma-separated: claude, codex, grok, antigravity).
    #[arg(short = 'H', long = "harness", value_delimiter = ',')]
    harnesses: Vec<Harness>,

    /// Filter to sessions whose checkout directory contains this substring (repeatable).
    #[arg(short = 'c', long = "cwd")]
    cwd: Vec<String>,

    /// Restrict to sessions under the current working directory.
    #[arg(long = "here")]
    here: bool,

    /// Case-insensitive search (default is smart-case, like ripgrep -S).
    #[arg(short = 'i', long = "ignore-case", conflicts_with = "case_sensitive")]
    ignore_case: bool,

    /// Case-sensitive search.
    #[arg(short = 's', long = "case-sensitive", conflicts_with = "ignore_case")]
    case_sensitive: bool,

    /// Treat search terms as regular expressions instead of literal strings.
    #[arg(short = 'r', long = "regex")]
    regex: bool,

    /// Skip scanning subagent transcripts (default: search subagents and roll matches up to parent).
    #[arg(long = "no-subagents")]
    no_subagents: bool,

    /// Print matching sessions to stdout instead of opening the interactive TUI.
    #[arg(short = 'l', long = "list", visible_alias = "no-tui")]
    no_tui: bool,

    /// Output matching sessions as JSON (implies --no-tui).
    #[arg(long = "json")]
    json: bool,

    /// Print the resume shell command instead of executing it.
    #[arg(long = "print-cmd")]
    print_cmd: bool,

    /// How to resume when inside Herdr: auto (default), tab, split, or in-place.
    #[arg(long = "herdr", conflicts_with = "in_place")]
    herdr: Option<HerdrMode>,

    /// Always resume in the current terminal process instead of opening a new Herdr tab.
    #[arg(long = "in-place")]
    in_place: bool,

    /// Limit number of results printed in non-TUI mode.
    #[arg(short = 'n', long = "limit")]
    limit: Option<usize>,

    /// Path to a custom config.toml (defaults to ~/.config/ais/config.toml).
    #[arg(long = "config")]
    config: Option<PathBuf>,

    /// Write a starter ~/.config/ais/config.toml and exit.
    #[arg(long = "init-config")]
    init_config: bool,

    /// Overwrite existing config file when used with --init-config.
    #[arg(long = "force")]
    force: bool,

    /// Print an agent-readable usage guide (skill manual) to stdout and exit.
    #[arg(long = "skill")]
    skill: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.skill {
        print!("{SKILL_DOC}");
        return Ok(());
    }

    if cli.init_config {
        return init_config(cli.config.as_deref(), cli.force);
    }

    let config = Config::load(cli.config.as_deref())?;
    let herdr_mode = if cli.in_place {
        HerdrMode::InPlace
    } else {
        cli.herdr.unwrap_or(config.herdr)
    };
    let herdr_env = HerdrEnv::detect();

    let case_mode = if cli.ignore_case {
        CaseMode::Ignore
    } else if cli.case_sensitive {
        CaseMode::Sensitive
    } else {
        CaseMode::Smart
    };

    let current_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let roots = DiscoveryRoots::from_env();
    let include_subagents = !cli.no_subagents;

    let interactive = !cli.no_tui
        && !cli.json
        && std::io::stdout().is_terminal()
        && std::io::stdin().is_terminal();

    if interactive {
        // Discover all harnesses so Tab switching inside the TUI works instantaneously.
        let targets = Arc::new(discover_sessions(&roots, &[], include_subagents));
        let initial = TuiInitialState {
            query: format_query_terms(&cli.terms),
            harnesses: cli.harnesses,
            cli_cwd_substrings: cli.cwd,
            here_mode: cli.here,
            current_dir,
            case_mode,
            use_regex: cli.regex,
            print_cmd_on_enter: cli.print_cmd,
            herdr_mode,
            herdr_env: herdr_env.clone(),
        };

        match run_tui(targets, &config, initial)? {
            TuiAction::Resume(selected) => {
                resume_session(
                    &config,
                    herdr_mode,
                    &herdr_env,
                    selected.harness,
                    &selected.session_id,
                    &selected.cwd,
                )?;
            }
            TuiAction::ResumeInPlace(selected) => {
                resume_session(
                    &config,
                    HerdrMode::InPlace,
                    &herdr_env,
                    selected.harness,
                    &selected.session_id,
                    &selected.cwd,
                )?;
            }
            TuiAction::PrintCommand(selected) => {
                println!(
                    "{}",
                    format_shell_oneliner(
                        &config,
                        selected.harness,
                        &selected.session_id,
                        &selected.cwd
                    )
                );
            }
            TuiAction::Quit => {}
        }
        return Ok(());
    }

    // Non-TUI / piped / JSON mode.
    let targets = discover_sessions(&roots, &cli.harnesses, include_subagents);
    let query = CompiledQuery::compile(&cli.terms, case_mode, cli.regex)?;
    let filter = SearchFilter::new(cli.harnesses, cli.cwd, cli.here.then_some(current_dir));
    let effective_limit = if cli.print_cmd && !cli.json {
        Some(1)
    } else {
        cli.limit
    };

    let mut outcome = execute_search(&targets, &query, &filter, None, None, effective_limit);

    if cli.json {
        for res in &mut outcome.results {
            populate_snippets(res);
        }
        println!("{}", serde_json::to_string_pretty(&outcome.results)?);
        return Ok(());
    }

    if cli.print_cmd {
        if let Some(first) = outcome.results.first() {
            println!(
                "{}",
                format_shell_oneliner(&config, first.harness, &first.session_id, &first.cwd)
            );
            return Ok(());
        }
        bail!("no matching sessions found");
    }

    for res in &outcome.results {
        let rel = format_relative_time(res.mtime);
        let sub = if res.matched_in_subagent {
            " [sub]"
        } else {
            ""
        };
        println!(
            "{:<11} {:>7}  {}  {}  {}{}",
            res.harness.name(),
            rel,
            res.session_id,
            shorten_path(&res.cwd),
            res.title,
            sub,
        );
    }

    Ok(())
}

fn init_config(override_path: Option<&Path>, force: bool) -> Result<()> {
    let path = match override_path {
        Some(p) => p.to_path_buf(),
        None => Config::default_path()
            .context("could not determine home directory for ~/.config/ais/config.toml")?,
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let mut file = if force {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
    } else {
        OpenOptions::new().write(true).create_new(true).open(&path)
    }
    .map_err(|err| {
        if err.kind() == ErrorKind::AlreadyExists {
            anyhow::anyhow!(
                "config file already exists at {} (pass --force to overwrite)",
                path.display()
            )
        } else {
            anyhow::Error::new(err).context(format!("failed to write {}", path.display()))
        }
    })?;

    file.write_all(Config::starter_toml().as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;
    println!("Wrote starter config to {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_config_handles_existing_and_force_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("ais.toml");
        init_config(Some(&cfg), false).unwrap();
        assert!(init_config(Some(&cfg), false).is_err());
        init_config(Some(&cfg), true).unwrap();
    }
}
