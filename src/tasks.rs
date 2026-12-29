//! Work that people send to each other's agents.
//!
//! Nothing runs unless the receiving person turned tasks on and either approved this very task or
//! allowed the sender in advance. Both are signed with their approval key, and [`crate::runner`] checks
//! them again right before it starts, so editing the files here starts nothing.
//!
//! An agent can only draft a task, unless its person allowed free sharing with someone.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail, ensure};
use iroh::EndpointId;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use crate::approval::{Approver, Purpose, Signed, open_free, open_signed, sign_freely, to_hex};
use crate::links::{Listing, label};
use crate::notes::{self, Content, full_id, new_id};
use crate::projects::Sees;
use crate::settings::{KeyChange, Person, Settings};
use crate::status::clean_line;
use crate::store::{Store, now};
use crate::workers::Worker;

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
    /// Whether this machine takes tasks. An agent in an open session can then work on them.
    #[serde(default, alias = "in_session")]
    pub take: bool,
    /// An agent that Thisbe may also start itself, without the person watching.
    #[serde(default)]
    pub background: Option<Worker>,
    /// How long one task may run in the background.
    pub minutes: u64,
    pub rules: Vec<Rule>,
    /// Projects where open agents look for tasks and notes themselves.
    #[serde(default)]
    pub alone: Vec<Alone>,
}

/// Open agents in this project keep looking for work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alone {
    pub project: String,
    /// They stop after this long without anything to do.
    pub idle_hours: u64,
    /// The only agent that does this, by the name its program gives. Any one if it is missing.
    #[serde(default)]
    pub lead: Option<String>,
}

impl Alone {
    pub fn is_for(&self, agent: &str) -> bool {
        self.lead.as_deref().is_none_or(|lead| same_agent(lead, agent))
    }
}

/// Whether two names are the same program, which may write its own with other capitals or spaces.
pub fn same_agent(one: &str, other: &str) -> bool {
    let letters = |name: &str| -> String {
        let name = name.chars().filter(|c| c.is_alphanumeric());
        name.flat_map(char::to_lowercase).collect()
    };
    one == other || (!letters(one).is_empty() && letters(one) == letters(other))
}

pub const IDLE_HOURS: u64 = 8;
const MOST_IDLE_HOURS: u64 = 72;

/// What the person allowed for one other person and project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub machine: EndpointId,
    pub project: String,
    /// The person's own side sends notes, tasks and reports without asking.
    #[serde(default)]
    pub share: bool,
    /// Their tasks start without asking.
    pub accept: Option<Accept>,
    /// How many tasks a day may be sent without asking, or 0 for no limit.
    pub send_per_day: Option<usize>,
}

impl Rule {
    /// Notes, tasks and reports go to this machine without asking. If `accept`, its tasks also start here.
    pub fn free(machine: EndpointId, project: String, accept: bool) -> Self {
        Rule {
            machine,
            project,
            share: true,
            accept: accept.then_some(Accept {
                until: None,
                per_day: STARTS_PER_DAY,
            }),
            send_per_day: Some(FREE_TASKS_PER_DAY),
        }
    }
}

/// Always with [`Level::Edit`]. More than that needs an approval for each task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accept {
    /// If set, the permission ends then.
    #[serde(default)]
    pub until: Option<u64>,
    /// 0 for no limit.
    pub per_day: usize,
}

/// What the page suggests. One task may lead to another, so no limit has to be chosen.
pub const FREE_TASKS_PER_DAY: usize = 20;
pub const STARTS_PER_DAY: usize = 5;

/// Whether one more is allowed today.
fn below(limit: usize, count: usize) -> bool {
    limit == 0 || count < limit
}

impl TaskSettings {
    /// The agent for the background, unless no tasks are taken.
    pub fn worker(&self) -> Option<&Worker> {
        self.background.as_ref().filter(|_| self.take)
    }

