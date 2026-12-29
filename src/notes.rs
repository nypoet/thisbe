//! Notes that people share about a project.
//!
//! An agent can only write a draft. The person approves the exact text, which signs it. If they allowed free
//! sharing with someone, the machine signs notes for that person instead, without asking. Everyone who
//! receives a note checks the signature, on arrival and whenever it is read, so only the author can change
//! or remove it, and an agent can never change what its person approved.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail, ensure};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::approval::{Approver, Owner, Purpose, Signed, open_free, open_signed, sign_freely, to_hex};
use crate::links::label;
use crate::projects::Sees;
use crate::settings::{KeyChange, Person, Settings};
use crate::status::{block_reasons, clean_line, is_hidden, mentions_home_folder};
use crate::store::{Store, now};
use crate::tasks;

pub const MAX_TITLE: usize = 100;
pub const MAX_BODY: usize = 8000;
pub const MAX_TOPIC: usize = 60;
/// How many notes one summary can close.
const MAX_CLOSES: usize = 300;
/// Per person, including removed ones.
const MAX_NOTES: usize = 1000;
const MAX_DRAFTS: usize = 50;
/// Shared without asking. Stops agents that keep answering each other.
const MAX_FREE_PER_DAY: usize = 50;
const MAX_KEY_CHANGES: usize = 100;

const LOCK: &str = "notes";
const MINE: &str = "notes/mine";
const DRAFTS: &str = "notes/drafts";
const RECEIVED: &str = "notes/received";
const HIDDEN: &str = "notes/hidden.json";
/// Summaries that don't close anything on this machine, because the person opened their topic again.
const REOPENED: &str = "notes/reopened.json";
const KEYS: &str = "keys.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub id: String,
    /// Goes up with every change, so an older version never replaces a newer one.
    pub version: u64,
    pub written_at: u64,
    /// `None` once the author has removed it. Nothing else about it is kept or sent.
    pub content: Option<Content>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    pub project: String,
    pub title: String,
    pub body: String,
    /// The id of the note this answers.
    pub reply_to: Option<String>,
    /// The feature, issue or milestone it is about. An answer without one belongs to the topic of what it
    /// answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// The ids of the notes that this one sums up. They move out of the way, but nothing is deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closes: Vec<String>,
    /// Versions seen when drafting, in the same order as closes. Older summaries have no list.
    /// A missing note when revising a summary has no known version and stays open if it returns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub close_versions: Vec<Option<u64>>,
}

/// Waiting for the person. Never leaves this machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub content: Content,
    /// The id of the person's own note that this is a new version of.
    pub replaces: Option<String>,
    pub agent: String,
    pub written_at: u64,
}

impl Note {
    /// Applies the author's rules again, because the author's program may be different or modified.
    fn check(&self) -> Result<()> {
        full_id(&self.id)?;
        self.content.iter().try_for_each(Content::check)
    }
}

impl Content {
    /// Text for others that isn't a note, under the same rules.
    pub(crate) fn new(project: String, title: &str, body: &str) -> Result<Self> {
        Ok(Content {
            project,
            title: clean_line("the title", title, MAX_TITLE)?,
            body: clean_body(body)?,
            reply_to: None,
            topic: None,
            closes: Vec::new(),
            close_versions: Vec::new(),
        })
    }

    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            clean_line("the project", &self.project, 40)? == self.project,
            "extra spaces"
        );
        ensure!(
            clean_line("the title", &self.title, MAX_TITLE)? == self.title,
            "extra spaces"
        );
        ensure!(clean_body(&self.body)? == self.body, "extra spaces");
        if let Some(topic) = &self.topic {
            ensure!(
                clean_line("the topic", topic, MAX_TOPIC)? == *topic,
                "extra spaces"
            );
        }
        ensure!(self.closes.len() <= MAX_CLOSES, "it closes too many notes");
        ensure!(
            self.close_versions.is_empty() || self.close_versions.len() == self.closes.len(),
            "the summary has a different number of notes and versions"
        );
        self.reply_to
            .iter()
            .chain(&self.closes)
            .try_for_each(|id| full_id(id))
    }

    /// Why this can't be sent, or nothing if it can.
    pub fn blocked(&self, settings: &Settings) -> Vec<String> {
        // Listing the fields without `..` means that adding one does not compile until someone decides
        // how it is scanned.
        let Content {
            project,
            title,
            body,
            reply_to: _,
            topic,
            closes: _,
            close_versions: _,
        } = self;
        let mut reasons = Vec::new();
        match settings.projects.own(project) {
            None => reasons.push(format!("the project {project:?} is not shared")),
            Some(shared) => {
                if [title, body]
                    .into_iter()
                    .chain(topic)
                    .any(|text| mentions_home_folder(text, shared))
                {
                    reasons.push("it contains a full path on this machine".into());
                }
            }
        }
        let topic = topic.as_ref().map(|topic| ("topic", topic));
        let rest = [("project", project), ("title", title), ("text", body)];
        for (field, text) in rest.into_iter().chain(topic) {
            reasons.extend(
                block_reasons(settings, field, text)
                    .iter()
                    .map(ToString::to_string),
            );
        }
        reasons
    }
}

