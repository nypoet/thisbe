//! What other people's machines have sent.
//!
//! The sender is verified, but the text is still written by someone else's agent. It is checked as
//! strictly as our own, kept as data, and never acted on.

use std::cmp::Ordering;
use std::fs;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::links::{Listing, label};
use crate::models::{Offer, check_offers};
use crate::projects::{ANY, PRIVATE};
use crate::settings::{Person, Settings};
use crate::status::{Activity, MAX_FILE_NAME, MAX_FILES, MAX_SUMMARY, clean_line, is_hidden, session_label};
use crate::store::{Store, now};
use crate::version::{self, Version};

const FOLDER: &str = "inbox";
/// Held while something is saved here.
pub(crate) const LOCK: &str = "inbox";
pub const KEEP_SECONDS: u64 = 7 * 24 * 60 * 60;
/// Someone is offline if nothing was heard for this long. Machines report every minute.
pub const OFFLINE_SECONDS: u64 = 150;
pub const MAX_SESSIONS: usize = 20;
const MAX_HISTORY_BYTES: u64 = 4 * 1024 * 1024;

/// A status from another machine. The name in it is ignored: the paired name is used instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceivedStatus {
    pub session: String,
    pub agent: String,
    pub project: String,
    pub branch: Option<String>,
    pub activity: Activity,
    pub summary: Option<String>,
    pub files: Vec<String>,
    pub more_files: usize,
    pub updated_at: u64,
}

/// The latest from one machine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Latest {
    /// First verified heartbeat in this uninterrupted period of presence, by our clock.
    #[serde(default)]
    pub connected_at: u64,
    pub last_seen: u64,
    /// The Thisbe it runs, if it said so.
    #[serde(default)]
    pub version: Option<Version>,
    /// Sessions in the last message.
    pub sessions: Vec<ReceivedStatus>,
    /// Their models that may be used here.
    #[serde(default)]
    pub models: Vec<Offer>,
    /// Where the computer is in its network. Only kept for the person's own computers.
    #[serde(default)]
    pub addresses: Vec<IpAddr>,
    /// Their projects that they share with this machine.
    #[serde(default)]
    pub projects: Vec<Listing>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub at: u64,
    pub status: ReceivedStatus,
}

impl Latest {
    /// A short gap between updates does not start a new session. Older files only
    /// have a last-seen time, so that's the earliest contact we can confirm.
    pub(crate) fn online_since(&self, at: u64) -> Option<u64> {
        if self.last_seen == 0 || at.checked_sub(self.last_seen)? >= OFFLINE_SECONDS {
            return None;
        }
        Some(match self.connected_at {
            t if t > 0 && t <= self.last_seen => t,
            _ => self.last_seen,
        })
    }

    /// Who should update, if the versions differ: `Less` means the other person.
    pub fn compared_to_mine(&self) -> Option<Ordering> {
        self.version.as_ref()?.compare(version::this())
    }
}

impl ReceivedStatus {
    /// Applies the sender's rules again, because the sender's program may be different or modified.
    fn check(&self) -> Result<()> {
        let line = |what, text: &str, max| -> Result<()> {
            ensure!(clean_line(what, text, max)? == text, "{what} has extra spaces");
            Ok(())
        };
        session_label(&self.session)?;
        line("agent", &self.agent, 40)?;
        line("project", &self.project, 40)?;
        self.branch.iter().try_for_each(|b| line("branch", b, 200))?;
        self.summary
            .iter()
            .try_for_each(|s| line("summary", s, MAX_SUMMARY))?;
        ensure!(self.files.len() <= MAX_FILES, "too many files");
        for file in &self.files {
            let ok =
                !file.is_empty() && file.chars().count() <= MAX_FILE_NAME && !file.chars().any(is_hidden);
            ensure!(ok, "unsuitable file name");
        }
        Ok(())
    }

    fn differs_from(&self, other: &Self) -> bool {
        ReceivedStatus {
            updated_at: other.updated_at,
            ..self.clone()
        } != *other
    }
}

/// Checks and saves one message. A message with anything wrong in it is refused as a whole.
pub fn save(
    store: &Store,
    machine: &EndpointId,
    version: Option<Version>,
    sessions: Vec<ReceivedStatus>,
    models: Vec<Offer>,
) -> Result<()> {
    ensure!(sessions.len() <= MAX_SESSIONS, "too many sessions in one message");
    sessions.iter().try_for_each(ReceivedStatus::check)?;
    version.iter().try_for_each(Version::check)?;
    check_offers(&models)?;

    let before = latest(store, machine)?;
    let news: Vec<_> = sessions
        .iter()
        .filter(|s| {
            before
                .sessions
                .iter()
                .find(|b| b.session == s.session)
                .is_none_or(|b| s.differs_from(b))
        })
        .collect();
    if !news.is_empty() {
        let path = store.path(history_file(machine));
        let mut lines = Vec::new();
        for status in news {
            serde_json::to_writer(
                &mut lines,
                &HistoryEntry {
                    at: now(),
                    status: status.clone(),
                },
            )?;
            lines.push(b'\n');
        }
        let size = fs::metadata(&path).map_or(0, |m| m.len());
        if size == 0 {
            store.write_bytes(&history_file(machine), &lines)?;
        } else if size < MAX_HISTORY_BYTES {
            fs::OpenOptions::new()
                .append(true)
                .open(&path)?
                .write_all(&lines)?;
        }
    }
    let last_seen = now();
    store.write(
        &latest_file(machine),
        &Latest {
            connected_at: before.online_since(last_seen).unwrap_or(last_seen),
            last_seen,
            version,
            sessions,
            models,
            addresses: before.addresses,
            projects: before.projects,
        },
    )
}