    fn rule(&self, machine: &EndpointId, project: &str) -> Option<&Rule> {
        self.rules
            .iter()
            .find(|rule| rule.machine == *machine && rule.project == project)
    }

    /// Whether notes and reports about this project may go to this machine without asking.
    pub fn shares_freely(&self, machine: &EndpointId, project: &str) -> bool {
        self.rule(machine, project).is_some_and(|rule| rule.share)
    }

    /// Whether open agents look for work in this project themselves.
    pub fn alone(&self, project: &str) -> Option<&Alone> {
        self.alone.iter().find(|one| self.take && one.project == project)
    }

    pub fn stop_alone(&mut self, project: &str) {
        self.alone.retain(|one| one.project != project);
    }

    /// Replaces what was allowed for this person and project.
    pub fn allow(&mut self, rule: Rule) {
        self.rules
            .retain(|old| old.machine != rule.machine || old.project != rule.project);
        if rule.share || rule.accept.is_some() || rule.send_per_day.is_some() {
            self.rules.push(rule);
        }
    }
}

impl Settings {
    /// Lets open agents look for work in a project themselves, or no longer. They need tasks for that.
    pub fn work_alone(&mut self, new: Alone) -> Result<()> {
        let Alone {
            project,
            idle_hours,
            lead,
        } = &new;
        ensure!(
            self.projects.iter().any(|one| one.name == *project),
            "no shared project is called {project:?}"
        );
        ensure!(
            (1..=MOST_IDLE_HOURS).contains(idle_hours),
            "choose between 1 and {MOST_IDLE_HOURS} hours"
        );
        if let Some(lead) = lead {
            clean_line("the agent's name", lead, 40)?;
        }
        self.tasks.take = true;
        self.tasks.stop_alone(project);
        self.tasks.alone.push(new);
        Ok(())
    }

    /// Whether the background agent may work on a task from this machine.
    pub fn may_run(&self, level: Level, from: &EndpointId) -> bool {
        let worker = self.tasks.worker();
        worker.is_some_and(|worker| worker.may(level, self.is_mine(from)))
    }

    /// Whether tasks from this machine that were allowed in advance start in the background.
    pub fn starts_alone(&self, from: &EndpointId) -> bool {
        self.may_run(Level::Edit, from)
    }
}

/// What the agent may do while it works on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Read and change files in its own copy of the project, without internet. If the agent can run commands,
    /// they have the same limits.
    Edit,
    /// Whatever the person's own agent may do. Only for tasks from their own computers.
    Full,
    /// Not started by Thisbe: an agent in a session that the person has open works on it, with any limits
    /// and questions it always has. So this works with every agent that can use Thisbe's tools.
    Session,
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

/// Why a task hasn't started yet, for its sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitsFor {
    /// The person has to approve it.
    Approval,
    /// It is allowed, but an agent that is open there has to take it.
    Agent,
    /// It would be allowed, but not that many a day.
    Limit,
    /// The background agent there takes it next.
    Turn,
    /// From a newer version.
    #[serde(other)]
    Unknown,
}

/// Fixed texts only, because an error message could say something about the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NotTaken,
    Declined,
    Expired,
    Stopped,
    /// The sender took it back before it started.
    Withdrawn,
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
        /// The sender took back the task with this id, and the rest is a placeholder. It isn't a message of
        /// its own, because older versions would refuse that and then get nothing else. They ignore this.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        withdrawn: bool,
        /// What the project is called there, because the task can arrive before the status that says so.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        listed: Option<Box<Listing>>,
    },
    Progress {
        id: String,
        progress: Progress,
        report: Option<Signed>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        waits_for: Option<WaitsFor>,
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
            topic: None,
            closes: Vec::new(),
            close_versions: Vec::new(),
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
    /// Taken back. Until the other machine knows, it may still start there.
    #[serde(default)]
    pub withdrawn: bool,
    /// Only while it waits, and only from newer versions.
    #[serde(default)]
    pub waits_for: Option<WaitsFor>,
}