/// Ordinary text of several lines, without characters that can hide something from the person.
pub(crate) fn clean_body(text: &str) -> Result<String> {
    let text = text.replace("\r\n", "\n");
    let text = text.trim_matches('\n').trim_end();
    ensure!(!text.trim().is_empty(), "the text is empty");
    ensure!(
        text.chars().count() <= MAX_BODY,
        "the text is longer than {MAX_BODY} characters"
    );
    ensure!(
        !text.chars().any(|c| is_hidden(c) && !matches!(c, '\n' | '\t')),
        "the text contains hidden characters"
    );
    Ok(text.to_owned())
}

pub(crate) fn new_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).context("could not get random data from the system")?;
    Ok(to_hex(&bytes))
}

/// Ids become file names, so nothing else is accepted.
pub(crate) fn full_id(text: &str) -> Result<()> {
    let ok = text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    ensure!(ok, "the note's id is not valid");
    Ok(())
}

/// Enough of an id to recognise a note.
pub fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn matching<'a, T>(items: &'a [T], id: impl Fn(&T) -> &str, start: &str) -> Result<&'a T> {
    let start = start.trim().to_ascii_lowercase();
    ensure!(start.len() >= 4, "give at least the first 4 characters of the id");
    let mut found = items.iter().filter(|item| id(item).starts_with(&start));
    let first = found
        .next()
        .with_context(|| format!("there is nothing with the id {start:?}"))?;
    ensure!(
        found.next().is_none(),
        "more than one id starts with {start:?}; give more of it"
    );
    Ok(first)
}

// Drafts

/// Saves a draft for the person to approve, or explains why it could never be sent.
pub fn draft(store: &Store, folder: &Path, new: NewDraft) -> Result<String> {
    let settings = store.settings()?;
    let project = settings
        .projects
        .containing(folder)
        .context("this folder is not in a shared project")?;
    let known = all(store, &settings)?.notes;
    draft_from(store, &settings, project.name, &known, new)
}

