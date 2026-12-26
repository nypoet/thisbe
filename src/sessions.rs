//! What agents on this machine say they are doing.
//!
//! Agents report through hooks, and Thisbe reads only the few fields it needs from them: prompts,
//! file contents and command output are never kept. These files stay on this machine. What may be sent
//! is decided later, by [`crate::status::prepare`].

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::approval::to_hex;
use crate::status::{Activity, MAX_SUMMARY, Report, clean_line, session_label};
use crate::store::{Store, now};

const FOLDER: &str = "sessions";
/// A file counts as "being changed" for this long after its last change.
const FILE_SECONDS: u64 = 2 * 60 * 60;
/// A session that ended without saying so is dropped after this long.
const IDLE_SECONDS: u64 = 12 * 60 * 60;
const MAX_REMEMBERED_FILES: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Session {
    agent: String,
    folder: PathBuf,
    activity: Activity,
    summary: Option<String>,
    files: Vec<ChangedFile>,
    updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChangedFile {
    path: PathBuf,
    at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Agent {
    ClaudeCode,
    Antigravity,
}

impl Agent {
    fn name(self) -> &'static str {
        match self {
            Agent::ClaudeCode => "Claude Code",
            Agent::Antigravity => "Antigravity",
        }
    }
}

/// The fields read from Claude Code. Anything not listed, such as the prompt, is skipped.
#[derive(Deserialize)]
struct ClaudeEvent {
    hook_event_name: String,
    session_id: String,
    cwd: PathBuf,
    tool_name: Option<String>,
    tool_input: Option<ClaudeToolInput>,
}

#[derive(Deserialize)]
struct ClaudeToolInput {
    file_path: Option<PathBuf>,
    notebook_path: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AntigravityEvent {
    hook_event_name: String,
    conversation_id: String,
    root_conversation_id: Option<String>,
    cwd: Option<PathBuf>,
    #[serde(default)]
    workspace_paths: Vec<PathBuf>,
    tool_call: Option<AntigravityTool>,
}

#[derive(Deserialize)]
struct AntigravityTool {
    name: String,
    args: Option<AntigravityToolArgs>,
}

#[derive(Deserialize)]
struct AntigravityToolArgs {
    #[serde(rename = "Path")]
    path: Option<PathBuf>,
}

enum Event {
    Started,
    Working,
    Changed(PathBuf),
    Waiting,
    Ended,
    Other,
}

/// Handles one hook event and returns what to print, which is never text from another person.
pub fn hook(store: &Store, agent: Agent, input: &str) -> Result<Option<String>> {
    let (id, folder, event) = match agent {
        Agent::ClaudeCode => {
            let e: ClaudeEvent = serde_json::from_str(input).context("unexpected hook input")?;
            let changed = e.tool_input.and_then(|i| i.file_path.or(i.notebook_path));
            let edits = matches!(
                e.tool_name.as_deref(),
                Some("Edit" | "MultiEdit" | "Write" | "NotebookEdit")
            );
            let event = match e.hook_event_name.as_str() {
                "SessionStart" => Event::Started,
                "UserPromptSubmit" => Event::Working,
                "PostToolUse" => changed.filter(|_| edits).map_or(Event::Working, Event::Changed),
                "PermissionRequest" | "Notification" | "Stop" => Event::Waiting,
                "SessionEnd" => Event::Ended,
                _ => Event::Other,
            };
            (e.session_id, Some(e.cwd), event)
        }
        Agent::Antigravity => {
            let e: AntigravityEvent = serde_json::from_str(input).context("unexpected hook input")?;
            let subagent = e
                .root_conversation_id
                .as_ref()
                .is_some_and(|root| *root != e.conversation_id);
            let changed = e
                .tool_call
                .filter(|t| {
                    matches!(
                        t.name.as_str(),
                        "edit_file" | "write_file" | "replace_file_content" | "write_to_file"
                    )
                })
                .and_then(|t| t.args?.path);
            let event = match e.hook_event_name.as_str() {
                "SessionStart" => Event::Started,
                "PreInvocation" => Event::Working,
                "PostToolUse" => changed.map_or(Event::Working, Event::Changed),
                // A helper finishing doesn't mean the main agent has.
                "Stop" if !subagent => Event::Waiting,
                _ => Event::Other,
            };
            let folder = e.cwd.or_else(|| e.workspace_paths.into_iter().next());
            (e.root_conversation_id.unwrap_or(e.conversation_id), folder, event)
        }
    };
    let folder = folder.context("the hook did not say which folder the agent is in")?;
    let label = label(&id);

    if matches!(event, Event::Ended) || store.settings()?.projects.containing(&folder).is_none() {
        // Nothing about unshared projects is written down, even here.
        remove(store, &label)?;
        return Ok(None);
    }
    if matches!(event, Event::Other) {
        return Ok(None);
    }
    let started = matches!(event, Event::Started);
    update(store, &label, agent.name(), &folder, |session| {
        session.folder = folder.clone();
        match event {
            Event::Working => session.activity = Activity::Working,
            Event::Changed(path) => {
                session.activity = Activity::Working;
                session.files.retain(|f| f.path != path);
                session.files.push(ChangedFile { path, at: now() });
            }
            _ => session.activity = Activity::Waiting,
        }
    })?;
    Ok(started.then(|| instructions(agent, &label)))
}

fn instructions(agent: Agent, label: &str) -> String {
    let text = format!(
        "The user shares a short status of this project with people they chose, using Thisbe. When you \
         start a task or it changes, call Thisbe's set_summary tool with session \"{label}\" and one \
         plain line of at most {MAX_SUMMARY} characters about the task, written for those people to \
         read. Leave out anything private: names of other projects or people, quotes from the user, \
         code and secrets."
    );
    match agent {
        Agent::ClaudeCode => {
            json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text}})
        }
        Agent::Antigravity => json!({"injectSteps": [{"systemMessage": {"systemMessage": text}}]}),
    }
    .to_string()
}