/// A task for this machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Received {
    pub from: EndpointId,
    pub task: Task,
    /// What the project was called here when it came, if that was something else.
    #[serde(default)]
    here: Option<String>,
    pub agent: String,
    pub approval: Option<Signed>,
    pub received_at: u64,
    pub progress: Progress,
    /// The person's own signature under [`Start`].
    start: Option<Signed>,
    /// Whether it started because the sender was allowed in advance.
    #[serde(default)]
    pub in_advance: bool,
    /// Whether it is for a session that the person has open. [`Start`] decides, and this is only shown.
    #[serde(default)]
    pub in_session: bool,
    /// Whether an open session got it already.
    #[serde(default)]
    pub handed_out: bool,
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

/// A task on one of the person's computers, as their other ones show it. Nothing can be done with it there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    pub id: String,
    /// Whether it is for someone else, and not from them.
    pub sent: bool,
    /// The other person's name on that computer.
    pub person: String,
    pub agent: String,
    pub project: String,
    pub title: String,
    pub body: String,
    pub at: u64,
    pub draft: bool,
    pub approved: bool,
    pub withdrawn: bool,
    pub progress: Option<Progress>,
    pub waits_for: Option<WaitsFor>,
    pub report: Option<String>,
}

const MAX_SHOWN: usize = 50;
const SHOWN: &str = "tasks.json";

impl Shown {
    fn check(&self) -> Result<()> {
        full_id(&self.id)?;
        for name in [&self.person, &self.agent] {
            ensure!(
                clean_line("a name", name, 40)? == *name,
                "a name has extra spaces"
            );
        }
        Content::new(self.project.clone(), &self.title, &self.body)?.check()?;
        let report = self.report.as_deref().map(notes::clean_body);
        report.transpose().map(drop)
    }
}

/// The newest tasks here, for the person's other computers. Each one has to pass the same scan as if it were
/// sent to someone else.
pub(crate) fn overview(store: &Store, settings: &Settings) -> Result<Vec<Shown>> {
    if !store.path("tasks").exists() {
        return Ok(Vec::new());
    }
    let person = |machine: EndpointId| settings.people.with_machine(&machine);
    let passes = |task: &Task, project: &str| {
        let project = project.to_owned();
        let content = Content {
            project,
            ..task.content()
        };
        content.blocked(settings).is_empty()
    };
    let mut all = Vec::new();
    for one in all_sent(store)? {
        if let Some(person) = person(one.task.to).filter(|_| passes(&one.task, &one.task.project)) {
            all.push(Shown {
                sent: true,
                person: person.name.clone(),
                draft: !one.send,
                approved: one.approval.is_some(),
                withdrawn: one.withdrawn,
                progress: one.progress,
                waits_for: one.waits_for,
                report: one.report,
                project: settings.projects.now(&one.task.project).to_owned(),
                ..Shown::new(one.task, one.agent)
            });
        }
    }
    let received = all_received(store)?;
    let not_taken = Progress::Ended {
        reason: Reason::NotTaken,
    };
    for one in received.iter().filter(|one| one.progress != not_taken) {
        if let Some(person) = person(one.from).filter(|_| passes(&one.task, one.project())) {
            let may_show = crate::runner::report_blocked(settings, one).is_empty();
            all.push(Shown {
                person: person.name.clone(),
                approved: is_approved(store, person, one),
                progress: Some(one.progress.clone()),
                waits_for: waits_for(settings, &received, one),
                report: one.report.clone().filter(|_| may_show),
                project: settings.projects.now(one.project()).to_owned(),
                ..Shown::new(one.task.clone(), one.agent.clone())
            });
        }
    }
    all.sort_by_key(|one| std::cmp::Reverse(one.at));
    all.truncate(MAX_SHOWN);
    Ok(all)
}

