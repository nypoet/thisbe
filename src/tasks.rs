//! Work that people send to each other's agents.
//!
//! Nothing runs unless the receiving person turned tasks on and either approved this very task or
//! allowed the sender in advance. Both are signed with their approval key, and [`crate::runner`] checks
//! them again right before it starts, so editing the files here starts nothing.
//!
//! An agent can only draft a task, unless its person allowed it to send alone to someone.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail, ensure};
use iroh::EndpointId;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::approval::{Approver, Purpose, Signed, open_signed, to_hex};
use crate::notes::{self, Content, full_id, new_id};
use crate::settings::{KeyChange, Person, Settings};
use crate::status::clean_line;
use crate::store::{Store, now};

const LOCK: &str = "tasks";
const SENT: &str = "tasks/sent";
const RECEIVED: &str = "tasks/received";
const DAY: u64 = 24 * 60 * 60;
/// A task nobody started by then is dropped, because the project has moved on.
const WAIT_SECONDS: u64 = 7 * DAY;
const KEEP_SECONDS: u64 = 30 * DAY;
const MAX_TASKS: usize = 200;
const MAX_WAITING_PER_PERSON: usize = 20;

// Settings

/// Part of the approved settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSettings {
    /// Claude Code's program. Without it, this machine takes no tasks.
    pub program: Option<PathBuf>,
    /// How long one task may run.
    pub minutes: u64,
    pub rules: Vec<Rule>,
}

/// What the person allowed for one other person and project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub machine: EndpointId,
    pub project: String,
    /// Their tasks start without asking, until this time and at most this many a day.
    pub accept: Option<Accept>,
    /// The person's own agents may send this many a day without asking.
    pub send_per_day: Option<usize>,
}

/// Always with [`Level::Edit`]. More than that needs an approval for each task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accept {
    pub until: u64,
    pub per_day: usize,
}

impl TaskSettings {
    fn rule(&self, machine: &EndpointId, project: &str) -> Option<&Rule> {
        self.rules
            .iter()
            .find(|rule| rule.machine == *machine && rule.project == project)
    }

    /// Replaces what was allowed for this person and project.
    pub fn allow(&mut self, rule: Rule) {
        self.rules
            .retain(|old| old.machine != rule.machine || old.project != rule.project);
        if rule.accept.is_some() || rule.send_per_day.is_some() {
            self.rules.push(rule);
        }
    }
}

/// What the agent may do while it works on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Read and change files in its own copy of the project. No commands and no internet.
    Edit,
    /// Whatever the person's own agent may do.
    Full,
}

// What is sent

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    /// The machine it is for, so that an approved task can't be passed on to someone else.
    pub to: EndpointId,
    pub project: String,
    pub title: String,
    pub body: String,
    pub written_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Progress {
    /// For the other person to approve.
    Waiting,
    Working,
    Finished,
    Ended {
        reason: Reason,
    },
}

/// Fixed texts only, because an error message could say something about the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NotTaken,
    Declined,
    Expired,
    Stopped,
    TooLong,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Report {
    task: String,
    text: String,
}

/// One message between machines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Message {
    KeyChanges(Vec<KeyChange>),
    Task {
        task: Task,
        agent: String,
        /// The sender's signature, unless their agent sent it alone.
        approval: Option<Signed>,
    },
    Progress {
        id: String,
        progress: Progress,
        report: Option<Signed>,
    },
}

impl Message {
    /// What a newer message of the same kind replaces.
    pub(crate) fn key(&self) -> String {
        match self {
            Message::KeyChanges(_) => "keys".into(),
            Message::Task { task, .. } => format!("task {}", task.id),
            Message::Progress { id, .. } => format!("progress {id}"),
        }
    }
}

impl Task {
    fn content(&self) -> Content {
        Content {
            project: self.project.clone(),
            title: self.title.clone(),
            body: self.body.clone(),
            reply_to: None,
        }
    }

    fn check(&self) -> Result<()> {
        full_id(&self.id)?;
        self.content().check()
    }
}

// What is kept

/// A task from this machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sent {
    pub task: Task,
    /// Who wrote it here.
    pub agent: String,
    /// False while it is a draft.
    pub send: bool,
    pub approval: Option<Signed>,
    pub progress: Option<Progress>,
    /// Approved by the other person.
    pub report: Option<String>,
}

