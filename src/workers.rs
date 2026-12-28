//! Agents that Thisbe can start in the background to work on a task.
//!
//! Any program will do that takes a task and works on it without questions. Everything that differs
//! between vendors is in [`KNOWN`]. An agent may only work on tasks that were allowed in advance if it is
//! listed there with limits that were tried and hold.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::status::clean_line;
use crate::tasks::Level;

/// Where the task goes in a command. Without it, the agent gets the task as standard input.
const TASK: &str = "{task}";

/// The agent the person chose. Part of the approved settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worker {
    /// The id of a [`Known`] agent, or nothing for a command that the person wrote.
    pub known: Option<String>,
    /// The program and its own arguments.
    pub command: Vec<String>,
}

/// What Thisbe knows about one vendor's agent.
struct Known {
    id: &'static str,
    name: &'static str,
    program: &'static str,
    arguments: &'static [&'static str],
    /// Added so that it can only read and change files in the current folder.
    limits: Option<&'static [&'static str]>,
    /// Must be in its help text, because an older version would ignore the limits or fail.
    needs: &'static [&'static str],
    /// What it says at the end, or why it failed, from the JSON it prints.
    read: fn(&Value) -> Result<&str, &str>,
}

const KNOWN: [Known; 2] = [
    Known {
        id: "antigravity",
        name: "Antigravity",
        program: "agy",
        arguments: &["--output-format", "json", "-p", TASK],
        // Its limits held in a first test (scripts/try-antigravity.sh). Not yet tried: whether it can get
        // around them by writing its own settings into the project.
        limits: None,
        needs: &[],
        read: |answer| {
            let text = answer["response"].as_str().unwrap_or_default();
            match answer["status"].as_str() {
                Some("SUCCESS") if !text.is_empty() => Ok(text),
                // It stops without a word at the first thing it would have to ask about.
                Some("SUCCESS") => Err("it needed a permission that nobody was there to give"),
                _ => Err(text),
            }
        },
    },
    Known {
        id: "claude-code",
        name: "Claude Code",
        program: "claude",
        arguments: &["--print", "--output-format", "json"],
        limits: Some(&[
            // Ignores the person's settings, hooks and tools, and keeps to the folder.
            "--restricted",
            "--strict-mcp-config",
            "--permission-mode",
            "acceptEdits",
            "--no-session-persistence",
            "--tools",
            "Read,Edit,Write,Glob,Grep",
        ]),
        needs: &["--restricted", "--strict-mcp-config"],
        read: |answer| {
            let text = answer["result"].as_str().unwrap_or_default();
            if answer["is_error"] == false {
                Ok(text)
            } else {
                Err(text)
            }
        },
    },
];

fn known(id: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|known| known.id == id)
}

/// The known agents on this computer: id, name and program.
pub fn found() -> Vec<(&'static str, &'static str, PathBuf)> {
    let found = |known: &Known| Some((known.id, known.name, find(known.program)?));
    KNOWN.iter().filter_map(found).collect()
}

