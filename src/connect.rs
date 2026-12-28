//! Adding Thisbe to the settings of the agents people use.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use serde_json::{Map, Value, json};

use crate::sessions::Agent;
use crate::store::now;
use crate::workers::find;

const CLAUDE_EVENTS: [&str; 6] = [
    "SessionStart",
    "UserPromptSubmit",
    "PostToolUse",
    "PermissionRequest",
    "Stop",
    "SessionEnd",
];

/// The agents that Thisbe can be added to without editing settings by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Known {
    Antigravity,
    ClaudeCode,
    Codex,
    GeminiCli,
    Opencode,
}

/// How Thisbe is added to an agent.
pub enum Way {
    /// With hooks, which also report status.
    Hooks(Agent),
    Command(OwnCommand),
}

/// An agent's own command to add tools to itself.
pub struct OwnCommand {
    pub program: &'static str,
    /// What comes before the path to Thisbe. Doing it again replaces the old path.
    pub arguments: &'static [&'static str],
}

impl Known {
    pub const ALL: [Self; 5] = [
        Self::Antigravity,
        Self::ClaudeCode,
        Self::Codex,
        Self::GeminiCli,
        Self::Opencode,
    ];

    /// The name used in commands.
    pub fn id(self) -> &'static str {
        match self {
            Self::Antigravity => Agent::Antigravity.id(),
            Self::ClaudeCode => Agent::ClaudeCode.id(),
            Self::Codex => "codex",
            Self::GeminiCli => "gemini-cli",
            Self::Opencode => "opencode",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Antigravity => Agent::Antigravity.name(),
            Self::ClaudeCode => Agent::ClaudeCode.name(),
            Self::Codex => "Codex",
            Self::GeminiCli => "Gemini CLI",
            Self::Opencode => "OpenCode",
        }
    }

    pub fn way(self) -> Way {
        let (program, arguments): (_, &[_]) = match self {
            Self::Antigravity => return Way::Hooks(Agent::Antigravity),
            Self::ClaudeCode => return Way::Hooks(Agent::ClaudeCode),
            Self::Codex => ("codex", &["mcp", "add", "thisbe", "--"]),
            Self::GeminiCli => ("gemini", &["mcp", "add", "--scope", "user", "thisbe"]),
            Self::Opencode => ("opencode", &["mcp", "add", "thisbe", "--"]),
        };
        Way::Command(OwnCommand { program, arguments })
    }

    /// The files it may keep its own tools in.
    fn files(self) -> Result<Vec<PathBuf>> {
        let dirs = directories::BaseDirs::new().context("could not find your home folder")?;
        let moved = |name| {
            std::env::var_os(name)
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
        };
        Ok(match self {
            Self::Antigravity | Self::ClaudeCode => Vec::new(),
            Self::Codex => {
                let folder = moved("CODEX_HOME").unwrap_or_else(|| dirs.home_dir().join(".codex"));
                vec![folder.join("config.toml")]
            }
            Self::GeminiCli => vec![dirs.home_dir().join(".gemini/settings.json")],
            Self::Opencode => {
                let folder = moved("XDG_CONFIG_HOME").unwrap_or_else(|| dirs.home_dir().join(".config"));
                ["opencode.jsonc", "opencode.json", "config.json"]
                    .map(|name| folder.join("opencode").join(name))
                    .into()
            }
        })
    }

    /// Whether it seems to be used here, and whether Thisbe was added to it.
    pub fn look(self) -> Result<(bool, bool)> {
        let command = match self.way() {
            Way::Hooks(agent) => return look(agent),
            Way::Command(command) => command,
        };
        let files = self.files()?;
        let texts = files.iter().filter_map(|file| fs::read_to_string(file).ok());
        let added = texts.into_iter().any(|text| {
            // Not just the name, which can also be in the path of a project.
            let text: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            text.contains("[mcp_servers.thisbe]") || text.contains("\"thisbe\":{")
        });
        let used = files.iter().any(|file| file.exists()) || find(command.program).is_some();
        Ok((used, added))
    }

    /// Adds Thisbe to its settings. Returns what was done.
    pub fn install(self, program: &str) -> Result<Vec<String>> {
        let command = match self.way() {
            Way::Hooks(agent) => return install(agent, program),
            Way::Command(command) => command,
        };
        let worked = find(command.program).is_some_and(|own| {
            let mut run = Command::new(&own);
            run.args(command.arguments).args([program, "mcp"]);
            // Many are scripts that need a program next to them, which a background service doesn't know.
            let usual = std::env::var_os("PATH").unwrap_or_default();
            let beside = own.parent().map(Path::to_owned);
            if let Ok(path) = std::env::join_paths(beside.into_iter().chain(std::env::split_paths(&usual))) {
                run.env("PATH", path);
            }
            // Away from any project, so that none of its settings are changed.
            if let Some(dirs) = directories::BaseDirs::new() {
                run.current_dir(dirs.home_dir());
            }
            run.stdin(Stdio::null())
                .output()
                .is_ok_and(|output| output.status.success())
        });
        Ok(vec![if worked && self.look()?.1 {
            format!("Added the tools to {}", self.name())
        } else {
            let command = command.shown(program);
            format!("Could not add the tools. Run this yourself:\n\n    {command}")
        }])
    }
}