/// Match IDs and record versions from the same view that selected the notes in a topic.
fn draft_from(
    store: &Store,
    settings: &Settings,
    project: String,
    known: &[Listed],
    new: NewDraft,
) -> Result<String> {
    let reply_to = new
        .reply_to
        .map(|id| matching(known, |n| &n.id, id))
        .transpose()?;
    let replaces = new
        .replaces
        .map(|id| matching(known, |n| &n.id, id))
        .transpose()?;
    ensure!(
        replaces.is_none_or(|n| n.author.is_none()),
        "only the author can change a note"
    );
    let mut closes = BTreeSet::new();
    for id in new.closes {
        let note = matching(known, |n| &n.id, id)?;
        ensure!(
            note.content.project == project,
            "a summary can only close notes of its own project"
        );
        closes.insert(note.id.clone());
    }
    ensure!(
        closes.len() <= MAX_CLOSES,
        "a summary can close at most {MAX_CLOSES} notes"
    );
    let closes: Vec<_> = match (closes.is_empty(), replaces) {
        (true, Some(old)) => old.content.closes.clone(),
        _ => closes.into_iter().collect(),
    };
    let close_versions = closes
        .iter()
        .map(|id| known.iter().find(|n| n.id == *id).map(|n| n.version))
        .collect();
    // Omitting a topic keeps it on an edit. Clearing the optional field removes it.
    let topic = new
        .topic
        .or_else(|| replaces?.content.topic.as_deref())
        .map(str::trim)
        .filter(|topic| !topic.is_empty())
        .map(|topic| clean_line("the topic", topic, MAX_TOPIC))
        .transpose()?;
    let content = Content {
        project,
        title: clean_line("the title", new.title, MAX_TITLE)?,
        body: clean_body(new.body)?,
        // A new version stays an answer to the same note.
        reply_to: reply_to
            .map(|n| n.id.clone())
            .or_else(|| replaces?.content.reply_to.clone()),
        topic,
        closes,
        close_versions,
    };
    let reasons = content.blocked(settings);
    ensure!(
        reasons.is_empty(),
        "Blocked, and not saved: {}",
        reasons.join("; ")
    );

    let _lock = store.lock(LOCK)?;
    ensure!(
        drafts(store)?.len() < MAX_DRAFTS,
        "too many drafts are already waiting for approval"
    );
    let id = new_id()?;
    let draft = Draft {
        content,
        replaces: replaces.map(|n| n.id.clone()),
        agent: clean_line("the agent's name", new.agent, 40)?,
        written_at: now(),
    };
    store.write(&file(DRAFTS, &id), &draft)?;
    Ok(id)
}

/// Drafts the summary that closes a topic: every open note in it, and any others that are named.
pub fn draft_summary(
    store: &Store,
    folder: &Path,
    agent: &str,
    topic: &str,
    body: &str,
    more: &[&str],
) -> Result<String> {
    let settings = store.settings()?;
    let project = settings.projects.containing(folder);
    let project = project.context("this folder is not in a shared project")?.name;
    let topic = clean_line("the topic", topic, MAX_TOPIC)?;
    let known = all(store, &settings)?.notes;
    let in_topic = known.iter().filter(|note| {
        note.closed_by.is_none() && note.content.project == project && note.is_about(Some(&topic))
    });
    let mut closes: Vec<&str> = in_topic.map(|note| note.id.as_str()).collect();
    closes.extend(more);
    ensure!(!closes.is_empty(), "there is no open note in the topic {topic:?}");
    let new = NewDraft {
        agent,
        title: &format!("Closed: {topic}"),
        body,
        topic: Some(&topic),
        closes: &closes,
        ..NewDraft::default()
    };
    draft_from(store, &settings, project, &known, new)
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NewDraft<'a> {
    pub agent: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub reply_to: Option<&'a str>,
    pub replaces: Option<&'a str>,
    pub topic: Option<&'a str>,
    /// For a summary: the notes it closes.
    pub closes: &'a [&'a str],
}

/// Every draft with its id, oldest first.
pub fn drafts(store: &Store) -> Result<Vec<(String, Draft)>> {
    let settings = store.settings()?;
    let mut drafts = Vec::new();
    for id in ids(store, DRAFTS)? {
        if let Some(mut draft) = store.read::<Draft>(&file(DRAFTS, &id))? {
            // The file could have been written by anything, and the person is about to see it.
            draft.content.check()?;
            clean_line("the agent's name", &draft.agent, 40)?;
            // The project may have been renamed since.
            draft.content.project = settings.projects.now(&draft.content.project).to_owned();
            drafts.push((id, draft));
        }
    }
    drafts.sort_by_key(|(_, d)| d.written_at);
    Ok(drafts)
}

pub fn find_draft(store: &Store, id: &str) -> Result<(String, Draft)> {
    matching(&drafts(store)?, |(id, _)| id, id).cloned()
}

pub fn discard(store: &Store, id: &str) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let (id, _) = find_draft(store, id)?;
    Ok(fs::remove_file(store.path(file(DRAFTS, &id)))?)
}

// The person's own notes

