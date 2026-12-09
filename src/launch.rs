use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config::{Config, HerdrMode, LaunchSpec, shell_quote};
use crate::harness::Harness;

/// Detects whether `ais` was invoked inside a Herdr terminal or Herdr-hosted agent harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HerdrEnv {
    pub terminal_id: Option<String>,
    pub in_herdr_app: bool,
}

impl HerdrEnv {
    pub fn detect() -> Self {
        let terminal_id = std::env::var("HC_TERMINAL_ID")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let in_herdr_app = std::env::var("__CFBundleIdentifier")
            .ok()
            .is_some_and(|v| v == "dev.herdr.app");
        Self {
            terminal_id,
            in_herdr_app,
        }
    }

    pub fn is_active(&self) -> bool {
        self.terminal_id.is_some() || self.in_herdr_app
    }
}

/// Resolves the effective launch strategy from config/CLI mode and current Herdr environment.
pub fn resolve_effective_mode(mode: HerdrMode, env: &HerdrEnv) -> HerdrMode {
    match mode {
        HerdrMode::Auto if env.is_active() => HerdrMode::Tab,
        HerdrMode::Auto => HerdrMode::InPlace,
        other => other,
    }
}

pub fn describe_resume_action(mode: HerdrMode, env: &HerdrEnv) -> &'static str {
    match resolve_effective_mode(mode, env) {
        HerdrMode::Tab => "herdr tab",
        HerdrMode::Split => "herdr split",
        HerdrMode::InPlace | HerdrMode::Auto => "resume",
    }
}

/// Formats a copy-pasteable shell one-liner that switches to the session cwd and resumes it.
pub fn format_shell_oneliner(
    config: &Config,
    harness: Harness,
    session_id: &str,
    cwd: &Path,
) -> String {
    let cmd = config.resume_command(harness, session_id, cwd);
    let quoted_cwd = shell_quote(&cwd.to_string_lossy());
    format!("cd {quoted_cwd} && {cmd}")
}

/// Resumes the selected session in its original checkout directory using the resolved Herdr/in-place mode.
pub fn resume_session(
    config: &Config,
    mode: HerdrMode,
    env: &HerdrEnv,
    harness: Harness,
    session_id: &str,
    cwd: &Path,
) -> Result<()> {
    let target_dir = resolve_target_dir(cwd);
    let spec = config.build_launch(harness, session_id, &target_dir)?;

    match resolve_effective_mode(mode, env) {
        HerdrMode::Tab => {
            let argv = spec.clone().into_argv();
            let space = env.terminal_id.as_deref().and_then(query_herdr_space);
            if launch_herdr_tab(space.as_deref(), &target_dir, &argv).is_ok() {
                return Ok(());
            }
            if env.terminal_id.is_some()
                && launch_hc_and_attach(space.as_deref(), &target_dir, &argv).is_ok()
            {
                return Ok(());
            }
            eprintln!("ais: warning: could not open Herdr tab; resuming in current terminal");
            exec_in_place(spec, harness, session_id, &target_dir)
        }
        HerdrMode::Split => {
            let argv = spec.clone().into_argv();
            if launch_herdr_split(&target_dir, &argv).is_ok() {
                return Ok(());
            }
            let space = env.terminal_id.as_deref().and_then(query_herdr_space);
            if launch_herdr_tab(space.as_deref(), &target_dir, &argv).is_ok() {
                return Ok(());
            }
            eprintln!("ais: warning: could not open Herdr split; resuming in current terminal");
            exec_in_place(spec, harness, session_id, &target_dir)
        }
        HerdrMode::InPlace | HerdrMode::Auto => {
            exec_in_place(spec, harness, session_id, &target_dir)
        }
    }
}

fn resolve_target_dir(cwd: &Path) -> std::path::PathBuf {
    if cwd.is_dir() {
        cwd.to_path_buf()
    } else {
        eprintln!(
            "ais: warning: session directory {} no longer exists; resuming from current directory",
            cwd.display()
        );
        std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf())
    }
}

#[derive(Deserialize)]
struct HcTerminalInfo {
    labels: Option<std::collections::HashMap<String, String>>,
}

#[derive(Deserialize)]
struct HcRunOutput {
    address: Option<String>,
}

fn query_herdr_space(terminal_id: &str) -> Option<String> {
    let output = Command::new("hc")
        .args(["get", "--json", terminal_id])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let info: HcTerminalInfo = serde_json::from_slice(&output.stdout).ok()?;
    info.labels
        .and_then(|mut l| l.remove("herdr.space"))
        .filter(|s| !s.is_empty())
}