/// A task for this machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Received {
    pub from: EndpointId,
    pub task: Task,
    pub agent: String,
    pub approval: Option<Signed>,
    pub received_at: u64,
    pub progress: Progress,
    /// The person's own signature under [`Start`].
    start: Option<Signed>,
    /// Whether it started because the sender was allowed in advance.
    #[serde(default)]
    pub in_advance: bool,
    #[serde(default)]
    pub started_at: u64,
    #[serde(default)]
    pub stop: bool,
    /// What the agent wrote at the end. Stays here until the person approves it.
    #[serde(default)]
    pub report: Option<String>,
    #[serde(default)]
    report_approval: Option<Signed>,
    /// The branch with the changes, and the commit it started from.
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub files: Vec<String>,
    /// What went wrong. Never sent.
    #[serde(default)]
    pub problem: Option<String>,
}

/// The person's approval to start exactly this task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Start {
    task: String,
    level: Level,
}

impl Received {
    /// Identifies what the person was shown.
    pub fn seal(&self) -> String {
        seal(&(&self.from, &self.task, &self.agent, &self.report))
    }

    pub fn report_shared(&self) -> bool {
        self.report_approval.is_some()
    }
}

impl Sent {
    pub fn seal(&self) -> String {
        seal(&(&self.task, &self.agent))
    }
}

fn seal(content: &impl Serialize) -> String {
    to_hex(&Sha256::digest(
        serde_json::to_vec(content).expect("this is plain data"),
    ))
}

// Sending

#[derive(Debug, Clone, Copy)]
pub struct NewTask<'a> {
    pub agent: &'a str,
    /// The other person's name.
    pub to: &'a str,
    pub title: &'a str,
    pub body: &'a str,
}

/// Saves a task. It waits for the person, unless `alone` asks to send it and they allowed that.
/// Returns the id and whether it is being sent.
pub fn draft(store: &Store, folder: &Path, new: NewTask, alone: bool) -> Result<(String, bool)> {
    let settings = store.settings()?;
    let project = settings.projects.containing(folder);
    let project = project.context("this folder is not in a shared project")?;
    let person = settings.people.iter().find(|person| person.name == new.to);
    let person = person.with_context(|| format!("nobody connected is called {:?}", new.to))?;
    let content = Content::new(project.name, new.title, new.body)?;
    let reasons = content.blocked(&settings);
    ensure!(
        reasons.is_empty(),
        "Blocked, and not saved: {}",
        reasons.join("; ")
    );

    let _lock = store.lock(LOCK)?;
    let sent = all_sent(store)?;
    ensure!(sent.len() < MAX_TASKS, "there are too many tasks already");
    let mut new = Sent {
        task: Task {
            id: new_id()?,
            to: person.machine,
            project: content.project,
            title: content.title,
            body: content.body,
            written_at: now(),
        },
        agent: clean_line("the agent's name", new.agent, 40)?,
        send: false,
        approval: None,
        progress: None,
        report: None,
    };
    new.send = alone && may_go_alone(&settings, &sent, &new);
    store.write(&file(SENT, &new.task.id), &new)?;
    Ok((new.task.id, new.send))
}

/// Whether the person allowed their agents to send this without asking.
fn may_go_alone(settings: &Settings, sent: &[Sent], one: &Sent) -> bool {
    let task = &one.task;
    let rule = settings.tasks.rule(&task.to, &task.project);
    let Some(limit) = rule.and_then(|rule| rule.send_per_day) else {
        return false;
    };
    let earlier = sent.iter().filter(|other| {
        other.send
            && other.approval.is_none()
            && other.task.id != task.id
            && (other.task.to, &other.task.project) == (task.to, &task.project)
            && other.task.written_at <= task.written_at
            && other.task.written_at + DAY > task.written_at
    });
    earlier.count() < limit
}

pub fn approve(store: &Store, approver: &Approver, id: &str, seal: &str) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let mut sent: Sent = find(store, SENT, id)?;
    ensure!(!sent.send, "this was already sent");
    ensure!(sent.seal() == seal, "this task has changed; read it again");
    let reasons = sent.task.content().blocked(&store.settings()?);
    ensure!(reasons.is_empty(), "this can't be sent: {}", reasons.join("; "));
    sent.approval = Some(approver.sign(Purpose::Task, &sent.task)?);
    sent.send = true;
    store.write(&file(SENT, id), &sent)
}

/// Deletes a draft, or the record of a task that is over.
pub fn forget(store: &Store, id: &str) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let sent: Sent = find(store, SENT, id)?;
    let over = matches!(sent.progress, Some(Progress::Finished | Progress::Ended { .. }));
    ensure!(!sent.send || over, "it was already sent");
    Ok(fs::remove_file(store.path(file(SENT, id)))?)
}

