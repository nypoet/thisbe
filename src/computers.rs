//! Several computers that belong to one person.
//!
//! Someone connects their own computers with an invite, as with anyone else. Each computer then tells the
//! others about the rest, in a list signed with its approval password: people who are connected get the
//! computers of this person, and the person's own computers get everyone. That only makes a suggestion.
//! A computer is connected once the person there approves it, on both sides, without another invite.
//!
//! Taking a computer away needs no approval: when a list no longer has it, it is disconnected.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::approval::{Approver, Purpose, Signed, open_signed};
use crate::notes::keys_of;
use crate::settings::{Person, Settings};
use crate::status::clean_line;
use crate::store::{Store, now};

/// How long a computer's name may be.
pub const MAX_NAME: usize = 30;
const MAX_COMPUTERS: usize = 50;
/// Computers that were taken away since the settings were last saved, so that they, and what was allowed
/// for them, don't come back by themselves if they are added again.
const GONE: &str = "removed-computers.json";

/// What this computer tells others, signed whenever the settings are approved.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lists {
    made: u64,
    /// This person's other computers, for everyone.
    others: Signed,
    /// Everyone, for this person's own computers.
    own: Signed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct List {
    made: u64,
    /// Which of the two lists this is, so that one can't be passed off as the other.
    for_own: bool,
    computers: Vec<Computer>,
    /// Computers that this person took away. They may still be on an older list from another one.
    removed: Vec<EndpointId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Computer {
    name: String,
    machine: EndpointId,
    approval_key: String,
    /// Whether it belongs to the person who signed.
    mine: bool,
}

/// A computer that a connected one vouches for, but that isn't connected here yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// The computer that told us.
    pub via: Person,
    pub person: Person,
}

impl Lists {
    /// Lists that fit the settings, or `None` while the person has never had another computer.
    pub(crate) fn new(settings: &Settings, approver: &Approver) -> Result<Option<Self>> {
        if settings.lists.is_none() && !settings.people.iter().any(|person| person.mine) {
            return Ok(None);
        }
        // Newer than the last one, even if the clock was set back.
        let made = now().max(settings.lists.as_ref().map_or(0, |lists| lists.made + 1));
        let sign = |for_own: bool| {
            let known = settings.people.iter().filter(|person| for_own || person.mine);
            let list = List {
                made,
                for_own,
                computers: known
                    .take(MAX_COMPUTERS)
                    .map(|person| Computer {
                        name: person.name.clone(),
                        machine: person.machine,
                        approval_key: person.approval_key.clone(),
                        mine: person.mine,
                    })
                    .collect(),
                removed: settings.removed.clone(),
            };
            approver.sign(Purpose::Computers, &list)
        };
        Ok(Some(Lists {
            made,
            others: sign(false)?,
            own: sign(true)?,
        }))
    }

    pub(crate) fn for_person(&self, person: &Person) -> &Signed {
        match person.mine {
            true => &self.own,
            false => &self.others,
        }
    }
}

impl List {
    fn open(key: &str, person: &Person, signed: &Signed) -> Result<Self> {
        let list: List = open_signed(key, Purpose::Computers, signed)?;
        ensure!(
            list.for_own == person.mine,
            "this list of computers is for someone else"
        );
        ensure!(
            list.computers.len() <= MAX_COMPUTERS && list.removed.len() <= MAX_COMPUTERS,
            "too many computers"
        );
        for computer in &list.computers {
            // Names of people on it may already have a computer's name after them.
            let max = 2 * MAX_NAME + 40;
            ensure!(
                clean_line("a computer's name", &computer.name, max)? == computer.name,
                "a computer's name has extra spaces"
            );
        }
        Ok(list)
    }

    fn has(&self, machine: &EndpointId) -> bool {
        self.computers.iter().any(|computer| computer.machine == *machine)
    }
}

/// Saves the list from a connected computer, if it is signed and not older than the last one.
pub fn receive(store: &Store, person: &Person, signed: &Signed) -> Result<()> {
    let keys = keys_of(store, person)?;
    let new = List::open(keys.last().context("no approval key")?, person, signed)?;
    if read(store, person).is_none_or(|old| old.made < new.made) {
        store.write(&file(&person.machine), signed)?;
        let _lock = store.lock("settings")?;
        let settings = store.settings_as_saved()?;
        let gone = gone(store, &settings);
        if !gone.is_empty() {
            store.write(Path::new(GONE), &gone)?;
        }
    }
    Ok(())
}