fn build_herdr_tab_payload(
    space: Option<&str>,
    folder: &Path,
    argv: &[String],
) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    if let Some(sp) = space {
        obj.insert("space".to_owned(), serde_json::Value::String(sp.to_owned()));
    }
    obj.insert(
        "folder".to_owned(),
        serde_json::Value::String(folder.to_string_lossy().into_owned()),
    );
    obj.insert(
        "argv".to_owned(),
        serde_json::Value::Array(
            argv.iter()
                .map(|a| serde_json::Value::String(a.clone()))
                .collect(),
        ),
    );
    serde_json::Value::Object(obj)
}

fn launch_herdr_tab(space: Option<&str>, folder: &Path, argv: &[String]) -> Result<()> {
    let payload = build_herdr_tab_payload(space, folder, argv);
    run_herdr_app_do("tab.new", &payload)
}

fn launch_herdr_split(folder: &Path, argv: &[String]) -> Result<()> {
    let payload = serde_json::json!({
        "folder": folder.to_string_lossy(),
        "argv": argv,
        "place": "right",
    });
    run_herdr_app_do("terminal.open", &payload)
}

fn run_herdr_app_do(command: &str, payload: &serde_json::Value) -> Result<()> {
    let status = Command::new("herdr-app")
        .args(["do", command, &payload.to_string()])
        .status()
        .with_context(|| format!("failed to invoke herdr-app do {command}"))?;
    if !status.success() {
        bail!("herdr-app do {command} exited with {status}");
    }
    Ok(())
}

/// Fallback when running inside headless `hc` without a running Herdr GUI window:
/// starts a persistent sibling terminal in `hc` and attaches to it.
fn launch_hc_and_attach(space: Option<&str>, folder: &Path, argv: &[String]) -> Result<()> {
    let mut cmd = Command::new("hc");
    cmd.args([
        "run",
        "--json",
        "--bg",
        "--no-parent",
        "--outlive-parent",
        "--keep",
        "--cwd",
    ]);
    cmd.arg(folder);
    if let Some(sp) = space {
        cmd.arg("--label").arg(format!("herdr.space={sp}"));
    }
    cmd.arg("--").args(argv);

    let output = cmd.output().context("failed to run hc")?;
    if !output.status.success() {
        bail!("hc run exited with {}", output.status);
    }
    let parsed: HcRunOutput =
        serde_json::from_slice(&output.stdout).context("unexpected JSON from hc run")?;
    let Some(address) = parsed.address.filter(|s| !s.is_empty()) else {
        bail!("hc run did not return a terminal address");
    };

    let mut attach = Command::new("hc");
    attach.args(["attach", &address]);
    exec_command(attach, &format!("hc attach {address}"))
}

fn exec_in_place(
    spec: LaunchSpec,
    harness: Harness,
    session_id: &str,
    target_dir: &Path,
) -> Result<()> {
    let mut command = match spec {
        LaunchSpec::Shell {
            program,
            args,
            command: cmd,
        } => {
            let mut c = Command::new(program);
            c.args(args);
            c.arg(cmd);
            c
        }
        LaunchSpec::Direct { program, args } => {
            let mut c = Command::new(program);
            c.args(args);
            c
        }
    };
    command.current_dir(target_dir);
    exec_command(
        command,
        &format!("{harness} session {session_id} in {}", target_dir.display()),
    )
}

fn exec_command(mut command: Command, description: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = command.exec();
        Err(err).with_context(|| format!("failed to exec {description}"))
    }

    #[cfg(not(unix))]
    {
        let status = command
            .status()
            .with_context(|| format!("failed to launch {description}"))?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_herdr_auto_mode_from_env() {
        let inside = HerdrEnv {
            terminal_id: Some("t4d".into()),
            in_herdr_app: true,
        };
        let outside = HerdrEnv {
            terminal_id: None,
            in_herdr_app: false,
        };
        assert_eq!(
            resolve_effective_mode(HerdrMode::Auto, &inside),
            HerdrMode::Tab
        );
        assert_eq!(
            resolve_effective_mode(HerdrMode::Auto, &outside),
            HerdrMode::InPlace
        );
        assert_eq!(
            resolve_effective_mode(HerdrMode::InPlace, &inside),
            HerdrMode::InPlace
        );
        assert_eq!(
            resolve_effective_mode(HerdrMode::Split, &outside),
            HerdrMode::Split
        );
    }

    #[test]
    fn builds_herdr_tab_payload_with_optional_space() {
        let argv = vec!["zsh".into(), "-ic".into(), "claude --resume abc".into()];
        let with_space = build_herdr_tab_payload(Some("sp123"), Path::new("/tmp/repo"), &argv);
        assert_eq!(with_space["space"], "sp123");
        assert_eq!(with_space["folder"], "/tmp/repo");
        assert_eq!(with_space["argv"][2], "claude --resume abc");

        let no_space = build_herdr_tab_payload(None, Path::new("/tmp/repo"), &argv);
        assert!(no_space.get("space").is_none());
    }
}