impl Shown {
    fn new(task: Task, agent: String) -> Self {
        Shown {
            id: task.id,
            sent: false,
            person: String::new(),
            agent,
            project: task.project,
            title: task.title,
            body: task.body,
            at: task.written_at,
            draft: false,
            approved: false,
            withdrawn: false,
            progress: None,
            waits_for: None,
            report: None,
        }
    }
}

/// Keeps what one of the person's own computers shows.
pub(crate) fn receive_overview(store: &Store, computer: &Person, all: serde_json::Value) -> Result<()> {
    ensure!(computer.mine, "only the person's own computers show their tasks");
    let all: Vec<Shown> = serde_json::from_value(all)?;
    ensure!(all.len() <= MAX_SHOWN, "too many tasks");
    all.iter().try_for_each(Shown::check)?;
    store.write(&crate::inbox::file_of(&computer.machine, SHOWN), &all)
}

/// The tasks on the person's other computers, each with the computer's name. Without those that are here too.
pub fn elsewhere(store: &Store, settings: &Settings) -> Result<Vec<(String, Shown)>> {
    let sent = all_sent(store)?.into_iter().map(|one| one.task.id);
    let received = all_received(store)?.into_iter().map(|one| one.task.id);
    let mut known: HashSet<String> = sent.chain(received).collect();
    let mut found = Vec::new();
    for computer in settings.people.iter().filter(|person| person.mine) {
        let file = crate::inbox::file_of(&computer.machine, SHOWN);
        let all: Vec<Shown> = store.read(&file)?.unwrap_or_default();
        let listed = crate::inbox::latest(store, &computer.machine)?.projects;
        for mut one in all.into_iter().filter(|one| known.insert(one.id.clone())) {
            let here = (settings.links).named(&settings.projects, &computer.machine, &listed, &one.project);
            one.project = label(&settings.projects, here, &computer.name, &one.project);
            found.push((computer.name.clone(), one));
        }
    }
    Ok(found)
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
        seal(&(&self.from, &self.task, &self.agent, &self.report, &self.here))
    }

    /// What the person approves when it may start: the task, and in which project.
    fn start_seal(&self) -> String {
        match &self.here {
            None => seal(&self.task),
            Some(here) => seal(&(&self.task, here)),
        }
    }

    /// The name of its project here, as it was then.
    pub fn project(&self) -> &str {
        self.here.as_deref().unwrap_or(&self.task.project)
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
    ensure!(
        settings.is_shown(&person.machine, &project.name),
        "your user doesn't share this project with {:?}; they can change that in Thisbe's settings",
        person.name
    );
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
        withdrawn: false,
        waits_for: None,
    };
    new.send = alone && may_go_alone(&settings, &sent, &new);
    store.write(&file(SENT, &new.task.id), &new)?;
    Ok((new.task.id, new.send))
}

/// Whether the person allowed their agents to send this without asking.
fn may_go_alone(settings: &Settings, sent: &[Sent], one: &Sent) -> bool {
    let task = &one.task;
    let now = |task: &Task| settings.projects.now(&task.project).to_owned();
    let rule = settings.tasks.rule(&task.to, &now(task));
    let Some(limit) = rule.and_then(|rule| rule.send_per_day) else {
        return false;
    };
    let earlier = sent.iter().filter(|other| {
        other.send
            && other.approval.is_none()
            && other.task.id != task.id
            && (other.task.to, now(&other.task)) == (task.to, now(task))
            && other.task.written_at <= task.written_at
            && other.task.written_at + DAY > task.written_at
    });
    below(limit, earlier.count())
}

/// Sends a draft without a password, if the person allowed that for the receiver.
pub fn send_freely(store: &Store, id: &str, seal: &str) -> Result<()> {
    let settings = store.settings()?;
    let _lock = store.lock(LOCK)?;
    let mut one: Sent = find(store, SENT, id)?;
    ensure!(!one.send, "this was already sent");
    ensure!(one.seal() == seal, "this task has changed; read it again");
    let reasons = one.task.content().blocked(&settings);
    ensure!(reasons.is_empty(), "this can't be sent: {}", reasons.join("; "));
    ensure!(
        may_go_alone(&settings, &all_sent(store)?, &one),
        "this needs your approval, because today's limit is reached or it isn't allowed"
    );
    one.send = true;
    store.write(&file(SENT, id), &one)
}