/// Forgets what was noted about removed computers, once settings without them are saved.
pub(crate) fn settled(store: &Store) -> Result<()> {
    match fs::remove_file(store.path(GONE)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// The last list from a computer. It may be from before they changed their password.
fn read(store: &Store, person: &Person) -> Option<List> {
    let signed: Signed = store.read(&file(&person.machine)).ok()??;
    let keys = keys_of(store, person).ok()?;
    keys.iter()
        .rev()
        .find_map(|key| List::open(key, person, &signed).ok())
}

/// Deleted with everything else from a machine that is no longer connected.
fn file(machine: &EndpointId) -> PathBuf {
    Path::new("inbox").join(format!("{machine}.computers.json"))
}

/// Which person a computer belongs to: `None` for our own, or else the first one we connected with.
fn group(settings: &Settings, person: &Person) -> Option<EndpointId> {
    let mut first = person;
    for _ in 0..MAX_COMPUTERS {
        if first.mine {
            break;
        }
        let via = first.via.and_then(|via| settings.people.with_machine(&via));
        // Our own computers tell us about other people, who then stand for themselves.
        let Some(via) = via.filter(|via| !via.mine) else {
            break;
        };
        first = via;
    }
    (!first.mine).then_some(first.machine)
}

struct Known {
    lists: Vec<(Person, List)>,
    /// What each person took away from their own computers.
    removed: HashSet<(Option<EndpointId>, EndpointId)>,
}

fn known(store: &Store, settings: &Settings) -> Known {
    let mut lists = Vec::new();
    let mut removed = HashSet::new();
    for person in settings.people.iter() {
        let Some(list) = read(store, person) else {
            continue;
        };
        let group = group(settings, person);
        removed.extend(list.removed.iter().map(|machine| (group, *machine)));
        lists.push((person.clone(), list));
    }
    Known { lists, removed }
}

/// Disconnects computers that their person took away.
pub(crate) fn drop_removed(store: &Store, settings: &mut Settings) -> Result<()> {
    let gone = gone(store, settings);
    let names = settings.people.iter().filter(|p| gone.contains(&p.machine));
    let names: Vec<_> = names.map(|person| person.name.clone()).collect();
    names.iter().try_for_each(|name| settings.remove_person(name))
}

/// The connected computers that their person took away, now or since the settings were last saved.
fn gone(store: &Store, settings: &Settings) -> Vec<EndpointId> {
    if !settings.people.iter().any(|p| p.mine || p.via.is_some()) {
        return Vec::new();
    }
    let noted: Vec<EndpointId> = store.read(Path::new(GONE)).ok().flatten().unwrap_or_default();
    let known = known(store, settings);
    let lists: HashMap<_, _> = known.lists.iter().map(|(p, list)| (p.machine, list)).collect();
    let is_gone = |person: &Person| {
        let list = person.via.and_then(|via| lists.get(&via));
        noted.contains(&person.machine)
            || list.is_some_and(|list| !list.has(&person.machine))
            || known.removed.contains(&(group(settings, person), person.machine))
    };
    let gone = settings.people.iter().filter(|person| is_gone(person));
    gone.map(|person| person.machine).collect()
}

/// Computers that could be connected here with one approval.
pub fn suggestions(store: &Store, settings: &Settings) -> Result<Vec<Suggestion>> {
    let known = known(store, settings);
    let me = store.machine_key()?.public();
    let mut found: Vec<Suggestion> = Vec::new();
    for (via, list) in &known.lists {
        let first = group(settings, via).and_then(|first| settings.people.with_machine(&first));
        for computer in &list.computers {
            // Whoever isn't our own only speaks for themselves.
            let mine = via.mine && computer.mine;
            let group = match via.mine {
                true => None,
                false => first.map(|first| first.machine),
            };
            let machine = computer.machine;
            if machine == me
                || settings.people.with_machine(&machine).is_some()
                || settings.removed.contains(&machine)
                || known.removed.contains(&(group, machine))
                || found.iter().any(|one| one.person.machine == machine)
            {
                continue;
            }
            let name = match first {
                Some(first) => format!("{} ({})", first.name, computer.name),
                None => computer.name.clone(),
            };
            found.push(Suggestion {
                via: via.clone(),
                person: Person {
                    mine,
                    via: Some(via.machine),
                    ..Person::new(name, machine, computer.approval_key.clone())
                },
            });
        }
    }
    Ok(found)
}

/// Connects the suggested computers with these ids, once the person approved the change.
pub fn accept(store: &Store, settings: &mut Settings, machines: &[String]) -> Result<()> {
    ensure!(!machines.is_empty(), "choose a computer");
    let mut suggestions = suggestions(store, settings)?;
    for machine in machines {
        let found = suggestions
            .iter()
            .position(|one| one.person.machine.to_string() == *machine);
        let found = found.context("that computer is no longer suggested")?;
        settings.people.add(suggestions.remove(found).person)?;
    }
    Ok(())
}

/// Connects one of the person's own computers, which was just paired with this one.
pub fn add_own(settings: &mut Settings, this_computer: &str, other: Person) -> Result<String> {
    settings.computer = Some(clean_name(this_computer)?);
    // It is back, if it was taken away before.
    settings.removed.retain(|machine| *machine != other.machine);
    // The other side may have taken this one away and added it again.
    if let Some(known) = settings.people.with_machine(&other.machine)
        && known.mine
    {
        let name = known.name.clone();
        settings.people.remove(&name)?;
        return settings.people.add(Person { name, ..other });
    }
    settings.people.add(other)
}

/// Changes what one of the person's own computers is called here: the connected one with this name, or this
/// computer. Computers that are connected already keep the name they know.
pub fn rename(settings: &mut Settings, computer: Option<&str>, name: &str) -> Result<()> {
    let name = clean_name(name)?;
    let same = |other: &str| other.to_lowercase() == name.to_lowercase();
    let Some(computer) = computer else {
        ensure!(
            !settings.people.iter().any(|p| p.mine && same(&p.name)),
            "another computer of yours is already called {name:?}"
        );
        settings.computer = Some(name);
        return Ok(());
    };
    ensure!(
        !settings.computer.as_deref().is_some_and(same),
        "this computer is already called {name:?}"
    );
    let mut people = settings.people.iter();
    let machine = people
        .find(|person| person.mine && person.name == computer)
        .with_context(|| format!("no other computer of yours is called {computer:?}"))?
        .machine;
    drop(people);
    settings.people.rename(&machine, name)
}

pub fn clean_name(name: &str) -> Result<String> {
    clean_line("the computer's name", name, MAX_NAME)
}
