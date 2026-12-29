//! Agents that Thisbe can start in the background to work on a task.
//!
//! Any program will do that takes a task and works on it without questions. Everything that differs
//! between vendors is in [`KNOWN`].
//!
//! A task from the person's own computers may use the agent as they have set it up. For someone else's task
//! an agent must be listed there with limits that were tried and hold, and with a way to give it an API key:
//! subscriptions are for the person who has them. It then runs with an empty settings folder of its own,
//! where it can only find that key, and has to confirm that this is what it uses.

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tempfile::TempDir;
use zeroize::Zeroizing;

use crate::status::clean_line;
use crate::store::Store;
use crate::tasks::Level;

/// Where the task goes in a command. Without it, the agent gets the task as standard input.
const TASK: &str = "{task}";
/// The person's API key for their agent.
const KEY: &str = "agent-key";
/// Holds the agent's own settings folder while it works on someone else's task.
const HOMES: &str = "agent";
/// How long an agent may take to say something about itself.
const ANSWER: Duration = Duration::from_secs(20);

/// The agent the person chose. Part of the approved settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Worker {
    /// The id of a [`Known`] agent, or nothing for a command that the person wrote.
    pub known: Option<String>,
    /// The program and its own arguments.
    pub command: Vec<String>,
    /// Whether the person gave Thisbe an API key for it.
    #[serde(default)]
    pub key: bool,
}

/// What Thisbe knows about one vendor's agent.
struct Known {
    id: &'static str,
    name: &'static str,
    program: &'static str,
    arguments: &'static [&'static str],
    /// Added so that it can only read and change files in the current folder.
    limits: Option<Limits>,
    /// Shows its help text.
    help: &'static [&'static str],
    /// Must be in there, because an older version would ignore the limits or fail.
    needs: &'static [&'static str],
    /// How it works with an API key, if Thisbe can be sure that it uses nothing else.
    key: Option<Key>,
    /// What it says at the end, or why it failed, from the JSON it prints.
    read: fn(&[Value]) -> Result<&str, &str>,
}

struct Limits {
    /// The arguments, for the agent's program.
    arguments: fn(&Path) -> Vec<String>,
    /// Runs a shell command under the same limits. For agents that may run commands, so that the limits are
    /// tried each time.
    shell: Option<fn(&Path) -> Vec<String>>,
}

struct Key {
    /// What its keys start with, so that nobody pastes the token of a subscription.
    starts: &'static str,
    /// The variable with the folder for its settings and sign-in.
    home: &'static str,
    /// Variables that start like this could make it use another account or server.
    remove: &'static [&'static str],
    give: Give,
    /// Asks it how it is signed in.
    status: &'static [&'static str],
    is_key: fn(&str) -> bool,
}

enum Give {
    Variable(&'static str),
    /// A command that gets the key as standard input and keeps it in the settings folder.
    SignIn(&'static [&'static str]),
}