/// Signs and saves exactly this draft, which must be what the person was shown.
pub fn approve(store: &Store, owner: &Owner, approver: &Approver, id: &str, draft: &Draft) -> Result<Note> {
    let _lock = store.lock(LOCK)?;
    draft.content.check()?;
    let reasons = draft.content.blocked(&store.settings()?);
    ensure!(reasons.is_empty(), "this can't be sent: {}", reasons.join("; "));
    let mine = read_folder(store, Path::new(MINE), &Keys::mine(store, owner)?)?;
    let (note_id, version) = match &draft.replaces {
        Some(id) => {
            let old = mine
                .notes
                .iter()
                .map(|saved| &saved.note)
                .find(|n| n.id == *id && n.content.is_some());
            (
                id.clone(),
                old.context("the note this replaces is gone")?.version + 1,
            )
        }
        None => {
            ensure!(
                mine.notes.len() < MAX_NOTES,
                "you have reached the limit of {MAX_NOTES} notes"
            );
            (new_id()?, 1)
        }
    };
    let note = Note {
        id: note_id,
        version,
        written_at: now(),
        content: Some(draft.content.clone()),
    };
    save_mine(store, approver, &note)?;
    let draft_file = file(DRAFTS, id);
    // If it was changed since the person saw it, the new text still waits for approval.
    if store.read::<Draft>(&draft_file)?.as_ref() == Some(draft) {
        fs::remove_file(store.path(draft_file))?;
    }
    Ok(note)
}

/// The people who get notes about this project without asking.
pub fn free_for<'a>(settings: &'a Settings, project: &str) -> Vec<&'a Person> {
    let free = |person: &&Person| settings.shares_freely(&person.machine, project);
    audience(settings, project).filter(free).collect()
}

/// The people who get the notes about this project that are approved.
pub fn audience<'a>(settings: &'a Settings, project: &str) -> impl Iterator<Item = &'a Person> {
    (settings.people.iter()).filter(move |person| settings.projects.sees(person, project) == Sees::Everything)
}

/// Shares a draft without asking with those the person allowed that for, and returns their names.
/// Otherwise it stays a draft, and nothing is returned.
pub fn share_freely(store: &Store, id: &str) -> Result<Vec<String>> {
    let settings = store.settings()?;
    let busy = tasks::is_busy(store)?;
    let _lock = store.lock(LOCK)?;
    let (id, draft) = find_draft(store, id)?;
    let names: Vec<_> = free_for(&settings, &draft.content.project)
        .into_iter()
        .map(|person| person.name.clone())
        .collect();
    let mine = read_folder(store, Path::new(MINE), &Keys::mine(store, &store.owner()?)?)?;
    let today = |saved: &&Saved| !saved.approved && saved.note.written_at + 24 * 60 * 60 > now();
    let old = draft
        .replaces
        .as_ref()
        .map(|id| mine.notes.iter().find(|saved| saved.note.id == *id));
    let old_is_free = match old {
        None => mine.notes.len() < MAX_NOTES,
        Some(old) => old.is_some_and(|old| !old.approved && old.note.content.is_some()),
    };
    if names.is_empty()
        || busy
        || !old_is_free
        || mine.notes.iter().filter(today).count() >= MAX_FREE_PER_DAY
        || !draft.content.blocked(&settings).is_empty()
    {
        return Ok(Vec::new());
    }
    let (note_id, version) = match old.flatten() {
        Some(old) => (old.note.id.clone(), old.note.version + 1),
        None => (new_id()?, 1),
    };
    let note = Note {
        id: note_id,
        version,
        written_at: now(),
        content: Some(draft.content),
    };
    save_free(store, &note)?;
    fs::remove_file(store.path(file(DRAFTS, &id)))?;
    Ok(names)
}

fn save_free(store: &Store, note: &Note) -> Result<()> {
    let signed = sign_freely(&store.machine_key()?, Purpose::FreeNote, note)?;
    store.write(&file(MINE, &note.id), &signed)
}

/// Removes a note that was shared freely, which needs no password either.
pub fn remove_free(store: &Store, id: &str) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let mine = read_folder(store, Path::new(MINE), &Keys::mine(store, &store.owner()?)?)?;
    let old = mine
        .notes
        .iter()
        .find(|saved| saved.note.id == id && saved.note.content.is_some());
    let old = old.context("you have no note with that id")?;
    ensure!(
        !old.approved,
        "you approved this note, so removing it needs your approval"
    );
    let note = Note {
        id: id.into(),
        version: old.note.version + 1,
        written_at: now(),
        content: None,
    };
    save_free(store, &note)
}