/// A short label for a session that says nothing about it.
pub fn label(id: &str) -> String {
    to_hex(&Sha256::digest(format!("thisbe/session\0{id}"))[..8])
}

/// Sets the summary of one session, or of the latest one in this project if none is named.
/// Returns the report as it now stands.
pub fn set_summary(
    store: &Store,
    session: Option<&str>,
    agent: &str,
    folder: &Path,
    summary: &str,
) -> Result<Report> {
    let summary = clean_line("the summary", summary, MAX_SUMMARY)?;
    let settings = store.settings()?;
    let project = settings
        .projects
        .containing(folder)
        .context("this folder is not in a shared project")?;
    let label = match session {
        Some(label) => session_label(label)?,
        None => reports(store)?
            .into_iter()
            .filter(|r| settings.projects.containing(&r.folder).as_ref() == Some(&project))
            .max_by_key(|r| r.updated_at)
            .map_or_else(|| label(&format!("{agent}\0{}", folder.display())), |r| r.session),
    };
    update(store, &label, agent, folder, |session| {
        session.summary = Some(summary)
    })
}

fn update(
    store: &Store,
    label: &str,
    agent: &str,
    folder: &Path,
    change: impl FnOnce(&mut Session),
) -> Result<Report> {
    let _lock = store.lock(FOLDER)?;
    let file = file(label);
    let mut session = store.read(&file)?.unwrap_or_else(|| Session {
        agent: agent.to_owned(),
        folder: folder.to_owned(),
        activity: Activity::Working,
        summary: None,
        files: Vec::new(),
        updated_at: 0,
    });
    session.updated_at = now();
    change(&mut session);
    let extra = session.files.len().saturating_sub(MAX_REMEMBERED_FILES);
    session.files.drain(..extra);
    store.write(&file, &session)?;
    Ok(report(label.to_owned(), session))
}

fn remove(store: &Store, label: &str) -> Result<()> {
    let _lock = store.lock(FOLDER)?;
    match fs::remove_file(store.path(file(label))) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn file(label: &str) -> PathBuf {
    Path::new(FOLDER).join(format!("{label}.json"))
}

fn report(label: String, session: Session) -> Report {
    let recent = now().saturating_sub(FILE_SECONDS);
    Report {
        session: label,
        folder: session.folder,
        agent: session.agent,
        activity: session.activity,
        summary: session.summary,
        files: session
            .files
            .into_iter()
            .filter(|f| f.at >= recent)
            .map(|f| f.path)
            .collect(),
        updated_at: session.updated_at,
    }
}

/// Every current session, newest first. Forgets the ones that have gone quiet.
pub fn reports(store: &Store) -> Result<Vec<Report>> {
    let entries = match fs::read_dir(store.path(FOLDER)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut reports = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let Some(label) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
            continue;
        };
        if session_label(label).is_err() {
            continue;
        }
        let Some(session) = store.read::<Session>(&file(label))? else {
            continue;
        };
        if session.updated_at < now().saturating_sub(IDLE_SECONDS) {
            remove(store, label)?;
        } else {
            reports.push(report(label.to_owned(), session));
        }
    }
    reports.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
    Ok(reports)
}