impl OwnCommand {
    /// As the person would type it.
    pub fn shown(&self, program: &str) -> String {
        format!("{} {} \"{program}\" mcp", self.program, self.arguments.join(" "))
    }
}

/// The folder with the agent's settings.
fn folder(agent: Agent) -> Result<PathBuf> {
    let dirs = directories::BaseDirs::new().context("could not find your home folder")?;
    Ok(match agent {
        Agent::ClaudeCode => {
            let folder = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty());
            folder.map_or_else(|| dirs.home_dir().join(".claude"), PathBuf::from)
        }
        Agent::Antigravity => dirs.home_dir().join(".gemini/config"),
    })
}

/// Whether the agent seems to be used here, and whether Thisbe was added to it.
fn look(agent: Agent) -> Result<(bool, bool)> {
    let folder = folder(agent)?;
    let hooks = match agent {
        Agent::ClaudeCode => "settings.json",
        Agent::Antigravity => "hooks.json",
    };
    let hooks = fs::read_to_string(folder.join(hooks)).unwrap_or_default();
    let added = hooks.contains("thisbe") && hooks.contains(agent.id());
    Ok((
        folder.exists() || (agent == Agent::ClaudeCode && find("claude").is_some()),
        added,
    ))
}

/// Adds Thisbe to the agent's settings. Returns what was done.
fn install(agent: Agent, program: &str) -> Result<Vec<String>> {
    let folder = folder(agent)?;
    if agent == Agent::Antigravity {
        return install_antigravity(&folder, program);
    }
    let mut changes = install_claude_hooks(&folder, program)?;
    // Claude Code changes the file with its tools often, so it has to do this itself.
    let own = find("claude").unwrap_or_else(|| "claude".into());
    let claude = |arguments: &[&str]| {
        let output = Command::new(&own).args(arguments).stdin(Stdio::null()).output();
        output.is_ok_and(|o| o.status.success())
    };
    claude(&["mcp", "remove", "--scope", "user", "thisbe"]);
    changes.push(
        if claude(&["mcp", "add", "--scope", "user", "thisbe", "--", program, "mcp"]) {
            "Added the tools to Claude Code".into()
        } else {
            let command = claude_tools(program);
            format!("Could not add the tools. Run this yourself:\n\n    {command}")
        },
    );
    Ok(changes)
}

pub fn claude_tools(program: &str) -> String {
    format!("claude mcp add --scope user thisbe -- \"{program}\" mcp")
}

/// The hooks to merge into Claude Code's `settings.json`.
pub fn claude_hooks(program: &str) -> Value {
    let group = json!([{"hooks": [
        {"type": "command", "command": program, "args": ["hook", "claude-code"], "timeout": 10}
    ]}]);
    let events: Map<_, _> = CLAUDE_EVENTS
        .map(|e| (e.to_owned(), group.clone()))
        .into_iter()
        .collect();
    json!({"hooks": events})
}

/// The server to merge into Antigravity's `mcp_config.json`.
pub fn antigravity_server(program: &str) -> Value {
    json!({"mcpServers": {"thisbe": {"command": program, "args": ["mcp"]}}})
}

/// The hooks to merge into Antigravity's `hooks.json`. Only tool events are grouped by a matcher:
/// Antigravity rejects the others if they are.
pub fn antigravity_hooks(program: &str) -> Value {
    let hook =
        json!({"type": "command", "command": format!("\"{program}\" hook antigravity"), "timeout": 10});
    json!({"thisbe": {
        "SessionStart": [hook], "PreInvocation": [hook], "Stop": [hook],
        "PostToolUse": [{"matcher": "*", "hooks": [hook]}],
    }})
}