/// Removes one of the person's own notes here and, once they connect, from everyone else.
pub fn remove(store: &Store, owner: &Owner, approver: &Approver, id: &str) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let mine = read_folder(store, Path::new(MINE), &Keys::mine(store, owner)?)?;
    let old = mine
        .notes
        .iter()
        .map(|saved| &saved.note)
        .find(|n| n.id == id && n.content.is_some());
    let version = old.context("you have no note with that id")?.version + 1;
    save_mine(
        store,
        approver,
        &Note {
            id: id.into(),
            version,
            written_at: now(),
            content: None,
        },
    )
}

fn save_mine(store: &Store, approver: &Approver, note: &Note) -> Result<()> {
    store.write(&file(MINE, &note.id), &approver.sign(Purpose::Note, note)?)
}

/// After the approval password changed: signs the person's notes with the new key.
pub fn sign_again(store: &Store, settings: &Settings, approver: &Approver) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    for change in &settings.key_changes {
        let keys = Keys {
            person: change.old_key.clone(),
            machine: store.machine_key()?.public(),
        };
        let mine = read_folder(store, Path::new(MINE), &keys)?.notes;
        // Notes that were shared freely keep the machine's signature: nobody approved them.
        for saved in mine.iter().filter(|saved| saved.approved) {
            save_mine(store, approver, &saved.note)?;
        }
    }
    Ok(())
}

/// An approved or freely shared note that passed every check just now. The only thing that may be sent.
#[derive(Debug, Clone)]
pub struct OutgoingNote {
    note: Note,
    signed: Signed,
    /// Whether the person approved it for everyone who gets everything of the project.
    approved: bool,
    /// The machines that get it. If it isn't approved, only those that such notes are shared freely with, and
    /// the person's own.
    to: Vec<EndpointId>,
}

impl OutgoingNote {
    pub fn id(&self) -> &str {
        &self.note.id
    }

    pub fn note(&self) -> &Note {
        &self.note
    }

    pub fn approved(&self) -> bool {
        self.approved
    }

    pub fn is_for(&self, machine: &EndpointId) -> bool {
        // A removal says nothing, and everyone who has the note needs it.
        self.note.content.is_none() || self.to.contains(machine)
    }

    pub fn signed(&self) -> &Signed {
        &self.signed
    }
}

/// The person's notes that may be sent. A note that is blocked, for example by a new private word, waits.
pub fn outgoing(store: &Store, settings: &Settings) -> Result<Vec<OutgoingNote>> {
    let mine = read_folder(store, Path::new(MINE), &Keys::mine(store, &store.owner()?)?)?;
    let ready = mine.notes.into_iter().filter(|saved| {
        let content = saved.note.content.as_ref();
        content.is_none_or(|content| content.blocked(settings).is_empty())
    });
    Ok(ready
        .map(|saved| OutgoingNote {
            to: match &saved.note.content {
                Some(content) => audience(settings, &content.project)
                    .filter(|person| {
                        let free = || settings.shares_freely(&person.machine, &content.project);
                        saved.approved || person.mine || free()
                    })
                    .map(|person| person.machine)
                    .collect(),
                None => Vec::new(),
            },
            note: saved.note,
            signed: saved.signed,
            approved: saved.approved,
        })
        .collect())
}

/// Opens one of the person's own notes, which may be from before they changed their password.
pub(crate) fn open_mine(store: &Store, settings: &Settings, signed: &Signed) -> Result<Note> {
    let owner = store.owner()?;
    let old = settings.key_changes.iter().map(|change| change.old_key.as_str());
    let mut keys = [owner.public_key()].into_iter().chain(old);
    keys.find_map(|key| open_approved(key, signed).ok())
        .context("a note in the history was changed")
}

/// Changes whenever [`outgoing`] could return something new for the same settings.
pub fn last_change(store: &Store) -> Option<SystemTime> {
    fs::metadata(store.path(MINE)).and_then(|m| m.modified()).ok()
}

// Notes from others

/// One message between machines.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Message {
    /// Always first if there are any, because the notes are signed with the newest key.
    KeyChanges(Vec<KeyChange>),
    Note(Signed),
}

