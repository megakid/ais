use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::harness::Harness;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HerdrMode {
    /// Open a new tab in the current Herdr space when running inside Herdr; exec in-place otherwise.
    #[default]
    Auto,
    /// Open a new tab in the current (or active) Herdr space.
    Tab,
    /// Open a split pane to the right in Herdr.
    Split,
    /// Replace the current terminal process directly (ignore Herdr).
    #[serde(alias = "inplace", alias = "off", alias = "none")]
    InPlace,
}

impl FromStr for HerdrMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "tab" => Ok(Self::Tab),
            "split" => Ok(Self::Split),
            "in-place" | "inplace" | "off" | "none" => Ok(Self::InPlace),
            other => Err(format!(
                "unknown herdr mode '{other}' (expected: auto, tab, split, in-place)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellWrapper {
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub shell: Option<ShellWrapper>,
    pub herdr: HerdrMode,
    pub commands: HarnessCommands,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct HarnessCommands {
    pub claude: String,
    pub codex: String,
    pub grok: String,
    pub antigravity: String,
}

impl Default for HarnessCommands {
    fn default() -> Self {
        Self {
            claude: Harness::Claude.default_command_template().to_owned(),
            codex: Harness::Codex.default_command_template().to_owned(),
            grok: Harness::Grok.default_command_template().to_owned(),
            antigravity: Harness::Antigravity.default_command_template().to_owned(),
        }
    }
}

impl HarnessCommands {
    fn template_for(&self, harness: Harness) -> &str {
        match harness {
            Harness::Claude => &self.claude,
            Harness::Codex => &self.codex,
            Harness::Grok => &self.grok,
            Harness::Antigravity => &self.antigravity,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchSpec {
    Shell {
        program: String,
        args: Vec<String>,
        command: String,
    },
    Direct {
        program: String,
        args: Vec<String>,
    },
}

impl LaunchSpec {
    /// Returns the complete argv vector (program + arguments) suitable for `exec` or `herdr-app`/`hc`.
    pub fn into_argv(self) -> Vec<String> {
        match self {
            LaunchSpec::Shell {
                program,
                mut args,
                command,
            } => {
                let mut argv = Vec::with_capacity(args.len() + 2);
                argv.push(program);
                argv.append(&mut args);
                argv.push(command);
                argv
            }
            LaunchSpec::Direct { program, mut args } => {
                let mut argv = Vec::with_capacity(args.len() + 1);
                argv.push(program);
                argv.append(&mut args);
                argv
            }
        }
    }
}

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        // Prefer ~/.config/ais/config.toml on macOS and Linux for consistency with CLI dotfiles.
        dirs::home_dir().map(|home| home.join(".config").join("ais").join("config.toml"))
    }

    pub fn load(override_path: Option<&Path>) -> Result<Self> {
        let mut cfg = Self::default_with_env();

        let (path, explicit) = match override_path {
            Some(p) => (p.to_path_buf(), true),
            None => match Self::default_path() {
                Some(p) => (p, false),
                None => return Ok(cfg),
            },
        };

        let raw = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) if err.kind() == ErrorKind::NotFound && !explicit => return Ok(cfg),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("failed to read config file {}", path.display()));
            }
        };

        let file: RawConfig = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML config {}", path.display()))?;

        if let Some(shell) = file.shell {
            cfg.shell = shell
                .into_wrapper()
                .with_context(|| format!("invalid `shell` in {}", path.display()))?;
        }
        if let Some(herdr) = file.herdr {
            cfg.herdr = herdr;
        }
        cfg.commands = file.commands;

        Ok(cfg)
    }

    pub fn build_launch(
        &self,
        harness: Harness,
        session_id: &str,
        cwd: &Path,
    ) -> Result<LaunchSpec> {
        let template = self.commands.template_for(harness);
        if template.trim().is_empty() {
            bail!("empty command template for harness {harness}");
        }
        let cwd_str = cwd.to_string_lossy();

        if let Some(shell) = &self.shell {
            let safe_id = shell_quote(session_id);
            let safe_cwd = shell_quote(&cwd_str);
            let command = substitute_placeholders(template, &safe_id, &safe_cwd);
            Ok(LaunchSpec::Shell {
                program: shell.program.clone(),
                args: shell.args.clone(),
                command,
            })
        } else {
            let parts = split_shell_words(template)?;
            let Some((raw_program, rest)) = parts.split_first() else {
                bail!("empty command template for harness {harness}");
            };
            let program = substitute_placeholders(raw_program, session_id, &cwd_str);
            if program.is_empty() {
                bail!("empty executable in command template for harness {harness}");
            }
            let args = rest
                .iter()
                .map(|part| substitute_placeholders(part, session_id, &cwd_str))
                .collect();
            Ok(LaunchSpec::Direct { program, args })
        }
    }

    pub fn resume_command(&self, harness: Harness, session_id: &str, cwd: &Path) -> String {
        let template = self.commands.template_for(harness);
        let safe_id = shell_quote(session_id);
        let safe_cwd = shell_quote(&cwd.to_string_lossy());
        substitute_placeholders(template, &safe_id, &safe_cwd)
    }

    pub fn starter_toml() -> &'static str {
        r#"# ais configuration (~/.config/ais/config.toml)