/// Whether an agent is working on someone else's task now. Nothing is shared freely meanwhile.
pub(crate) fn is_busy(store: &Store) -> Result<bool> {
    let mut all = all_received(store)?.into_iter();
    Ok(all.any(|one| runs_alone(&one)))
}

/// Whether an agent is working on it now without the person.
pub(crate) fn runs_alone(one: &Received) -> bool {
    one.progress == Progress::Working && !one.in_session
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

/// Takes back a task that nobody started yet. An agent alone may only do that with what it sent alone.
pub fn withdraw(store: &Store, id: &str, alone: bool) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let mut sent: Sent = find(store, SENT, id)?;
    ensure!(sent.send, "this wasn't sent yet");
    ensure!(
        matches!(sent.progress, None | Some(Progress::Waiting)),
        "it already started or is over"
    );
    ensure!(
        !alone || sent.approval.is_none(),
        "your user approved this task, so only they can take it back, on the web page"
    );
    sent.withdrawn = true;
    store.write(&file(SENT, id), &sent)
}

/// Takes back what nobody started, and refuses what still waits here, where someone gets nothing of the project
/// any more. Returns how many tasks were taken back.
pub fn let_go(store: &Store, settings: &Settings) -> Result<usize> {
    let _lock = store.lock(LOCK)?;
    let mut count = 0;
    for one in all_sent(store)? {
        let open = matches!(one.progress, None | Some(Progress::Waiting));
        if one.send && !one.withdrawn && open && !settings.is_shown(&one.task.to, &one.task.project) {
            count += 1;
            let path = file(SENT, &one.task.id);
            store.write(
                &path,
                &Sent {
                    withdrawn: true,
                    ..one
                },
            )?;
        }
    }
    for one in all_received(store)? {
        if one.progress == Progress::Waiting && !settings.is_shown(&one.from, one.project()) {
            let progress = Progress::Ended {
                reason: Reason::NotTaken,
            };
            store.write(&file(RECEIVED, &one.task.id), &Received { progress, ..one })?;
        }
    }
    Ok(count)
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
    let me = store.machine_key()?.public();
    let listed = |task: &Task| {
        let project = settings.projects.now(&task.project);
        let all = settings
            .projects
            .listed_for(settings.people.with_machine(&task.to)?, &settings.private_words);
        all.into_iter().find(|one| one.name == project)
    };
    let busy = received.iter().any(runs_alone);
    for one in &sent {
        let old = one.task.written_at + WAIT_SECONDS < now();
        if one.withdrawn || !settings.is_shown(&one.task.to, &one.task.project) {
            // Only to a machine that has it, because an older version would take it for a new task.
            if one.progress == Some(Progress::Waiting) && !old {
                messages.push((one.task.to, withdrawal(&one.task)));
            }
            continue;
        }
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
                    withdrawn: false,
                    listed: listed(&one.task).map(Box::new),
                },
            ));
        }
    }
    let waits: Vec<_> = received
        .iter()
        .map(|one| waits_for(settings, &received, one))
        .collect();
    for (one, waits_for) in received.into_iter().zip(waits) {
        // Checked again, because only an approved report may leave.
        let shown = settings.is_shown(&one.from, one.project());
        let report = one.report_approval.clone().filter(|_| shown).filter(|signed| {
            keys.iter().any(|key| {
                open_signed::<Report>(key, Purpose::TaskReport, signed)
                    .is_ok_and(|report| report.task == one.task.id)
            }) || (settings.shares_freely(&one.from, one.project())
                && open_free::<Report>(&me, Purpose::FreeReport, signed).is_ok_and(|report| {
                    report.task == one.task.id && report_is_clean(settings, &one, &report)
                }))
        });
        messages.push((
            one.from,
            Message::Progress {
                id: one.task.id,
                progress: one.progress,
                report,
                waits_for,
            },
        ));
    }
    Ok(messages)
}