/// Checks and saves something another person's machine sent.
pub fn receive(store: &Store, person: &Person, message: Message) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let folder = received_folder(&person.machine);
    let keys: Vec<KeyChange> = store.read(&folder.join(KEYS))?.unwrap_or_default();
    match message {
        Message::KeyChanges(new) => {
            ensure!(
                new.starts_with(&keys),
                "the history of approval keys was rewritten"
            );
            current_key(person, &new)?;
            if new != keys {
                store.write(&folder.join(KEYS), &new)?;
            }
        }
        Message::Note(signed) => {
            let key = Keys {
                person: current_key(person, &keys)?,
                machine: person.machine,
            };
            let (note, approved) = open(&key, &signed)?;
            let file = folder.join(format!("{}.json", note.id));
            let old = store
                .read::<Signed>(&file)
                .ok()
                .flatten()
                .and_then(|old| open(&key, &old).ok());
            // An agent there can't change what its person approved.
            if old
                .is_some_and(|(old, was_approved)| old.version >= note.version || (was_approved && !approved))
            {
                return Ok(());
            }
            if !store.path(&file).exists() {
                if is_taken(store, &note.id)? {
                    // Not an error, because that would also hold back the notes that come after it.
                    return Ok(());
                }
                let count = ids(store, &folder)?.len();
                ensure!(count < MAX_NOTES, "{} has sent too many notes", person.name);
            }
            store.write(&file, &signed)?;
        }
    }
    Ok(())
}