const KNOWN: [Known; 3] = [
    Known {
        id: "antigravity",
        name: "Antigravity",
        program: "agy",
        arguments: &["--output-format", "json", "-p", TASK],
        // Its limits held in a first test (scripts/try-antigravity.sh). Not yet tried: whether it can get
        // around them by writing its own settings into the project.
        limits: None,
        help: &[],
        needs: &[],
        // It has no way yet to say how it is signed in.
        key: None,
        read: |all| {
            let answer = all.last().unwrap_or(&Value::Null);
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
        limits: Some(Limits {
            arguments: |_| {
                let arguments = [
                    // Ignores the person's settings, hooks and tools, and keeps to the folder.
                    "--restricted",
                    "--strict-mcp-config",
                    "--permission-mode",
                    "acceptEdits",
                    "--no-session-persistence",
                    "--tools",
                    "Read,Edit,Write,Glob,Grep",
                ];
                arguments.map(Into::into).into()
            },
            shell: None,
        }),
        help: &["--help"],
        needs: &["--restricted", "--strict-mcp-config"],
        key: Some(Key {
            starts: "sk-ant-api",
            home: "CLAUDE_CONFIG_DIR",
            remove: &["ANTHROPIC_", "CLAUDE"],
            give: Give::Variable("ANTHROPIC_API_KEY"),
            status: &["auth", "status"],
            is_key: |said| {
                let said: Value = serde_json::from_str(said).unwrap_or_default();
                said["authMethod"] == "api_key" && said["apiProvider"] == "firstParty"
            },
        }),
        read: |all| {
            let answer = all.last().unwrap_or(&Value::Null);
            let text = answer["result"].as_str().unwrap_or_default();
            if answer["is_error"] == false {
                Ok(text)
            } else {
                Err(text)
            }
        },
    },
    Known {
        id: "codex",
        name: "Codex",
        program: "codex",
        arguments: &["exec", "--json", "--ephemeral"],
        // Tried on Linux only. Other systems have other ways to limit it.
        limits: if cfg!(target_os = "linux") {
            Some(Limits {
                arguments: |program| {
                    let mut all = codex_limits(program);
                    let more = [
                        "--ignore-user-config",
                        "--ignore-rules",
                        "--no-subagents",
                        "--web-search",
                        "disabled",
                        "--disable",
                        "apps",
                        "--disable",
                        "hooks",
                    ];
                    all.extend(more.map(Into::into));
                    all
                },
                shell: Some(|program| {
                    let mut all = vec!["sandbox".to_owned()];
                    all.extend(codex_limits(program));
                    all.extend(["-P", "thisbe", "--", "/bin/sh", "-c"].map(Into::into));
                    all
                }),
            })
        } else {
            None
        },
        help: &["exec", "--help"],
        needs: &["--ignore-user-config", "--no-subagents", "--web-search"],
        key: Some(Key {
            starts: "sk-",
            home: "CODEX_HOME",
            remove: &["OPENAI_", "CODEX_"],
            give: Give::SignIn(&["login", "--with-api-key"]),
            status: &["login", "status"],
            is_key: |said| said.lines().any(|line| line.starts_with("API key configured")),
        }),
        read: |all| {
            let failed = all.iter().rev().find(|event| event["type"] == "turn.failed");
            if let Some(event) = failed {
                return Err(event["error"]["message"].as_str().unwrap_or_default());
            }
            let texts = all.iter().rev().map(|event| &event["item"]);
            let mut texts = texts.filter(|item| item["type"] == "agent_message");
            let ended = all.iter().any(|event| event["type"] == "turn.completed");
            match texts.next().and_then(|item| item["text"].as_str()) {
                Some(text) if ended => Ok(text),
                _ => Err("it stopped without an answer"),
            }
        },
    },
];

/// Its usual limits let commands read every file. These leave only the project, without git's own files, and
/// what programs need to run.
fn codex_limits(program: &Path) -> Vec<String> {
    let real = program.canonicalize().unwrap_or_else(|_| program.to_owned());
    // It starts itself again under its limits. npm keeps the parts next to each other in this folder.
    let parts = real
        .ancestors()
        .filter(|folder| folder.ends_with("@openai"))
        .last();
    let own = Value::from(parts.unwrap_or(&real).to_string_lossy()).to_string();
    let files = format!(
        r#"{{":root"="deny",":minimal"="read",{own}="read",":workspace_roots"={{"."="write",".git"="read",".codex"="read"}}}}"#
    );
    let settings = [
        r#"default_permissions="thisbe""#.to_owned(),
        r#"approval_policy="never""#.to_owned(),
        format!("permissions.thisbe.filesystem={files}"),
        "permissions.thisbe.network.enabled=false".to_owned(),
        r#"shell_environment_policy.inherit="core""#.to_owned(),
    ];
    settings.into_iter().flat_map(|one| ["-c".into(), one]).collect()
}

fn known(id: &str) -> Option<&'static Known> {
    KNOWN.iter().find(|known| known.id == id)
}

/// A known agent that is on this computer.
pub struct Found {
    pub id: &'static str,
    pub name: &'static str,
    /// Whether it could work on other people's tasks, with an API key.
    pub for_others: bool,
}