/// Says nothing about the task again, except which one it is.
fn withdrawal(task: &Task) -> Message {
    let gone = "Taken back".to_owned();
    Message::Task {
        task: Task {
            title: gone.clone(),
            body: gone.clone(),
            ..task.clone()
        },
        agent: gone,
        approval: None,
        withdrawn: true,
        listed: None,
    }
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
            withdrawn: true,
            ..
        } => receive_withdrawal(store, person, &task.id),
        Message::Task {
            task,
            agent,
            approval,
            withdrawn: false,
            listed,
        } => receive_task(store, person, task, agent, approval, listed.map(|one| *one)),
        Message::Progress {
            id,
            progress,
            report,
            waits_for,
        } => {
            let waits_for = waits_for.filter(|_| progress == Progress::Waiting);
            receive_progress(store, person, &id, progress, waits_for, report)
        }
    }
}

fn receive_task(
    store: &Store,
    person: &Person,
    task: Task,
    agent: String,
    approval: Option<Signed>,
    listed: Option<Listing>,
) -> Result<()> {
    task.check()?;
    listed.iter().try_for_each(Listing::check)?;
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
    // Someone who gets nothing of the project gets the same answer as if there were none.
    let listed = match listed {
        Some(one) => vec![one],
        None => crate::inbox::latest(store, &person.machine)?.projects,
    };
    let project = (settings.links).named(&settings.projects, &person.machine, &listed, &task.project);
    let taken = settings.tasks.take && project.is_some_and(|project| project.sees(person) != Sees::Nothing);
    let here = project
        .map(|project| project.name.clone())
        .filter(|name| *name != task.project);
    let progress = if taken {
        Progress::Waiting
    } else {
        Progress::Ended {
            reason: Reason::NotTaken,
        }
    };
    let new = Received {
        from: person.machine,
        here,
        agent,
        approval,
        received_at: now(),
        progress,
        start: None,
        in_advance: false,
        in_session: false,
        handed_out: false,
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

/// The answer that comes back tells the sender whether it was in time.
fn receive_withdrawal(store: &Store, person: &Person, id: &str) -> Result<()> {
    full_id(id)?;
    let _lock = store.lock(LOCK)?;
    let Some(one) = store.read::<Received>(&file(RECEIVED, id))? else {
        return Ok(());
    };
    ensure!(one.from == person.machine, "someone else sent that task");
    if one.progress != Progress::Waiting {
        return Ok(());
    }
    let progress = Progress::Ended {
        reason: Reason::Withdrawn,
    };
    store.write(&file(RECEIVED, id), &Received { progress, ..one })
}

fn receive_progress(
    store: &Store,
    person: &Person,
    id: &str,
    progress: Progress,
    waits_for: Option<WaitsFor>,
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
            let report: Report = open_by(store, person, Purpose::TaskReport, &signed)
                .or_else(|_| open_free(&person.machine, Purpose::FreeReport, &signed))?;
            ensure!(report.task == id, "that report is for another task");
            let content = Content::new(old.task.project.clone(), &old.task.title, &report.text)?;
            ensure!(content.body == report.text, "the report has extra spaces");
            Ok(report.text)
        })
        .transpose()?;
    let new = Sent {
        progress: Some(progress),
        waits_for,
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
            task: one.start_seal(),
            level,
        };
        one.start = Some(approver.sign(Purpose::TaskStart, &start)?);
        if level == Level::Session {
            one.in_session = true;
            one.progress = Progress::Working;
            one.started_at = now();
        }
        Ok(())
    })
}