/// Everything that connected machines should know now.
pub fn outgoing(store: &Store, settings: &Settings) -> Result<Vec<(EndpointId, Message)>> {
    let (sent, received) = (all_sent(store)?, all_received(store)?);
    let mut messages = Vec::new();
    // An agent that works for someone else must not pass work on.
    let owner = store.owner()?;
    let old_keys = settings.key_changes.iter().map(|change| change.old_key.as_str());
    let keys: Vec<_> = [owner.public_key()].into_iter().chain(old_keys).collect();
    let busy = received.iter().any(|one| one.progress == Progress::Working);
    for one in &sent {
        let old = one.task.written_at + WAIT_SECONDS < now();
        let approved = match &one.approval {
            // Checked again, so that editing the file sends nothing.
            Some(signed) => keys.iter().any(|key| {
                open_signed::<Task>(key, Purpose::Task, signed).is_ok_and(|task| task == one.task)
            }),
            None => !busy && may_go_alone(settings, &sent, one),
        };
        if one.send
            && one.progress.is_none()
            && !old
            && approved
            && one.task.content().blocked(settings).is_empty()
        {
            messages.push((
                one.task.to,
                Message::Task {
                    task: one.task.clone(),
                    agent: one.agent.clone(),
                    approval: one.approval.clone(),
                },
            ));
        }
    }
    for one in received {
        // Checked again, because only an approved report may leave.
        let report = one.report_approval.filter(|signed| {
            keys.iter().any(|key| {
                open_signed::<Report>(key, Purpose::TaskReport, signed)
                    .is_ok_and(|report| report.task == one.task.id)
            })
        });
        messages.push((
            one.from,
            Message::Progress {
                id: one.task.id,
                progress: one.progress,
                report,
            },
        ));
    }
    Ok(messages)
}

/// Changes whenever [`outgoing`] could return something new for the same settings.
pub fn last_change(store: &Store) -> [Option<SystemTime>; 2] {
    [SENT, RECEIVED].map(|folder| fs::metadata(store.path(folder)).and_then(|m| m.modified()).ok())
}

// Receiving

/// Checks and saves something another person's machine sent.
pub fn receive(store: &Store, person: &Person, message: Message) -> Result<()> {
    match message {
        Message::KeyChanges(changes) => notes::receive(store, person, notes::Message::KeyChanges(changes)),
        Message::Task {
            task,
            agent,
            approval,
        } => receive_task(store, person, task, agent, approval),
        Message::Progress { id, progress, report } => receive_progress(store, person, &id, progress, report),
    }
}

fn receive_task(
    store: &Store,
    person: &Person,
    task: Task,
    agent: String,
    approval: Option<Signed>,
) -> Result<()> {
    task.check()?;
    ensure!(
        task.to == store.machine_key()?.public(),
        "this task is for another machine"
    );
    ensure!(clean_line("the agent", &agent, 40)? == agent, "extra spaces");
    if let Some(approval) = &approval {
        let signed: Task = open_by(store, person, Purpose::Task, approval)?;
        ensure!(signed == task, "the approval is for another task");
    }

    let _lock = store.lock(LOCK)?;
    if store.path(file(RECEIVED, &task.id)).exists() {
        return Ok(());
    }
    let known = all_received(store)?;
    let waiting = known
        .iter()
        .filter(|one| one.from == person.machine && one.progress == Progress::Waiting);
    if known.len() >= MAX_TASKS || waiting.count() >= MAX_WAITING_PER_PERSON {
        // Not an error, because that would also hold back what comes after it. It is sent again later.
        return Ok(());
    }
    let settings = store.settings()?;
    let taken = settings.tasks.program.is_some() && settings.projects.iter().any(|p| p.name == task.project);
    let progress = if taken {
        Progress::Waiting
    } else {
        Progress::Ended {
            reason: Reason::NotTaken,
        }
    };
    let new = Received {
        from: person.machine,
        agent,
        approval,
        received_at: now(),
        progress,
        start: None,
        in_advance: false,
        started_at: 0,
        stop: false,
        report: None,
        report_approval: None,
        branch: None,
        base: None,
        files: Vec::new(),
        problem: None,
        task,
    };
    store.write(&file(RECEIVED, &new.task.id), &new)
}