pub fn found() -> Vec<Found> {
    let here = KNOWN.iter().filter(|known| find(known.program).is_some());
    let found = here.map(|known| Found {
        id: known.id,
        name: known.name,
        for_others: known.limits.is_some() && known.key.is_some(),
    });
    found.collect()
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
            let help = said(Command::new(program).args(known.help), "")?;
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
            key: false,
        })
    }

    /// Keeps the person's API key for it, for other people's tasks. Checks that the agent would use it, but
    /// not that it is valid, because only the vendor knows that.
    pub fn with_key(mut self, store: &Store, key: &str) -> Result<Self> {
        let known = self
            .details()
            .context("Thisbe can’t check which account this agent uses")?;
        let how = known.key.as_ref();
        let how = how.with_context(|| format!("Thisbe can’t check which account {} uses", known.name))?;
        ensure!(
            known.limits.is_some(),
            "Thisbe can’t limit {} on this system",
            known.name
        );
        let key = key.trim();
        ensure!(
            key.starts_with(how.starts) && key.len() < 500 && key.chars().all(|c| c.is_ascii_graphic()),
            "this is not an API key for {}; they start with {}",
            known.name,
            how.starts
        );
        self.home(store, key)?;
        let kept = KeptKey {
            agent: known.id.to_owned(),
            key: Zeroizing::new(key.to_owned()),
        };
        store.write(Path::new(KEY), &kept)?;
        self.key = true;
        Ok(self)
    }

    /// Uses the key from before, if it was for the same agent.
    pub fn with_kept_key(mut self, store: &Store) -> Result<Self> {
        self.key = kept_key(store)?.is_some_and(|kept| self.known.as_ref() == Some(&kept.agent));
        Ok(self)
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
        Ok(Worker {
            known: None,
            command,
            key: false,
        })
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

    /// Whether it may work in the background on a task, which is either from one of the person's own
    /// computers or from someone else.
    pub fn may(&self, level: Level, mine: bool) -> bool {
        match level {
            Level::Edit => self.can_be_limited() && (mine || self.key),
            Level::Full => mine,
            Level::Session => false,
        }
    }

    fn details(&self) -> Option<&'static Known> {
        self.known.as_deref().and_then(known)
    }

    fn program(&self) -> Result<PathBuf> {
        let program = Path::new(self.command.first().context("no agent was chosen")?);
        if program.is_absolute() {
            return Ok(program.to_owned());
        }
        let name = program.to_string_lossy();
        find(&name).with_context(|| format!("the program {name} was not found"))
    }

    /// Prepares the command for this task. Asks the agent about its account and tries its limits, so this
    /// takes a moment.
    pub(crate) fn start(&self, store: &Store, level: Level, mine: bool, task: &str) -> Result<Prepared> {
        ensure!(
            self.may(level, mine),
            "this agent can't be limited or has no API key, so it can't work on this"
        );
        let program = self.program()?;
        let known = self.details();
        let home = if mine {
            None
        } else {
            let kept = kept_key(store)?.filter(|kept| self.known.as_ref() == Some(&kept.agent));
            Some(self.home(store, &kept.context("the API key for this agent is missing")?.key)?)
        };
        let command = || {
            let mut command = Command::new(&program);
            if let Some(home) = &home {
                home.apply(&mut command);
            }
            command
        };
        let mut limits = Vec::new();
        if let (Level::Edit, Some(how)) = (level, known.and_then(|known| known.limits.as_ref())) {
            limits = (how.arguments)(&program);
            if let Some(shell) = how.shell {
                let folder = tempfile::tempdir()?;
                let mut trial = command();
                trial
                    .args(shell(&program))
                    .arg(TRIAL)
                    .arg("sh")
                    .arg(store.path("settings.json"));
                let answer = said(trial.current_dir(&folder), "")?;
                ensure!(
                    answer.lines().any(|line| line == "it holds"),
                    "its limits don't work on this computer, so it was not started"
                );
            }
        }
        let own = known.map(|known| known.arguments).unwrap_or_default();
        let words = self.command.iter().skip(1).map(String::as_str);
        let all = words
            .chain(own.iter().copied())
            .chain(limits.iter().map(String::as_str));
        let all: Vec<&str> = all.collect();
        let as_argument = all.iter().any(|word| word.contains(TASK));
        let mut command = command();
        command.args(all.iter().map(|word| OsString::from(word.replace(TASK, task))));
        let input = if as_argument {
            String::new()
        } else {
            task.to_owned()
        };
        Ok(Prepared { command, input, home })
    }

    /// An empty settings folder in which the agent finds this key and nothing else. The agent confirmed it.
    fn home(&self, store: &Store, key: &str) -> Result<Home> {
        let program = self.program()?;
        let known = self.details().context("this agent is not known")?;
        let how = known.key.as_ref().context("this agent can't be given a key")?;
        let folder = store.path(HOMES);
        std::fs::create_dir_all(&folder)?;
        let mut home = Home {
            folder: tempfile::Builder::new().prefix("home-").tempdir_in(folder)?,
            how,
            key: None,
        };
        match how.give {
            Give::Variable(_) => home.key = Some(Zeroizing::new(key.to_owned())),
            Give::SignIn(arguments) => {
                let mut command = Command::new(&program);
                home.apply(&mut command);
                said(command.args(arguments), key)?;
            }
        }
        let mut command = Command::new(&program);
        home.apply(&mut command);
        ensure!(
            (how.is_key)(&said(command.args(how.status), "")?),
            "{} did not confirm that it uses the API key, so it was not started",
            known.name
        );
        Ok(home)
    }

    /// What it reported, or why it failed.
    pub(crate) fn read(&self, output: &[u8]) -> Result<String, String> {
        match self.details() {
            Some(known) => {
                let all = serde_json::Deserializer::from_slice(output).into_iter();
                let all: Vec<Value> = all.map_while(Result::ok).collect();
                (known.read)(&all).map(Into::into).map_err(Into::into)
            }
            None => Ok(String::from_utf8_lossy(output).into_owned()),
        }
    }
}