#
# `shell` controls how resume commands are executed.
# Using ["zsh", "-ic"] ensures your ~/.zshrc aliases (e.g. claude, codex, agy)
# expand automatically when launching a resumed session.
# Set `shell = ""` to execute commands directly without a shell.
shell = ["zsh", "-ic"]

# How to resume when invoked inside a Herdr terminal ($HC_TERMINAL_ID set):
#   "auto"     - open a new tab in the same Herdr space via herdr-app (fallback: hc / in-place)
#   "tab"      - always open a new Herdr tab
#   "split"    - open a right pane split in Herdr
#   "in-place" - replace the current terminal process directly (ignore Herdr)
herdr = "auto"

[commands]
# Available placeholders:
#   {id}  - session / conversation UUID
#   {cwd} - session working directory
# Note: when resuming Codex inside Herdr (hc), pass `--no-daemon` if you want
# Codex's child commands to stay inside the Herdr terminal.
claude = "claude --resume {id}"
codex = "codex resume {id}"
grok = "grok --resume {id}"
antigravity = "agy --resume {id}"
"#
    }

    fn default_with_env() -> Self {
        Self {
            shell: detect_default_shell(),
            herdr: HerdrMode::Auto,
            commands: HarnessCommands::default(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawConfig {
    shell: Option<RawShell>,
    herdr: Option<HerdrMode>,
    #[serde(default)]
    commands: HarnessCommands,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawShell {
    String(String),
    List(Vec<String>),
}

impl RawShell {
    fn into_wrapper(self) -> Result<Option<ShellWrapper>> {
        let parts = match self {
            RawShell::String(s) => split_shell_words(&s)?,
            RawShell::List(list) => list,
        };
        let Some((program, rest)) = parts.split_first() else {
            return Ok(None);
        };
        if program.trim().is_empty() {
            bail!("shell program cannot be empty");
        }
        Ok(Some(ShellWrapper {
            program: program.clone(),
            args: rest.to_vec(),
        }))
    }
}

fn detect_default_shell() -> Option<ShellWrapper> {
    let shell = std::env::var("SHELL").ok()?;
    let name = Path::new(&shell).file_name()?.to_str()?;
    match name {
        "zsh" | "bash" => Some(ShellWrapper {
            program: shell,
            args: vec!["-ic".to_owned()],
        }),
        _ => None,
    }
}

pub fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':' | b'@' | b'+')
        })
    {
        return value.to_owned();
    }
    let escaped = value.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// Single-pass placeholder substitution so values containing `{cwd}` or `{id}` are never re-expanded.
fn substitute_placeholders(template: &str, id: &str, cwd: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(brace) = rest.find('{') {
        out.push_str(&rest[..brace]);
        rest = &rest[brace..];
        if let Some(after) = rest.strip_prefix("{id}") {
            out.push_str(id);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{cwd}") {
            out.push_str(cwd);
            rest = after;
        } else {
            out.push('{');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

#[derive(Clone, Copy)]
enum Quote {
    Single,
    Double,
}

fn split_shell_words(input: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<Quote> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(Quote::Single) => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some(Quote::Double) => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(&next) = chars.peek()
                        && matches!(next, '"' | '\\' | '$' | '`')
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
                '\'' => {
                    quote = Some(Quote::Single);
                    in_token = true;
                }
                '"' => {
                    quote = Some(Quote::Double);
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        words.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                c => {
                    in_token = true;
                    current.push(c);
                }
            },
        }
    }

    if quote.is_some() {
        bail!("unterminated quote in command: {input}");
    }
    if in_token {
        words.push(current);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quotes_only_when_needed() {
        assert_eq!(
            shell_quote("68c1cd26-53a4-488b-a0f6-32ab33b700c3"),
            "68c1cd26-53a4-488b-a0f6-32ab33b700c3"
        );
        assert_eq!(shell_quote("/Users/me/my repo"), "'/Users/me/my repo'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn builds_shell_and_direct_launch_specs() {
        let cfg = Config {
            shell: Some(ShellWrapper {
                program: "zsh".into(),
                args: vec!["-ic".into()],
            }),
            herdr: HerdrMode::Auto,
            commands: HarnessCommands {
                claude: "my-claude --resume {id}".into(),
                ..HarnessCommands::default()
            },
        };
        let spec = cfg
            .build_launch(Harness::Claude, "abc-123", Path::new("/tmp/repo"))
            .unwrap();
        assert_eq!(
            spec,
            LaunchSpec::Shell {
                program: "zsh".into(),
                args: vec!["-ic".into()],
                command: "my-claude --resume abc-123".into(),
            }
        );

        let direct_cfg = Config {
            shell: None,
            herdr: HerdrMode::InPlace,
            commands: HarnessCommands::default(),
        };
        let spec = direct_cfg
            .build_launch(Harness::Codex, "abc-123", Path::new("/tmp/repo"))
            .unwrap();
        assert_eq!(
            spec,
            LaunchSpec::Direct {
                program: "codex".into(),
                args: vec!["resume".into(), "abc-123".into()],
            }
        );
    }

    #[test]
    fn single_pass_substitution_avoids_double_expansion() {
        assert_eq!(
            substitute_placeholders("cmd {id} --cwd {cwd}", "x{cwd}y", "/tmp/repo"),
            "cmd x{cwd}y --cwd /tmp/repo"
        );
    }

    #[test]
    fn loads_partial_toml_and_validates_shell() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(
            &path,
            "shell = '\"/path with spaces/zsh\" -ic'\nherdr = 'split'\n[commands]\nclaude = 'my-claude --resume {id}'\n",
        )
        .unwrap();

        let cfg = Config::load(Some(&path)).unwrap();
        assert_eq!(
            cfg.shell,
            Some(ShellWrapper {
                program: "/path with spaces/zsh".into(),
                args: vec!["-ic".into()],
            })
        );
        assert_eq!(cfg.herdr, HerdrMode::Split);
        assert_eq!(cfg.commands.claude, "my-claude --resume {id}");
        assert_eq!(
            cfg.commands.codex,
            Harness::Codex.default_command_template()
        );

        let bad = tmp.path().join("bad.toml");
        fs::write(&bad, "shell = [\"\"]\n").unwrap();
        assert!(Config::load(Some(&bad)).is_err());

        let missing = tmp.path().join("missing.toml");
        assert!(Config::load(Some(&missing)).is_err());
    }

    #[test]
    fn rejects_empty_command_template_in_both_modes() {
        let mut cfg = Config {
            shell: Some(ShellWrapper {
                program: "zsh".into(),
                args: vec!["-ic".into()],
            }),
            herdr: HerdrMode::Auto,
            commands: HarnessCommands {
                claude: "   ".into(),
                ..HarnessCommands::default()
            },
        };
        assert!(
            cfg.build_launch(Harness::Claude, "id", Path::new("/tmp"))
                .is_err()
        );
        cfg.shell = None;
        assert!(
            cfg.build_launch(Harness::Claude, "id", Path::new("/tmp"))
                .is_err()
        );
    }
}
