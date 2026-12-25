use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEvent {
    Probe,
    Hit(String),
    Miss(String),
    ForkHit(String),
    ScriptHit(String),
    ScriptMiss(String),
    Private { crate_name: String, reason: String },
    Unleased { crate_name: String, reason: String },
}

impl RunEvent {
    pub fn encode(&self) -> String {
        match self {
            Self::Probe => "probe".to_string(),
            Self::Hit(name) => format!("hit {name}"),
            Self::Miss(name) => format!("miss {name}"),
            Self::ForkHit(name) => format!("fork-hit {name}"),
            Self::ScriptHit(name) => format!("script-hit {name}"),
            Self::ScriptMiss(name) => format!("script-miss {name}"),
            Self::Private { crate_name, reason } => {
                format!("private {crate_name} {}", single_line(reason))
            }
            Self::Unleased { crate_name, reason } => {
                format!("unleased {crate_name} {}", single_line(reason))
            }
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        if line == "probe" {
            return Some(Self::Probe);
        }
        let (tag, rest) = line.split_once(' ')?;
        let (name, reason) = rest.split_once(' ').unwrap_or((rest, ""));
        if name.is_empty() {
            return None;
        }
        let crate_name = name.to_string();
        let reason = reason.to_string();
        match tag {
            "private" => Some(Self::Private { crate_name, reason }),
            "unleased" => Some(Self::Unleased { crate_name, reason }),
            _ if !reason.is_empty() => None,
            "hit" => Some(Self::Hit(crate_name)),
            "miss" => Some(Self::Miss(crate_name)),
            "fork-hit" => Some(Self::ForkHit(crate_name)),
            "script-hit" => Some(Self::ScriptHit(crate_name)),
            "script-miss" => Some(Self::ScriptMiss(crate_name)),
            _ => None,
        }
    }

    pub fn append(&self, log: &Path) -> io::Result<()> {
        let mut line = self.encode();
        line.push('\n');
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)?
            .write_all(line.as_bytes())
    }
}

fn single_line(reason: &str) -> String {
    reason.replace(['\r', '\n'], " ")
}