/// Whether a note here already has this id. Real ids are random, so only a copied one can be taken.
fn is_taken(store: &Store, id: &str) -> Result<bool> {
    if store.path(file(MINE, id)).exists() {
        return Ok(true);
    }
    for folder in fs::read_dir(store.path(RECEIVED)).into_iter().flatten() {
        if folder?.path().join(format!("{id}.json")).exists() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The person's approval keys, from when we paired until today.
pub(crate) fn keys_of(store: &Store, person: &Person) -> Result<Vec<String>> {
    let file = received_folder(&person.machine).join(KEYS);
    let changes: Vec<KeyChange> = store.read(&file)?.unwrap_or_default();
    let known = |count| current_key(person, &changes[..count]);
    (0..=changes.len()).map(known).collect()
}

/// The changes that lead from one approval key to the newest one of someone, if any do.
pub(crate) fn key_changes_since(store: &Store, person: &Person, key: &str) -> Result<Vec<KeyChange>> {
    let file = received_folder(&person.machine).join(KEYS);
    let changes: Vec<KeyChange> = store.read(&file)?.unwrap_or_default();
    let mut key = key.to_owned();
    let mut found = Vec::new();
    for change in changes {
        if change.old_key == key {
            key = open_signed(&key, Purpose::KeyChange, &change.new_key)?;
            found.push(change);
        }
    }
    Ok(found)
}

/// The person's approval key today, starting from the one they had when we paired.
fn current_key(person: &Person, changes: &[KeyChange]) -> Result<String> {
    ensure!(changes.len() <= MAX_KEY_CHANGES, "too many key changes");
    let mut key = person.approval_key.clone();
    for change in changes {
        if change.old_key == key {
            key = open_signed(&key, Purpose::KeyChange, &change.new_key)?;
        }
    }
    Ok(key)
}

/// Who may sign an author's notes.
struct Keys {
    person: String,
    machine: EndpointId,
}

impl Keys {
    fn mine(store: &Store, owner: &Owner) -> Result<Self> {
        Ok(Keys {
            person: owner.public_key().to_owned(),
            machine: store.machine_key()?.public(),
        })
    }
}

fn open_approved(key: &str, signed: &Signed) -> Result<Note> {
    let note: Note = open_signed(key, Purpose::Note, signed)?;
    note.check()?;
    Ok(note)
}

/// Returns the note and whether the author themselves approved it.
fn open(keys: &Keys, signed: &Signed) -> Result<(Note, bool)> {
    if let Ok(note) = open_approved(&keys.person, signed) {
        return Ok((note, true));
    }
    let note: Note = open_free(&keys.machine, Purpose::FreeNote, signed)?;
    note.check()?;
    Ok((note, false))
}

/// Deletes notes from machines that are no longer connected.
pub fn tidy(store: &Store, settings: &Settings) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let Ok(entries) = fs::read_dir(store.path(RECEIVED)) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        if !settings
            .people
            .iter()
            .any(|p| name.to_str() == Some(&p.machine.to_string()))
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

// Reading

#[derive(Debug, Clone)]
pub struct Listed {
    pub id: String,
    pub version: u64,
    /// `None` for the person's own notes.
    pub author: Option<String>,
    pub written_at: u64,
    pub content: Content,
    /// Whether the author approved it themselves, and did not share it freely.
    pub approved: bool,
    pub hidden: bool,
    /// Its own topic, or that of the note it answers.
    pub topic: Option<String>,
    /// The id of the summary that closed it, if one did.
    pub closed_by: Option<String>,
    /// Whether the person opened the topic again that this one sums up.
    pub reopened: bool,
}

impl Listed {
    /// Topics are the same whatever their capitals.
    pub fn is_about(&self, topic: Option<&str>) -> bool {
        self.topic.as_deref().map(str::to_lowercase) == topic.map(str::to_lowercase)
    }

    /// Whether it sums up notes that are closed.
    pub fn is_summary(&self) -> bool {
        !self.content.closes.is_empty() && !self.reopened
    }
}

#[derive(Debug, Clone, Default)]
pub struct All {
    /// Newest first.
    pub notes: Vec<Listed>,
    /// Files that were changed or damaged, or that use another note's id. They are not shown.
    pub refused: usize,
}

impl All {
    pub fn find(&self, id: &str) -> Result<&Listed> {
        matching(&self.notes, |n| &n.id, id)
    }
}

pub fn all(store: &Store, settings: &Settings) -> Result<All> {
    let hidden: BTreeSet<String> = store.read(Path::new(HIDDEN))?.unwrap_or_default();
    let mut all = All::default();
    // The person's own notes come first, so nobody can take over their ids.
    let mut taken = BTreeSet::new();
    let mut add = |author: Option<&str>, stored: Stored, called: &dyn Fn(&str) -> String| {
        all.refused += stored.refused;
        for Saved { note, approved, .. } in stored.notes {
            if !taken.insert(note.id.clone()) {
                all.refused += 1;
                continue;
            }
            let Some(mut content) = note.content else { continue };
            content.project = called(&content.project);
            all.notes.push(Listed {
                hidden: hidden.contains(&note.id),
                topic: None,
                closed_by: None,
                reopened: false,
                id: note.id,
                version: note.version,
                author: author.map(str::to_owned),
                // A time in the future would keep a note at the top.
                written_at: note.written_at.min(now()),
                content,
                approved,
            });
        }
    };
    add(
        None,
        read_folder(store, Path::new(MINE), &Keys::mine(store, &store.owner()?)?)?,
        &|name| settings.projects.now(name).to_owned(),
    );
    for person in settings.people.iter() {
        let folder = received_folder(&person.machine);
        let keys: Vec<KeyChange> = store.read(&folder.join(KEYS))?.unwrap_or_default();
        let keys = Keys {
            person: current_key(person, &keys)?,
            machine: person.machine,
        };
        let listed = crate::inbox::latest(store, &person.machine)?.projects;
        let called = |name: &str| {
            let found = (settings.links).named(&settings.projects, &person.machine, &listed, name);
            label(&settings.projects, found, &person.name, name)
        };
        add(Some(&person.name), read_folder(store, &folder, &keys)?, &called);
    }
    all.notes.sort_by_key(|n| std::cmp::Reverse(n.written_at));
    let reopened: BTreeSet<String> = store.read(Path::new(REOPENED))?.unwrap_or_default();
    sort_into_topics(&mut all.notes, &reopened);
    Ok(all)
}

/// Finds out which topic each note belongs to, and which summary closed it.
fn sort_into_topics(notes: &mut [Listed], reopened: &BTreeSet<String>) {
    let places: HashMap<String, usize> = notes.iter().zip(0..).map(|(n, i)| (n.id.clone(), i)).collect();
    let topics: Vec<_> = (0..notes.len())
        .map(|start| {
            let mut note = &notes[start];
            // Answers can go in a circle, because an author can change what a note answers.
            for _ in 0..notes.len() {
                if note.content.topic.is_some() {
                    break;
                }
                let answered = note.content.reply_to.as_ref().and_then(|id| places.get(id));
                match answered.map(|place| &notes[*place]) {
                    Some(answered) if answered.content.project == note.content.project => note = answered,
                    _ => break,
                }
            }
            note.content.topic.clone()
        })
        .collect();
    let mut closed = vec![None; notes.len()];
    // Newest first, so the newest summary counts.
    for summary in notes.iter().filter(|note| !reopened.contains(&note.id)) {
        for (i, id) in summary.content.closes.iter().enumerate() {
            let Some(&place) = places.get(id) else { continue };
            let note = &notes[place];
            // Only close what was summarised. Edits can arrive before approval or in the same second.
            let covered = match summary.content.close_versions.get(i) {
                Some(version) => *version == Some(note.version),
                None => note.written_at <= summary.written_at,
            };
            if covered
                && note.id != summary.id
                && note.content.project == summary.content.project
                && closed[place].is_none()
            {
                closed[place] = Some(summary.id.clone());
            }
        }
    }
    for ((note, topic), closed_by) in notes.iter_mut().zip(topics).zip(closed) {
        note.topic = topic;
        note.closed_by = closed_by;
        note.reopened = reopened.contains(&note.id);
    }
}

/// Shows the notes that a summary closed again, or closes them again. Only on this machine.
pub fn reopen(store: &Store, id: &str, on: bool) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let mut reopened: BTreeSet<String> = store.read(Path::new(REOPENED))?.unwrap_or_default();
    match on {
        true => reopened.insert(id.to_owned()),
        false => reopened.remove(id),
    };
    store.write(Path::new(REOPENED), &reopened)
}

/// Hides a note from this machine's agents, or shows it again.
pub fn hide(store: &Store, id: &str, hide: bool) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let mut hidden: BTreeSet<String> = store.read(Path::new(HIDDEN))?.unwrap_or_default();
    let changed = if hide {
        hidden.insert(id.to_owned())
    } else {
        hidden.remove(id)
    };
    if !changed {
        bail!("that note is {} hidden", if hide { "already" } else { "not" });
    }
    store.write(Path::new(HIDDEN), &hidden)
}