fn receive_progress(
    store: &Store,
    person: &Person,
    id: &str,
    progress: Progress,
    report: Option<Signed>,
) -> Result<()> {
    full_id(id)?;
    let _lock = store.lock(LOCK)?;
    // It may have been deleted here.
    let Some(old) = store.read::<Sent>(&file(SENT, id))? else {
        return Ok(());
    };
    ensure!(
        old.task.to == person.machine && old.send,
        "that task was sent to someone else"
    );
    let report = report
        .map(|signed| -> Result<String> {
            let report: Report = open_by(store, person, Purpose::TaskReport, &signed)?;
            ensure!(report.task == id, "that report is for another task");
            let content = Content::new(old.task.project.clone(), &old.task.title, &report.text)?;
            ensure!(content.body == report.text, "the report has extra spaces");
            Ok(report.text)
        })
        .transpose()?;
    let new = Sent {
        progress: Some(progress),
        report: report.or_else(|| old.report.clone()),
        ..old.clone()
    };
    if new != old {
        store.write(&file(SENT, id), &new)?;
    }
    Ok(())
}

/// Opens something signed by this person, also with a key from before they changed their password.
fn open_by<T: DeserializeOwned>(
    store: &Store,
    person: &Person,
    purpose: Purpose,
    signed: &Signed,
) -> Result<T> {
    let keys = notes::keys_of(store, person)?;
    let opened = keys.iter().find_map(|key| open_signed(key, purpose, signed).ok());
    opened.with_context(|| format!("{} did not approve this", person.name))
}

/// Whether the sender themselves approved it, checked now.
pub fn is_approved(store: &Store, person: &Person, one: &Received) -> bool {
    one.approval.as_ref().is_some_and(|signed| {
        open_by::<Task>(store, person, Purpose::Task, signed).is_ok_and(|task| task == one.task)
    })
}

/// Lets exactly this task start.
pub fn accept(store: &Store, approver: &Approver, id: &str, seal: &str, level: Level) -> Result<()> {
    change_received(store, id, |one| {
        ensure!(one.progress == Progress::Waiting, "it is no longer waiting");
        ensure!(one.seal() == seal, "this task has changed; read it again");
        let start = Start {
            task: self::seal(&one.task),
            level,
        };
        one.start = Some(approver.sign(Purpose::TaskStart, &start)?);
        Ok(())
    })
}

/// Turns a waiting task down, or stops one that is running.
pub fn end(store: &Store, id: &str) -> Result<()> {
    change_received(store, id, |one| {
        match one.progress {
            Progress::Waiting => {
                one.progress = Progress::Ended {
                    reason: Reason::Declined,
                }
            }
            Progress::Working => one.stop = true,
            _ => bail!("it is already over"),
        }
        Ok(())
    })
}

/// Lets the sender read what the agent wrote.
pub fn approve_report(store: &Store, approver: &Approver, id: &str, seal: &str) -> Result<()> {
    let settings = store.settings()?;
    change_received(store, id, |one| {
        ensure!(one.seal() == seal, "the report has changed; read it again");
        let text = one.report.clone().context("there is no report")?;
        let content = Content::new(one.task.project.clone(), &one.task.title, &text)?;
        let reasons = content.blocked(&settings);
        ensure!(reasons.is_empty(), "this can't be sent: {}", reasons.join("; "));
        let report = Report {
            task: one.task.id.clone(),
            text: content.body,
        };
        one.report_approval = Some(approver.sign(Purpose::TaskReport, &report)?);
        Ok(())
    })
}

pub(crate) fn change_received<T>(
    store: &Store,
    id: &str,
    change: impl FnOnce(&mut Received) -> Result<T>,
) -> Result<T> {
    let _lock = store.lock(LOCK)?;
    let mut one: Received = find(store, RECEIVED, id)?;
    let result = change(&mut one)?;
    store.write(&file(RECEIVED, id), &one)?;
    Ok(result)
}

/// Whether the person stopped this running task, or tasks altogether.
pub(crate) fn must_stop(store: &Store, id: &str) -> Result<bool> {
    let settings = store.settings()?;
    let one: Received = find(store, RECEIVED, id)?;
    let connected = settings.people.with_machine(&one.from).is_some();
    Ok(one.stop || !connected || settings.tasks.program.is_none())
}