/// Remembers where one of the person's own computers is reached.
pub fn save_addresses(store: &Store, machine: &EndpointId, addresses: Vec<IpAddr>) -> Result<()> {
    let latest = latest(store, machine)?;
    if latest.addresses == addresses {
        return Ok(());
    }
    store.write(&latest_file(machine), &Latest { addresses, ..latest })
}

/// Remembers what someone calls the projects they share.
pub fn save_projects(store: &Store, machine: &EndpointId, projects: Vec<Listing>) -> Result<()> {
    crate::links::check_all(&projects)?;
    let latest = latest(store, machine)?;
    if latest.projects == projects {
        return Ok(());
    }
    store.write(&latest_file(machine), &Latest { projects, ..latest })
}

/// The latest from someone, with the names that their projects have here. Models for a project that is none
/// of the person's are left out.
pub fn latest_here(store: &Store, settings: &Settings, person: &Person) -> Result<Latest> {
    let mut latest = latest(store, &person.machine)?;
    let projects = &settings.projects;
    let find = |name: &str| (settings.links).named(projects, &person.machine, &latest.projects, name);
    let mut sessions = std::mem::take(&mut latest.sessions);
    for session in &mut sessions {
        session.project = label(projects, find(&session.project), &person.name, &session.project);
    }
    let mut models = std::mem::take(&mut latest.models);
    models.retain_mut(|offer| {
        if [PRIVATE, ANY].contains(&&*offer.project) {
            return true;
        }
        let found = find(&offer.project).map(|project| project.name.clone());
        found.map(|name| offer.project = name).is_some()
    });
    Ok(Latest {
        sessions,
        models,
        ..latest
    })
}

pub fn latest(store: &Store, machine: &EndpointId) -> Result<Latest> {
    let latest: Latest = store.read(&latest_file(machine))?.unwrap_or_default();
    let expired = latest.last_seen < now().saturating_sub(KEEP_SECONDS);
    Ok(if expired {
        Latest {
            sessions: Vec::new(),
            ..latest
        }
    } else {
        latest
    })
}

/// Changes from the last 7 days, oldest first.
pub fn history(store: &Store, machine: &EndpointId) -> Result<Vec<HistoryEntry>> {
    let text = match fs::read_to_string(store.path(history_file(machine))) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("could not read the history"),
    };
    let oldest = now().saturating_sub(KEEP_SECONDS);
    // A line cut short by a crash is skipped.
    let entries = text
        .lines()
        .filter_map(|line| serde_json::from_str::<HistoryEntry>(line).ok());
    Ok(entries.filter(|e| e.at >= oldest).collect())
}

/// Deletes what is older than 7 days, and everything from machines that are no longer connected.
pub fn tidy(store: &Store, settings: &Settings) -> Result<()> {
    // Otherwise it could take away a file that is just being saved.
    let _lock = store.lock(LOCK)?;
    let Ok(entries) = fs::read_dir(store.path(FOLDER)) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let known = settings.people.iter().any(|p| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(&p.machine.to_string())
        });
        if !known {
            fs::remove_file(entry.path())?;
        }
    }
    for Person { machine, .. } in settings.people.iter() {
        if store.path(history_file(machine)).exists() {
            let mut lines = Vec::new();
            for entry in history(store, machine)? {
                serde_json::to_writer(&mut lines, &entry)?;
                lines.push(b'\n');
            }
            store.write_bytes(&history_file(machine), &lines)?;
        }
        let current: Option<Latest> = store.read(&latest_file(machine))?;
        if current.is_some_and(|l| l.last_seen < now().saturating_sub(KEEP_SECONDS)) {
            fs::remove_file(store.path(latest_file(machine)))?;
        }
    }
    Ok(())
}

/// Another file about this machine, which goes when it is no longer connected.
pub(crate) fn file_of(machine: &EndpointId, what: &str) -> PathBuf {
    Path::new(FOLDER).join(format!("{machine}.{what}"))
}

fn latest_file(machine: &EndpointId) -> PathBuf {
    Path::new(FOLDER).join(format!("{machine}.json"))
}

fn history_file(machine: &EndpointId) -> PathBuf {
    Path::new(FOLDER).join(format!("{machine}.history.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tidying_waits_for_a_file_that_is_being_saved() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().to_owned());
        let settings = Settings::new("Alex").unwrap();
        let lock = store.lock(LOCK).unwrap();
        let half = store.path(Path::new(FOLDER).join(".tmp-half"));
        fs::create_dir_all(half.parent().unwrap()).unwrap();
        fs::write(&half, "half").unwrap();
        std::thread::scope(|scope| {
            let tidying = scope.spawn(|| tidy(&store, &settings));
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(half.exists() && !tidying.is_finished());
            drop(lock);
            tidying.join().unwrap().unwrap();
        });
        // What a crash left behind still goes.
        assert!(!half.exists());
    }

    #[test]
    fn online_since_handles_old_files_heartbeat_gaps_and_clock_changes() {
        let mut latest: Latest = serde_json::from_str(r#"{"last_seen":1000,"sessions":[]}"#).unwrap();
        assert_eq!(latest.online_since(1001), Some(1000));
        latest.connected_at = 900;
        assert_eq!(latest.online_since(1000 + OFFLINE_SECONDS - 1), Some(900));
        assert_eq!(latest.online_since(1000 + OFFLINE_SECONDS), None);
        assert_eq!(latest.online_since(999), None);
        assert_eq!(Latest::default().online_since(1), None);
    }
}
