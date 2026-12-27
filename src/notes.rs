//! Notes that people share about a project.
//!
//! An agent can only write a draft. The person approves the exact text, which signs it, and only signed
//! notes are sent. Everyone who receives one checks the signature, on arrival and whenever it is read, so
//! only the author can change or remove a note.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail, ensure};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::approval::{Approver, Owner, Purpose, Signed, open_signed, to_hex};
use crate::settings::{KeyChange, Person, Settings};
use crate::status::{block_reasons, clean_line, is_hidden, mentions_home_folder};
use crate::store::{Store, now};

pub const MAX_TITLE: usize = 100;
pub const MAX_BODY: usize = 8000;
/// Per person, including removed ones.
const MAX_NOTES: usize = 1000;
const MAX_DRAFTS: usize = 50;
const MAX_KEY_CHANGES: usize = 100;

const LOCK: &str = "notes";
const MINE: &str = "notes/mine";
const DRAFTS: &str = "notes/drafts";
const RECEIVED: &str = "notes/received";
const HIDDEN: &str = "notes/hidden.json";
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
        self.reply_to.iter().try_for_each(|id| full_id(id))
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
        } = self;
        let mut reasons = Vec::new();
        match settings.projects.iter().find(|p| p.name == *project) {
            None => reasons.push(format!("the project {project:?} is not shared")),
            Some(shared) => {
                if [title, body]
                    .into_iter()
                    .any(|text| mentions_home_folder(text, shared))
                {
                    reasons.push("it contains a full path on this machine".into());
                }
            }
        }
        for (field, text) in [("project", project), ("title", title), ("text", body)] {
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
fn clean_body(text: &str) -> Result<String> {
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
    let reply_to = new
        .reply_to
        .map(|id| matching(&known, |n| &n.id, id))
        .transpose()?;
    let replaces = new
        .replaces
        .map(|id| matching(&known, |n| &n.id, id))
        .transpose()?;
    ensure!(
        replaces.is_none_or(|n| n.author.is_none()),
        "only the author can change a note"
    );
    let content = Content {
        project: project.name,
        title: clean_line("the title", new.title, MAX_TITLE)?,
        body: clean_body(new.body)?,
        // A new version stays an answer to the same note.
        reply_to: reply_to
            .map(|n| n.id.clone())
            .or_else(|| replaces?.content.reply_to.clone()),
    };
    let reasons = content.blocked(&settings);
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

#[derive(Debug, Clone, Copy)]
pub struct NewDraft<'a> {
    pub agent: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub reply_to: Option<&'a str>,
    pub replaces: Option<&'a str>,
}

/// Every draft with its id, oldest first.
pub fn drafts(store: &Store) -> Result<Vec<(String, Draft)>> {
    let mut drafts = Vec::new();
    for id in ids(store, DRAFTS)? {
        if let Some(draft) = store.read::<Draft>(&file(DRAFTS, &id))? {
            // The file could have been written by anything, and the person is about to see it.
            draft.content.check()?;
            clean_line("the agent's name", &draft.agent, 40)?;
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
    let mine = read_folder(store, Path::new(MINE), owner.public_key())?;
    let (note_id, version) = match &draft.replaces {
        Some(id) => {
            let old = mine
                .notes
                .iter()
                .map(|(note, _)| note)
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

/// Removes one of the person's own notes here and, once they connect, from everyone else.
pub fn remove(store: &Store, owner: &Owner, approver: &Approver, id: &str) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let mine = read_folder(store, Path::new(MINE), owner.public_key())?;
    let old = mine
        .notes
        .iter()
        .map(|(note, _)| note)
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
        for (note, _) in read_folder(store, Path::new(MINE), &change.old_key)?.notes {
            save_mine(store, approver, &note)?;
        }
    }
    Ok(())
}

/// An approved note that passed every check just now. The only thing that may be sent.
#[derive(Debug, Clone)]
pub struct OutgoingNote {
    note: Note,
    signed: Signed,
}

impl OutgoingNote {
    pub fn id(&self) -> &str {
        &self.note.id
    }

    pub fn note(&self) -> &Note {
        &self.note
    }

    pub fn signed(&self) -> &Signed {
        &self.signed
    }
}

/// The person's notes that may be sent. A note that is blocked, for example by a new private word, waits.
pub fn outgoing(store: &Store, settings: &Settings) -> Result<Vec<OutgoingNote>> {
    let mine = read_folder(store, Path::new(MINE), store.owner()?.public_key())?;
    let ready = mine.notes.into_iter().filter(|(note, _)| {
        note.content
            .as_ref()
            .is_none_or(|content| content.blocked(settings).is_empty())
    });
    Ok(ready
        .map(|(note, signed)| OutgoingNote { note, signed })
        .collect())
}

/// Opens one of the person's own notes, which may be from before they changed their password.
pub(crate) fn open_mine(store: &Store, settings: &Settings, signed: &Signed) -> Result<Note> {
    let owner = store.owner()?;
    let old = settings.key_changes.iter().map(|change| change.old_key.as_str());
    let mut keys = [owner.public_key()].into_iter().chain(old);
    keys.find_map(|key| open(key, signed).ok())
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
            let key = current_key(person, &keys)?;
            let note = open(&key, &signed)?;
            let file = folder.join(format!("{}.json", note.id));
            let old = store
                .read::<Signed>(&file)
                .ok()
                .flatten()
                .and_then(|old| open(&key, &old).ok());
            if old.is_some_and(|old| old.version >= note.version) {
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

fn open(key: &str, signed: &Signed) -> Result<Note> {
    let note: Note = open_signed(key, Purpose::Note, signed)?;
    note.check()?;
    Ok(note)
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
    /// `None` for the person's own notes.
    pub author: Option<String>,
    pub written_at: u64,
    pub content: Content,
    pub hidden: bool,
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
    let mut add = |author: Option<&str>, stored: Stored| {
        all.refused += stored.refused;
        for (note, _) in stored.notes {
            if !taken.insert(note.id.clone()) {
                all.refused += 1;
                continue;
            }
            let Some(content) = note.content else { continue };
            all.notes.push(Listed {
                hidden: hidden.contains(&note.id),
                id: note.id,
                author: author.map(str::to_owned),
                // A time in the future would keep a note at the top.
                written_at: note.written_at.min(now()),
                content,
            });
        }
    };
    add(
        None,
        read_folder(store, Path::new(MINE), store.owner()?.public_key())?,
    );
    for person in settings.people.iter() {
        let folder = received_folder(&person.machine);
        let keys: Vec<KeyChange> = store.read(&folder.join(KEYS))?.unwrap_or_default();
        add(
            Some(&person.name),
            read_folder(store, &folder, &current_key(person, &keys)?)?,
        );
    }
    all.notes.sort_by_key(|n| std::cmp::Reverse(n.written_at));
    Ok(all)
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

#[derive(Default)]
struct Stored {
    notes: Vec<(Note, Signed)>,
    refused: usize,
}

/// Every note in a folder that this key signed.
fn read_folder(store: &Store, folder: &Path, key: &str) -> Result<Stored> {
    let mut stored = Stored::default();
    for id in ids(store, folder)? {
        let signed = store.read::<Signed>(&folder.join(format!("{id}.json")));
        let note = signed.and_then(|signed| {
            let signed = signed.context("it was just deleted")?;
            Ok((open(key, &signed)?, signed))
        });
        match note {
            // A signed note under another name could bring back an old version.
            Ok((note, signed)) if note.id == id => stored.notes.push((note, signed)),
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