/// Adds or updates Thisbe's hooks in Claude Code's folder, usually `~/.claude`.
pub fn install_claude_hooks(folder: &Path, program: &str) -> Result<Vec<String>> {
    let new = claude_hooks(program);
    let change = edit(&folder.join("settings.json"), |settings| {
        let hooks = object(settings, "hooks")?;
        for groups in hooks.values_mut() {
            remove_old_claude_hooks(groups);
        }
        for event in CLAUDE_EVENTS {
            let groups = hooks.entry(event).or_insert_with(|| json!([]));
            let groups = groups
                .as_array_mut()
                .with_context(|| format!("{event} is not a list"))?;
            groups.push(new["hooks"][event][0].clone());
        }
        Ok(())
    })?;
    Ok(vec![change])
}

/// Adds or updates Thisbe's hooks and tools in Antigravity's folder, usually `~/.gemini/config`.
pub fn install_antigravity(folder: &Path, program: &str) -> Result<Vec<String>> {
    let (server, hooks) = (antigravity_server(program), antigravity_hooks(program));
    let tools = edit(&folder.join("mcp_config.json"), |settings| {
        object(settings, "mcpServers")?.insert("thisbe".into(), server["mcpServers"]["thisbe"].clone());
        Ok(())
    })?;
    let hooks = edit(&folder.join("hooks.json"), |settings| {
        settings.insert("thisbe".into(), hooks["thisbe"].clone());
        Ok(())
    })?;
    Ok(vec![tools, hooks])
}

/// Removes hooks from an earlier install, which may have been in another place.
fn remove_old_claude_hooks(groups: &mut Value) {
    let Some(groups) = groups.as_array_mut() else {
        return;
    };
    groups.retain_mut(|group| {
        let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|hook| {
            let program = hook["command"].as_str().map(Path::new).and_then(Path::file_stem);
            !(program.is_some_and(|p| p == "thisbe")
                && hook["args"] == json!(["hook", Agent::ClaudeCode.id()]))
        });
        hooks.len() == before || !hooks.is_empty()
    });
}

fn object<'a>(settings: &'a mut Map<String, Value>, name: &str) -> Result<&'a mut Map<String, Value>> {
    let value = settings.entry(name).or_insert_with(|| json!({}));
    value
        .as_object_mut()
        .with_context(|| format!("{name:?} is not a group of settings"))
}

/// Changes a settings file that belongs to another program: keeps everything else in it, makes a
/// backup, and changes nothing if the file can't be understood. Returns what happened.
fn edit(file: &Path, change: impl FnOnce(&mut Map<String, Value>) -> Result<()>) -> Result<String> {
    // The file may be a link into someone's dotfiles, which must stay a link.
    let file = dunce::canonicalize(file).unwrap_or_else(|_| file.to_owned());
    let name = file.display();
    let old = match fs::read_to_string(&file) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("could not read {name}")),
    };
    let text = old.as_deref().unwrap_or_default();
    let mut settings: Map<String, Value> = match text.trim_start_matches('\u{feff}').trim() {
        "" => Map::new(),
        text => serde_json::from_str(text)
            .with_context(|| format!("{name} is not plain JSON, so nothing in it was changed"))?,
    };
    let before = settings.clone();
    change(&mut settings).with_context(|| format!("could not add to {name}"))?;
    if settings == before {
        return Ok(format!("{name} is already up to date"));
    }

    let folder = file.parent().context("the settings file has no folder")?;
    fs::create_dir_all(folder)?;
    let mut new = tempfile::NamedTempFile::new_in(folder)?;
    serde_json::to_writer_pretty(&mut new, &settings)?;
    new.write_all(b"\n")?;
    new.as_file().sync_all()?;
    let Some(old) = old else {
        new.persist(&file)?;
        return Ok(format!("Created {name}"));
    };
    fs::set_permissions(new.path(), fs::metadata(&file)?.permissions())?;
    let backup = back_up(&file)?;
    ensure!(
        fs::read_to_string(&file)? == old,
        "{name} changed meanwhile; try again"
    );
    new.persist(&file)?;
    Ok(format!(
        "Updated {name}\n  The old one is in {}",
        backup.display()
    ))
}

fn back_up(file: &Path) -> Result<PathBuf> {
    let name = file
        .file_name()
        .context("the settings file has no name")?
        .to_string_lossy();
    let mut backup = file.with_file_name(format!("{name}.backup-{}", now()));
    let mut count = 1;
    while backup.exists() {
        count += 1;
        backup = file.with_file_name(format!("{name}.backup-{}-{count}", now()));
    }
    fs::copy(file, &backup)?;
    Ok(backup)
}
