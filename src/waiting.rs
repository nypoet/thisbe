//! How an agent waits for work, without its user telling it each time.
//!
//! Most agents only do something during their turn, so the tool call itself stays open until there is
//! something to do. Looking for it reads files on this computer only and costs nothing.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::approval::to_hex;
use crate::mcp::Client;
use crate::notes::{self, Listed};
use crate::settings::Settings;
use crate::store::{Store, now};
use crate::tasks::{self, Progress};

const LOOK_EVERY: Duration = Duration::from_secs(3);
/// Reading the notes checks their signatures, so it is done less often.
const NOTES_EVERY: u64 = 15;
/// Each empty answer costs the user a step of their agent, which matters if it can't wait long.
/// With 8 hours, this only stops agents that Thisbe doesn't know.
const EMPTY_ANSWERS: usize = 200;
/// Two agents that answer each other's notes would otherwise never stop.
const NEWS_PER_DAY: usize = 30;
const DAY: u64 = 24 * 60 * 60;

pub const STOPPED: &str = "Stop waiting now. Don't call this again unless your user asks for it.";

/// What one agent has seen, from when it started its tools.
#[derive(Default)]
pub struct Waiting {
    seen: Mutex<Seen>,
    /// The task from someone else that this agent works on.
    doing: Mutex<Option<String>>,
    /// The call that waits now, and whether it should end.
    current: Mutex<Option<(Value, Arc<AtomicBool>)>>,
}

#[derive(Default)]
struct Seen {
    /// `None` until it is known what was there before.
    notes: Option<BTreeSet<(String, u64)>>,
    answers: Option<BTreeSet<String>>,
    /// When there last was something to do, and the empty answers since then.
    busy_at: u64,
    empty: usize,
    news: Vec<u64>,
}