/// Looks where programs usually are, because the background service has a short `PATH`.
pub fn find(program: &str) -> Option<PathBuf> {
    let name = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_owned());
    // Where installers and package managers put them.
    let own = [
        ".local/bin",
        ".opencode/bin",
        ".bun/bin",
        ".volta/bin",
        ".npm-global/bin",
    ];
    let own = home.iter().flat_map(|home| own.map(|folder| home.join(folder)));
    let node = home.iter().map(|home| home.join(".nvm/versions/node"));
    let node = node.filter_map(|folder| std::fs::read_dir(folder).ok()).flatten();
    let node = node.flatten().map(|version| version.path().join("bin"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let usual = ["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from);
    let mut folders = own.chain(std::env::split_paths(&path)).chain(usual).chain(node);
    folders.find_map(|folder| Some(folder.join(&name)).filter(|file| file.is_absolute() && file.is_file()))
}

impl Worker {
    /// A known agent, if it is on this computer and new enough to be limited.
    pub fn known(id: &str) -> Result<Self> {
        let known = known(id).context("choose an agent")?;
        let program = find(known.program).with_context(|| format!("{} was not found", known.name))?;
        Self::known_at(id, &program)
    }

    pub fn known_at(id: &str, program: &Path) -> Result<Self> {
        let known = known(id).context("choose an agent")?;
        if !known.needs.is_empty() {
            let output = Command::new(program).arg("--help").stdin(Stdio::null()).output();
            let output = output.with_context(|| format!("could not run {}", program.display()))?;
            let help = String::from_utf8_lossy(&output.stdout);
            ensure!(
                known.needs.iter().all(|flag| help.contains(flag)),
                "{} is too old to limit what a task may do; update it first",
                known.name
            );
        }
        let program = program.to_str().context("its path is not valid text")?;
        Ok(Worker {
            known: Some(id.to_owned()),
            command: vec![program.to_owned()],
        })
    }

    /// Any other agent, from the command the person would type.
    pub fn other(command: &str) -> Result<Self> {
        let command = split(&clean_line("the command", command, 500)?)?;
        let program = Path::new(command.first().context("write the agent's command")?);
        let there = if program.is_absolute() {
            program.is_file()
        } else {
            find(&program.to_string_lossy()).is_some()
        };
        ensure!(there, "the program {} was not found", program.display());
        Ok(Worker { known: None, command })
    }

    pub fn name(&self) -> String {
        match self.details() {
            Some(known) => known.name.into(),
            None => {
                let program = self.command.first().map(Path::new).and_then(Path::file_stem);
                program.unwrap_or_default().to_string_lossy().into_owned()
            }
        }
    }

    /// Whether Thisbe can keep it to the files of one project.
    pub fn can_be_limited(&self) -> bool {
        self.details().is_some_and(|known| known.limits.is_some())
    }

    fn details(&self) -> Option<&'static Known> {
        self.known.as_deref().and_then(known)
    }

    /// The command for this task, and what to write to its standard input.
    pub(crate) fn start(&self, level: Level, task: &str) -> Result<(Command, String)> {
        let mut words = self.command.iter();
        let program = Path::new(words.next().context("no agent was chosen")?);
        let program = match program.is_absolute() {
            true => program.to_owned(),
            false => {
                let name = program.to_string_lossy();
                find(&name).with_context(|| format!("the program {name} was not found"))?
            }
        };
        let own = self.details().map(|known| known.arguments).unwrap_or_default();
        let limits: &[&str] = match level {
            Level::Edit => {
                let limits = self.details().and_then(|known| known.limits);
                limits.context("this agent can't be limited, so it can't work on this")?
            }
            Level::Full | Level::Session => &[],
        };
        let all = words.map(String::as_str).chain(own.iter().chain(limits).copied());
        let all: Vec<&str> = all.collect();
        let as_argument = all.iter().any(|word| word.contains(TASK));
        let mut command = Command::new(program);
        command.args(all.iter().map(|word| OsString::from(word.replace(TASK, task))));
        Ok((
            command,
            if as_argument {
                String::new()
            } else {
                task.to_owned()
            },
        ))
    }

    /// What it reported, or why it failed.
    pub(crate) fn read(&self, output: &[u8]) -> Result<String, String> {
        match self.details() {
            Some(known) => {
                let answer: Value = serde_json::from_slice(output).unwrap_or_default();
                (known.read)(&answer).map(Into::into).map_err(Into::into)
            }
            None => Ok(String::from_utf8_lossy(output).into_owned()),
        }
    }
}

/// Splits a command at spaces, except in quotes. No shell is involved, so nothing else is special.
fn split(text: &str) -> Result<Vec<String>> {
    let (mut words, mut word, mut quote) = (Vec::new(), None::<String>, None);
    for c in text.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            None if c == ' ' => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    ensure!(quote.is_none(), "a quote is missing in the command");
    words.extend(word);
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_is_always_one_argument() {
        let program = std::env::current_exe().unwrap();
        let program = program.to_str().unwrap();
        let task = "a \"b\" $(touch x); --flag";
        let worker = Worker::other(&format!("'{program}' run  \"two words\" '' -p {{task}}")).unwrap();
        let (command, input) = worker.start(Level::Full, task).unwrap();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["run", "two words", "", "-p", task]
        );
        assert_eq!(input, "");
        let (_, input) = Worker::other(&format!("\"{program}\""))
            .unwrap()
            .start(Level::Full, task)
            .unwrap();
        assert_eq!(input, task);
        assert!(Worker::other("'unfinished").is_err() && Worker::other("no-such-agent-here").is_err());
    }

    #[test]
    fn only_agents_with_known_limits_work_under_limits() {
        let program = std::env::current_exe().unwrap();
        let other = Worker::other(&format!("\"{}\"", program.display())).unwrap();
        assert!(!other.can_be_limited() && other.start(Level::Edit, "x").is_err());
        // An id from an edited or newer file changes nothing.
        let unknown = Worker {
            known: Some("new-agent".into()),
            ..other
        };
        assert!(unknown.start(Level::Edit, "x").is_err());
    }
}