/// How many notes each one has as answers.
pub fn replies(notes: &[Listed]) -> HashMap<&str, usize> {
    let mut count = HashMap::new();
    for id in notes.iter().filter_map(|n| n.content.reply_to.as_deref()) {
        *count.entry(id).or_default() += 1;
    }
    count
}

// Files

struct Saved {
    note: Note,
    signed: Signed,
    approved: bool,
}

#[derive(Default)]
struct Stored {
    notes: Vec<Saved>,
    refused: usize,
}

/// Every note in a folder that these keys signed.
fn read_folder(store: &Store, folder: &Path, keys: &Keys) -> Result<Stored> {
    let mut stored = Stored::default();
    for id in ids(store, folder)? {
        let signed = store.read::<Signed>(&folder.join(format!("{id}.json")));
        let note = signed.and_then(|signed| {
            let signed = signed.context("it was just deleted")?;
            let (note, approved) = open(keys, &signed)?;
            Ok(Saved {
                note,
                signed,
                approved,
            })
        });
        match note {
            // A signed note under another name could bring back an old version.
            Ok(saved) if saved.note.id == id => stored.notes.push(saved),
            _ => stored.refused += 1,
        }
    }
    Ok(stored)
}

pub(crate) fn ids(store: &Store, folder: impl AsRef<Path>) -> Result<Vec<String>> {
    let entries = match fs::read_dir(store.path(folder)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let id = name.to_str().and_then(|n| n.strip_suffix(".json"));
        ids.extend(id.filter(|id| full_id(id).is_ok()).map(str::to_owned));
    }
    Ok(ids)
}

fn file(folder: &str, id: &str) -> PathBuf {
    Path::new(folder).join(format!("{id}.json"))
}

fn received_folder(machine: &EndpointId) -> PathBuf {
    Path::new(RECEIVED).join(machine.to_string())
}