/// What a client allows a tool, with some time left. The user can change it in some of them, so this
/// stays below what each one does by itself.
fn longest(client: &str) -> Duration {
    let client = client.to_lowercase();
    let minutes = |minutes: u64| Duration::from_secs(minutes * 60);
    if client.contains("claude") {
        minutes(25)
    } else if client.contains("codex") {
        // It gives up after 5 minutes, and progress messages don't change that.
        minutes(4)
    } else if client.contains("opencode") {
        minutes(55)
    } else if client.contains("gemini") {
        minutes(9)
    } else if client.contains("antigravity") {
        Duration::from_secs(150)
    } else {
        Duration::from_secs(50)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The notes in this project from other machines, each with its version.
fn from_others(store: &Store, settings: &Settings, project: &str) -> Result<Vec<Listed>> {
    let mut all = notes::all(store, settings)?.notes;
    all.retain(|note| note.author.is_some() && !note.hidden && note.content.project == project);
    Ok(all)
}

/// The tasks sent from here that ended, or whose report came.
fn answered(store: &Store, settings: &Settings, project: &str) -> Result<BTreeSet<String>> {
    let all = tasks::all_sent(store)?.into_iter();
    let ended = all.filter(|one| settings.projects.now(&one.task.project) == project && !one.withdrawn);
    Ok(ended
        .filter(|one| one.report.is_some() || matches!(one.progress, Some(Progress::Ended { .. })))
        .map(|one| one.task.id)
        .collect())
}

fn project_of(settings: &Settings, folder: &Path) -> Result<String> {
    let project = settings.projects.containing(folder);
    Ok(project.context("this folder is not in a shared project")?.name)
}

impl Waiting {
    /// Remembers which task this agent got.
    pub fn works_on(&self, id: &str) {
        *lock(&self.doing) = Some(id.to_owned());
    }

    /// Whether this agent works on a task from another person now.
    pub fn is_working_for_others(&self, store: &Store) -> Result<bool> {
        let Some(id) = lock(&self.doing).clone() else {
            return Ok(false);
        };
        let settings = store.settings()?;
        let all = tasks::all_received(store)?;
        let one = all.iter().find(|one| one.task.id == id);
        Ok(one.is_some_and(|one| one.progress == Progress::Working && !settings.is_mine(&one.from)))
    }

    /// Remembers that the agent knows the notes that are there now.
    pub fn saw_notes(&self, store: &Store, folder: &Path) -> Result<()> {
        let settings = store.settings()?;
        let project = project_of(&settings, folder)?;
        if settings.tasks.alone(&project).is_some() {
            let notes = from_others(store, &settings, &project)?;
            lock(&self.seen).notes = Some(notes.into_iter().map(|note| (note.id, note.version)).collect());
        }
        Ok(())
    }

    /// Remembers that the agent knows how the tasks it sent are going.
    pub fn saw_answers(&self, store: &Store, folder: &Path) -> Result<()> {
        let settings = store.settings()?;
        let project = project_of(&settings, folder)?;
        lock(&self.seen).answers = Some(answered(store, &settings, &project)?);
        Ok(())
    }

    /// Ends the call with this id, or any that waits.
    pub fn end(&self, id: Option<&Value>) {
        if let Some((waiting, end)) = &*lock(&self.current)
            && id.is_none_or(|id| id == waiting)
        {
            end.store(true, Ordering::Relaxed);
        }
    }

    /// Marks this call as the one that waits. One that its client gave up on ends.
    pub fn begin(&self, id: &Value) -> Arc<AtomicBool> {
        self.end(None);
        let end = Arc::new(AtomicBool::new(false));
        *lock(&self.current) = Some((id.clone(), end.clone()));
        end
    }

    /// Returns when there is something to do, or after a while. `alive` is called now and then.
    pub fn wait(
        &self,
        store: &Store,
        folder: &Path,
        client: &Client,
        end: &AtomicBool,
        mut alive: impl FnMut(),
    ) -> Result<Value> {
        let started = now();
        let project = project_of(&store.settings()?, folder)?;
        let mut only_one = None;
        {
            let mut seen = lock(&self.seen);
            // It was busy until now, unless it only got empty answers.
            if seen.empty == 0 {
                seen.busy_at = started;
            }
        }
        let mut notes_at = 0;
        loop {
            // Looked at each time, so that turning it off ends the wait.
            let settings = store.settings()?;
            let Some(alone) = settings.tasks.alone(&project) else {
                bail!(
                    "your user didn't turn on that agents work on their own in this project, or turned it off. {STOPPED}"
                );
            };
            if !alone.is_for(&client.id) {
                bail!("your user chose another agent to look for work in this project. {STOPPED}");
            }
            if let Some(found) = self.look(store, &settings, folder, &project, &mut notes_at, end)? {
                return Ok(found);
            }
            if only_one.is_none() {
                // One waiting agent is enough, and each one costs something.
                let name = to_hex(&Sha256::digest(format!("thisbe/waiting\0{project}"))[..8]);
                only_one = store.try_lock(&format!("waiting-{name}"))?;
                // A call of this agent that just ended may still hold it.
                if only_one.is_none() && now() > started + 2 * LOOK_EVERY.as_secs() {
                    return Ok(json!({"status": format!(
                        "Another open agent here already waits for work in this project. {STOPPED}"
                    )}));
                }
            }
            {
                let mut seen = lock(&self.seen);
                let idle = now().saturating_sub(seen.busy_at);
                if idle >= alone.idle_hours.saturating_mul(60 * 60) {
                    seen.empty = 0;
                    let hours = alone.idle_hours;
                    return Ok(json!({"status": format!("Nothing came for {hours} hours. {STOPPED}")}));
                }
                if now().saturating_sub(started) >= longest(&client.id).as_secs() {
                    seen.empty += 1;
                    if seen.empty >= EMPTY_ANSWERS {
                        seen.empty = 0;
                        return Ok(json!({"status": format!(
                            "Nothing came for {} minutes. This agent can only wait a short time for each call, and \
                                each one costs your user something. {STOPPED}", idle / 60
                        )}));
                    }
                    return Ok(json!({"status": "Nothing yet. Call wait_for_work again to keep waiting."}));
                }
            }
            for _ in 0..LOOK_EVERY.as_millis() / 100 {
                ensure!(!end.load(Ordering::Relaxed), "the call was ended");
                std::thread::sleep(Duration::from_millis(100));
            }
            alive();
        }
    }

    fn look(
        &self,
        store: &Store,
        settings: &Settings,
        folder: &Path,
        project: &str,
        notes_at: &mut u64,
        end: &AtomicBool,
    ) -> Result<Option<Value>> {
        let mut seen = lock(&self.seen);
        let busy = |seen: &mut Seen| (seen.busy_at, seen.empty) = (now(), 0);
        if !tasks::new_for_session(store, folder)?.is_empty() {
            busy(&mut seen);
            let status = "A task is waiting. Get it with next_task.";
            return Ok(Some(json!({"status": status})));
        }
        if now().saturating_sub(*notes_at) < NOTES_EVERY {
            return Ok(None);
        }
        *notes_at = now();
        let answers = answered(store, settings, project)?;
        let notes = from_others(store, settings, project)?;
        let ids = |notes: &[Listed]| notes.iter().map(|note| (note.id.clone(), note.version)).collect();
        // What was there before the agent began to wait is no news.
        let old_answers = seen.answers.get_or_insert_with(|| answers.clone());
        let new_answers = answers.difference(old_answers).count();
        let old_notes: &BTreeSet<_> = seen.notes.get_or_insert_with(|| ids(&notes));
        let new_notes: Vec<_> = notes
            .iter()
            .filter(|note| !old_notes.contains(&(note.id.clone(), note.version)))
            .collect();
        if new_answers == 0 && new_notes.is_empty() {
            return Ok(None);
        }
        seen.news.retain(|at| at + DAY > now());
        if seen.news.len() >= NEWS_PER_DAY {
            return Ok(None);
        }
        let mut found = json!({"status": "There is something new."});
        if new_answers > 0 {
            found["tasks"] = "An answer came to a task sent from here. See it with list_tasks.".into();
        }
        if !new_notes.is_empty() {
            found["new_notes"] = new_notes.into_iter().take(20).map(crate::mcp::describe).collect();
            found["next"] = "Read them with read_note.".into();
            found["notice"] = crate::mcp::NOTICE.into();
        }
        // Nobody would hear of it, so it stays new for the next call.
        if end.load(Ordering::Relaxed) {
            return Ok(None);
        }
        (seen.answers, seen.notes) = (Some(answers), Some(ids(&notes)));
        seen.news.push(now());
        busy(&mut seen);
        Ok(Some(found))
    }
}