/// The tasks in this project that an open session may work on, oldest first.
pub fn for_session(store: &Store, folder: &Path) -> Result<Vec<Received>> {
    let settings = store.settings()?;
    let project = settings.projects.containing(folder);
    let project = project.context("this folder is not in a shared project")?;
    let owner = store.owner()?;
    let me = store.machine_key()?.public();
    let mut all = all_received(store)?;
    let allowed = |one: &Received| {
        // What was approved on another computer of the person doesn't start here.
        if one.task.to != me
            || settings.projects.now(one.project()) != project.name
            || !settings.is_shown(&one.from, &project.name)
        {
            return false;
        }
        // Checked again, so that editing the file approves nothing.
        if let Some(signed) = &one.start {
            let start = owner.open::<Start>(Purpose::TaskStart, signed);
            return one.progress == Progress::Working
                && start.is_ok_and(|start| start.level == Level::Session && start.task == one.start_seal());
        }
        // Allowed in advance. If they can start in the background, that is where they run.
        settings.tasks.take
            && !settings.starts_alone(&one.from)
            && match one.progress {
                Progress::Working => one.in_advance && one.in_session,
                Progress::Waiting => may_start(&settings, &all, one),
                _ => false,
            }
    };
    let found: Vec<bool> = all.iter().map(allowed).collect();
    let mut found = found.into_iter();
    all.retain(|_| found.next().unwrap_or_default());
    all.reverse();
    Ok(all)
}