/// Under limits that hold, a command works in its folder and can't see the file it is given.
const TRIAL: &str =
    r#"echo 1 > trial && test -s trial && ! test -e "$1" && ! cat "$1" 2> /dev/null && echo "it holds""#;

pub(crate) struct Prepared {
    pub command: Command,
    /// For its standard input.
    pub input: String,
    /// Must be kept while the agent works, and is deleted afterwards.
    pub home: Option<Home>,
}

/// The agent's settings folder for one task of someone else.
pub(crate) struct Home {
    folder: TempDir,
    how: &'static Key,
    /// If it goes into a variable.
    key: Option<Zeroizing<String>>,
}

impl Home {
    fn apply(&self, command: &mut Command) {
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if self.how.remove.iter().any(|start| text.starts_with(start)) {
                command.env_remove(&name);
            }
        }
        command.env(self.how.home, self.folder.path());
        if let (Give::Variable(name), Some(key)) = (&self.how.give, &self.key) {
            command.env(name, key.as_str());
        }
    }
}

#[derive(Serialize, Deserialize)]
struct KeptKey {
    agent: String,
    key: Zeroizing<String>,
}

fn kept_key(store: &Store) -> Result<Option<KeptKey>> {
    store.read(Path::new(KEY))
}

pub fn forget_key(store: &Store) -> Result<()> {
    match std::fs::remove_file(store.path(KEY)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Deletes settings folders that are left from when Thisbe was stopped in the middle.
pub(crate) fn clean_up(store: &Store) -> Result<()> {
    let Ok(left) = std::fs::read_dir(store.path(HOMES)) else {
        return Ok(());
    };
    for one in left {
        let one = one?;
        if one.file_name().to_string_lossy().starts_with("home-") && one.file_type()?.is_dir() {
            std::fs::remove_dir_all(one.path())?;
        }
    }
    Ok(())
}

/// What an agent says when it is asked something about itself, also if it calls that an error.
fn said(command: &mut Command, input: &str) -> Result<String> {
    let name = command.get_program().to_string_lossy().into_owned();
    let (mut stdout, mut stderr) = (tempfile::tempfile()?, tempfile::tempfile()?);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()
        .with_context(|| format!("could not run {name}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // It may not want any.
        let _ = stdin.write_all(input.as_bytes());
    }
    let started = Instant::now();
    while child.try_wait()?.is_none() {
        if started.elapsed() > ANSWER {
            child.kill()?;
            child.wait()?;
            bail!("{name} did not answer");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let read = |file: &mut File| -> Result<String> {
        file.rewind()?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        Ok(String::from_utf8_lossy(&text).into_owned())
    };
    let text = read(&mut stdout)?;
    // Its JSON must stay readable, and some agents only write to the second.
    if text.is_empty() {
        read(&mut stderr)
    } else {
        Ok(text)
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

    fn store() -> (TempDir, Store) {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::new(folder.path());
        (folder, store)
    }

    #[test]
    fn a_task_is_always_one_argument() {
        let (_folder, store) = store();
        let program = std::env::current_exe().unwrap();
        let program = program.to_str().unwrap();
        let task = "a \"b\" $(touch x); --flag";
        let worker = Worker::other(&format!("'{program}' run  \"two words\" '' -p {{task}}")).unwrap();
        let prepared = worker.start(&store, Level::Full, true, task).unwrap();
        assert_eq!(
            prepared.command.get_args().collect::<Vec<_>>(),
            ["run", "two words", "", "-p", task]
        );
        assert_eq!(prepared.input, "");
        let worker = Worker::other(&format!("\"{program}\"")).unwrap();
        let prepared = worker.start(&store, Level::Full, true, task).unwrap();
        assert_eq!(prepared.input, task);
        assert!(Worker::other("'unfinished").is_err() && Worker::other("no-such-agent-here").is_err());
    }

    #[test]
    fn only_agents_with_known_limits_and_a_key_work_for_others() {
        let program = std::env::current_exe().unwrap();
        let other = Worker::other(&format!("\"{}\"", program.display())).unwrap();
        let may = |worker: &Worker| {
            [
                (Level::Edit, true),
                (Level::Full, true),
                (Level::Edit, false),
                (Level::Full, false),
            ]
            .map(|(level, mine)| worker.may(level, mine))
        };
        // What an edited or newer file says about a key or an id gives no other agent more.
        let known = |id: &str, key| Worker {
            known: Some(id.into()),
            key,
            ..other.clone()
        };
        assert_eq!(
            may(&Worker {
                key: true,
                ..other.clone()
            }),
            [false, true, false, false]
        );
        assert_eq!(may(&known("new-agent", true)), [false, true, false, false]);
        assert_eq!(may(&known("antigravity", true)), [false, true, false, false]);
        assert_eq!(may(&known("claude-code", false)), [true, true, false, false]);
        assert_eq!(may(&known("claude-code", true)), [true, true, true, false]);
        // Its key is gone, or was for another agent.
        let (_folder, store) = store();
        assert!(
            known("claude-code", true)
                .start(&store, Level::Edit, false, "x")
                .is_err()
        );
    }

    #[test]
    fn only_an_api_key_counts_as_one() {
        let is_key = |id: &str, said: &str| (known(id).unwrap().key.as_ref().unwrap().is_key)(said);
        assert!(is_key(
            "claude-code",
            r#"{"authMethod": "api_key", "apiProvider": "firstParty"}"#
        ));
        for said in [
            r#"{"authMethod": "claude.ai", "apiProvider": "firstParty"}"#,
            "{}",
            "",
            "api_key",
        ] {
            assert!(!is_key("claude-code", said), "{said}");
        }
        assert!(is_key(
            "codex",
            "WARNING: something\nAPI key configured - sk-***\n"
        ));
        for said in [
            "Logged in using ChatGPT",
            "Not logged in",
            "",
            "No API key configured",
        ] {
            assert!(!is_key("codex", said), "{said}");
        }
    }

    #[test]
    fn the_answer_of_codex_is_its_last_text() {
        let codex = Worker {
            known: Some("codex".into()),
            command: vec!["codex".into()],
            key: false,
        };
        let text = |text: &str| {
            format!(r#"{{"type":"item.completed","item":{{"type":"agent_message","text":"{text}"}}}}"#)
        };
        let both = format!("{}\n{}\n", text("Looking."), text("Done."));
        let ended = format!("{both}{}\n", r#"{"type":"turn.completed","usage":{}}"#);
        assert_eq!(codex.read(ended.as_bytes()), Ok("Done.".into()));
        assert!(codex.read(both.as_bytes()).is_err() && codex.read(b"").is_err());
        let failed = format!(
            "{both}{}\n",
            r#"{"type":"turn.failed","error":{"message":"no credit"}}"#
        );
        assert_eq!(codex.read(failed.as_bytes()), Err("no credit".into()));
    }
}