/// The next task that may start now, and what its agent may do. Marks it as started.
pub(crate) fn start_next(store: &Store) -> Result<Option<(Received, Level)>> {
    if !store.path(RECEIVED).exists() {
        return Ok(None);
    }
    let settings = store.settings()?;
    if settings.tasks.program.is_none() {
        return Ok(None);
    }
    let owner = store.owner()?;
    let _lock = store.lock(LOCK)?;
    let mut all = all_received(store)?;
    all.sort_by_key(|one| one.received_at);
    let allowed = |one: &Received| -> Option<(Level, bool)> {
        settings.people.with_machine(&one.from)?;
        if let Some(signed) = &one.start {
            let start: Start = owner.open(Purpose::TaskStart, signed).ok()?;
            return (start.task == seal(&one.task)).then_some((start.level, false));
        }
        let rule = settings.tasks.rule(&one.from, &one.task.project)?;
        let accept = rule.accept.as_ref()?;
        let today = all.iter().filter(|other| {
            other.in_advance
                && other.started_at + DAY > now()
                && (other.from, &other.task.project) == (one.from, &one.task.project)
        });
        (now() < accept.until && today.count() < accept.per_day).then_some((Level::Edit, true))
    };
    let next = all.iter().find_map(|one| {
        let ready = one.progress == Progress::Waiting && one.received_at + WAIT_SECONDS > now();
        ready.then(|| allowed(one)).flatten().map(|found| (one, found))
    });
    let Some((one, (level, in_advance))) = next else {
        return Ok(None);
    };
    let one = Received {
        progress: Progress::Working,
        started_at: now(),
        in_advance,
        ..one.clone()
    };
    store.write(&file(RECEIVED, &one.task.id), &one)?;
    Ok(Some((one, level)))
}

/// Ends what is too old, and deletes what nobody needs any more.
pub fn tidy(store: &Store, settings: &Settings) -> Result<()> {
    if !store.path("tasks").exists() {
        return Ok(());
    }
    let _lock = store.lock(LOCK)?;
    for one in all_received(store)? {
        let path = file(RECEIVED, &one.task.id);
        let gone = settings.people.with_machine(&one.from).is_none();
        if one.progress != Progress::Working && (gone || one.received_at + KEEP_SECONDS < now()) {
            fs::remove_file(store.path(path))?;
        } else if one.progress == Progress::Waiting && one.received_at + WAIT_SECONDS < now() {
            let progress = Progress::Ended {
                reason: Reason::Expired,
            };
            store.write(&path, &Received { progress, ..one })?;
        }
    }
    for one in all_sent(store)? {
        let path = file(SENT, &one.task.id);
        let gone = settings.people.with_machine(&one.task.to).is_none();
        if gone || one.task.written_at + KEEP_SECONDS < now() {
            fs::remove_file(store.path(path))?;
        } else if one.send && one.progress.is_none() && one.task.written_at + WAIT_SECONDS < now() {
            let progress = Some(Progress::Ended {
                reason: Reason::Expired,
            });
            store.write(&path, &Sent { progress, ..one })?;
        }
    }
    Ok(())
}

// Files

/// Newest first. Anything unsuitable is skipped, because the files could have been written by anything.
pub fn all_sent(store: &Store) -> Result<Vec<Sent>> {
    let mut all: Vec<Sent> = read_all(store, SENT, |one: &Sent| &one.task.id)?;
    all.retain(|one| one.task.check().is_ok() && clean_line("agent", &one.agent, 40).is_ok());
    all.sort_by_key(|one| std::cmp::Reverse(one.task.written_at));
    Ok(all)
}

/// Newest first.
pub fn all_received(store: &Store) -> Result<Vec<Received>> {
    let mut all: Vec<Received> = read_all(store, RECEIVED, |one: &Received| &one.task.id)?;
    all.retain(|one| one.task.check().is_ok() && clean_line("agent", &one.agent, 40).is_ok());
    all.sort_by_key(|one| std::cmp::Reverse(one.received_at));
    Ok(all)
}

fn read_all<T: DeserializeOwned>(
    store: &Store,
    folder: &str,
    id_of: impl Fn(&T) -> &String,
) -> Result<Vec<T>> {
    let ids = notes::ids(store, folder)?.into_iter();
    Ok(ids
        .filter_map(|id| {
            let one = store.read::<T>(&file(folder, &id)).ok().flatten()?;
            (*id_of(&one) == id).then_some(one)
        })
        .collect())
}

fn find<T: DeserializeOwned>(store: &Store, folder: &str, id: &str) -> Result<T> {
    full_id(id)?;
    store.read(&file(folder, id))?.context("that task is gone")
}

fn file(folder: &str, id: &str) -> PathBuf {
    Path::new(folder).join(format!("{id}.json"))
}