/// Ends a task that an open session worked on. Returns whether the report is sent without asking.
pub fn finish(store: &Store, folder: &Path, id: &str, report: &str) -> Result<bool> {
    let mut known = for_session(store, folder)?.into_iter();
    let one = known
        .find(|one| id.len() >= 8 && one.task.id.starts_with(id))
        .context("your user approved no such task for this project")?;
    let content = Content::new(one.project().to_owned(), &one.task.title, report)?;
    let task = one.task;
    let reasons = content.blocked(&store.settings()?);
    ensure!(
        reasons.is_empty(),
        "Blocked, and not saved: {}",
        reasons.join("; ")
    );
    change_received(store, &task.id, |one| {
        ensure!(one.progress == Progress::Working, "it is already over");
        one.progress = Progress::Finished;
        one.report = Some(content.body);
        Ok(())
    })?;
    share_report(store, &task.id)?;
    Ok(find::<Received>(store, RECEIVED, &task.id)?.report_shared())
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
            Progress::Working if one.in_session => {
                one.progress = Progress::Ended {
                    reason: Reason::Stopped,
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
        let content = Content::new(one.project().to_owned(), &one.task.title, &text)?;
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

/// Sends the report without asking, if the person allowed that for the sender. Not for an agent that worked
/// alone and could reach everything, because the task itself comes from someone else.
pub(crate) fn share_report(store: &Store, id: &str) -> Result<()> {
    let settings = store.settings()?;
    let key = store.machine_key()?;
    change_received(store, id, |one| {
        let Some(text) = one.report.clone() else {
            return Ok(());
        };
        let report = Report {
            task: id.to_owned(),
            text,
        };
        if settings.shares_freely(&one.from, one.project()) && report_is_clean(&settings, one, &report) {
            one.report_approval = Some(sign_freely(&key, Purpose::FreeReport, &report)?);
        }
        Ok(())
    })
}

fn report_is_clean(settings: &Settings, one: &Received, report: &Report) -> bool {
    Content::new(one.project().to_owned(), &one.task.title, &report.text)
        .is_ok_and(|content| content.body == report.text && content.blocked(settings).is_empty())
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
    Ok(one.stop || !connected || settings.tasks.worker().is_none())
}

/// Whether the person allowed the sender's tasks in advance, and today's limit is not reached.
fn may_start(settings: &Settings, all: &[Received], one: &Received) -> bool {
    let name = |one: &Received| settings.projects.now(one.project()).to_owned();
    let rule = settings.tasks.rule(&one.from, &name(one));
    let Some(accept) = rule.and_then(|rule| rule.accept.as_ref()) else {
        return false;
    };
    let today = all.iter().filter(|other| {
        other.in_advance
            && other.started_at + DAY > now()
            && (other.from, name(other)) == (one.from, name(one))
    });
    accept.until.is_none_or(|until| now() < until) && below(accept.per_day, today.count())
}

/// Why this task hasn't started, if it waits.
pub fn waits_for(settings: &Settings, all: &[Received], one: &Received) -> Option<WaitsFor> {
    if one.progress != Progress::Waiting {
        return None;
    }
    if one.start.is_some() {
        return Some(WaitsFor::Turn);
    }
    let name = |one: &Received| settings.projects.now(one.project()).to_owned();
    let rule = settings.tasks.rule(&one.from, &name(one));
    let accept = rule.and_then(|rule| rule.accept.as_ref());
    let allowed = accept.is_some_and(|accept| accept.until.is_none_or(|until| now() < until));
    Some(if !allowed {
        WaitsFor::Approval
    } else if !may_start(settings, all, one) {
        WaitsFor::Limit
    } else if settings.starts_alone(&one.from) {
        WaitsFor::Turn
    } else {
        WaitsFor::Agent
    })
}

/// The tasks for an open session in this project that none has got yet.
pub fn new_for_session(store: &Store, folder: &Path) -> Result<Vec<String>> {
    if !store.path(RECEIVED).exists() {
        return Ok(Vec::new());
    }
    let ready = for_session(store, folder)?.into_iter();
    Ok(ready
        .filter(|one| !one.handed_out)
        .map(|one| one.task.id)
        .collect())
}

/// Hands the next task to an open session, first one that no other has got. Returns how many more there are.
pub fn take_next(store: &Store, folder: &Path) -> Result<Option<(Received, usize)>> {
    let waiting = for_session(store, folder)?;
    let new = waiting.iter().find(|one| !one.handed_out);
    let Some(one) = new.or(waiting.first()) else {
        return Ok(None);
    };
    if !one.handed_out {
        change_received(store, &one.task.id, |now_kept| {
            ensure!(
                now_kept.progress == one.progress && !now_kept.handed_out,
                "another session just took it"
            );
            now_kept.handed_out = true;
            if now_kept.progress == Progress::Waiting {
                now_kept.progress = Progress::Working;
                now_kept.in_advance = true;
                now_kept.in_session = true;
                now_kept.started_at = now();
            }
            Ok(())
        })?;
    }
    Ok(Some((one.clone(), waiting.len() - 1)))
}

/// The next task that may start now, and what its agent may do. Marks it as started.
pub(crate) fn start_next(store: &Store) -> Result<Option<(Received, Level)>> {
    if !store.path(RECEIVED).exists() {
        return Ok(None);
    }
    let settings = store.settings()?;
    if settings.tasks.worker().is_none() {
        return Ok(None);
    }
    let owner = store.owner()?;
    let me = store.machine_key()?.public();
    let _lock = store.lock(LOCK)?;
    let mut all = all_received(store)?;
    // What was approved on another computer of the person doesn't start here.
    all.retain(|one| one.task.to == me);
    all.sort_by_key(|one| one.received_at);
    let allowed = |one: &Received| -> Option<(Level, bool)> {
        if !settings.is_shown(&one.from, one.project()) {
            return None;
        }
        if let Some(signed) = &one.start {
            let start: Start = owner.open(Purpose::TaskStart, signed).ok()?;
            let ours = start.level != Level::Session && start.task == one.start_seal();
            return ours.then_some((start.level, false));
        }
        (settings.starts_alone(&one.from) && may_start(&settings, &all, one)).then_some((Level::Edit, true))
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
        if !runs_alone(&one) && (gone || one.received_at + KEEP_SECONDS < now()) {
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
