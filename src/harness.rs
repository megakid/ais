use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Codex,
    Grok,
    Antigravity,
}

impl Harness {
    pub const ALL: [Harness; 4] = [
        Harness::Claude,
        Harness::Codex,
        Harness::Grok,
        Harness::Antigravity,
    ];

    pub const fn badge(self) -> &'static str {
        match self {
            Harness::Claude => "CLAUDE",
            Harness::Codex => "CODEX",
            Harness::Grok => "GROK",
            Harness::Antigravity => "AGY",
        }
    }

    pub const fn tab_label(self) -> &'static str {
        match self {
            Harness::Claude => "Claude",
            Harness::Codex => "Codex",
            Harness::Grok => "Grok",
            Harness::Antigravity => "Agy",
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Grok => "grok",
            Harness::Antigravity => "antigravity",
        }
    }

    pub const fn default_command_template(self) -> &'static str {
        match self {
            Harness::Claude => "claude --resume {id}",
            Harness::Codex => "codex resume {id}",
            Harness::Grok => "grok --resume {id}",
            Harness::Antigravity => "agy --resume {id}",
        }
    }
}

impl fmt::Display for Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Harness {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claudecode" | "cc" => Ok(Harness::Claude),
            "codex" | "cx" | "co" => Ok(Harness::Codex),
            "grok" | "gk" => Ok(Harness::Grok),
            "antigravity" | "agy" | "ag" => Ok(Harness::Antigravity),
            other => Err(format!(
                "unknown harness '{other}' (expected: claude, codex, grok, antigravity)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_harness_aliases() {
        assert_eq!("cc".parse::<Harness>(), Ok(Harness::Claude));
        assert_eq!("CLAUDE".parse::<Harness>(), Ok(Harness::Claude));
        assert_eq!("cx".parse::<Harness>(), Ok(Harness::Codex));
        assert_eq!("grok".parse::<Harness>(), Ok(Harness::Grok));
        assert_eq!("agy".parse::<Harness>(), Ok(Harness::Antigravity));
        assert!("unknown".parse::<Harness>().is_err());
    }
}
