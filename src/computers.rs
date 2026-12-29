//! Several computers that belong to one person.
//!
//! Someone connects their own computers with an invite, as with anyone else. Each computer then tells the
//! others about the rest, in a list signed with its approval password: people who are connected get the
//! computers of this person, and the person's own computers get everyone. That only makes a suggestion.
//! A computer is connected once the person there approves it, on both sides, without another invite.
//!
//! Computers of one person can have the same approval password. A list from one of them is then already
//! approved by the person at the others, so their computers find each other without being asked again.
//! What anyone may do still has to be allowed on each computer.
//!
//! Taking a computer away needs no approval: when a list no longer has it, it is disconnected.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};

use crate::approval::{Approver, Owner, Purpose, Signed, open_signed};
use crate::notes::{key_changes_since, keys_of};
use crate::pairing::{Joined, Welcome};
use crate::settings::{KeyChange, Person, Settings};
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

/// What the person called one of their computers, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Named {
    machine: EndpointId,
    name: String,
    /// 0 if it is from before this was noted.
    at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct List {
    made: u64,
    /// The computer that made it. Missing from older versions.
    #[serde(default)]
    from: Option<EndpointId>,
    /// Which of the two lists this is, so that one can't be passed off as the other.
    for_own: bool,
    computers: Vec<Computer>,
    /// The names of this person's computers, with the one that made the list.
    #[serde(default)]
    names: Vec<Named>,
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
    /// It is the person's own, and they approved it with the password that is also used here.
    approved: bool,
}

impl Lists {
    /// Lists that fit the settings, or `None` while the person has never had another computer.
    pub(crate) fn new(settings: &Settings, approver: &Approver) -> Result<Option<Self>> {
        if settings.lists.is_none() && !settings.people.iter().any(|person| person.mine) {
            return Ok(None);
        }
        // Newer than the last one, even if the clock was set back.
        let made = now().max(settings.lists.as_ref().map_or(0, |lists| lists.made + 1));
        let sign = |for_own| approver.sign(Purpose::Computers, &List::new(settings, made, for_own));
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
    fn new(settings: &Settings, made: u64, for_own: bool) -> Self {
        let known = settings.people.iter().filter(|person| for_own || person.mine);
        List {
            made,
            from: settings.machine,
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
            names: names(settings),
            removed: settings.removed.clone(),
        }
    }

    fn open(key: &str, person: &Person, signed: &Signed) -> Result<Self> {
        let list: List = open_signed(key, Purpose::Computers, signed)?;
        ensure!(
            list.for_own == person.mine,
            "this list of computers is for someone else"
        );
        ensure!(
            list.from.is_none_or(|from| from == person.machine),
            "this list is from another computer"
        );
        ensure!(
            list.computers.len() <= MAX_COMPUTERS
                && list.removed.len() <= MAX_COMPUTERS
                && list.names.len() <= MAX_COMPUTERS,
            "too many computers"
        );
        for named in &list.names {
            ensure!(
                clean_name(&named.name)? == named.name,
                "a computer's name has extra spaces"
            );
        }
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
    if read(store, person).is_none_or(|(old, _)| old.made < new.made) {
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

/// Saves how the approval password of another computer of the person is checked. It isn't signed: it is only
/// used if it fits the approval key that is known to be theirs.
pub(crate) fn receive_owner(store: &Store, person: &Person, owner: &Owner) -> Result<()> {
    let file = owner_file(&person.machine);
    let known: Option<Owner> = store.read(&file).ok().flatten();
    if known.as_ref() != Some(owner) {
        store.write(&file, owner)?;
    }
    Ok(())
}

/// The last list from a computer, with the key that signed it. It may be from before they changed their
/// password.
fn read(store: &Store, person: &Person) -> Option<(List, String)> {
    let signed: Signed = store.read(&file(&person.machine)).ok()??;
    let keys = keys_of(store, person).ok()?;
    keys.iter()
        .rev()
        .find_map(|key| Some((List::open(key, person, &signed).ok()?, key.clone())))
}

/// Deleted with everything else from a machine that is no longer connected.
fn file(machine: &EndpointId) -> PathBuf {
    Path::new("inbox").join(format!("{machine}.computers.json"))
}

fn owner_file(machine: &EndpointId) -> PathBuf {
    Path::new("inbox").join(format!("{machine}.owner.json"))
}

/// Which person a computer belongs to: `None` for our own, or else the first one we connected with.
pub(crate) fn group(settings: &Settings, person: &Person) -> Option<EndpointId> {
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
    /// With the key that signed each.
    lists: Vec<(Person, List, String)>,
    /// What each person took away from their own computers.
    removed: HashSet<(Option<EndpointId>, EndpointId)>,
}

fn known(store: &Store, settings: &Settings) -> Known {
    let mut lists = Vec::new();
    let mut removed = HashSet::new();
    for person in settings.people.iter() {
        let Some((list, key)) = read(store, person) else {
            continue;
        };
        let group = group(settings, person);
        removed.extend(list.removed.iter().map(|machine| (group, *machine)));
        lists.push((person.clone(), list, key));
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
    let lists: HashMap<_, _> = known.lists.iter().map(|(p, list, _)| (p.machine, list)).collect();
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
    Ok(suggest(&known, settings, me, store.owner()?.public_key()))
}

fn suggest(known: &Known, settings: &Settings, me: EndpointId, own_key: &str) -> Vec<Suggestion> {
    let mut found: Vec<Suggestion> = Vec::new();
    for (via, list, key) in &known.lists {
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
                approved: mine && key == own_key,
            });
        }
    }
    found
}

/// Adds what the person approved on their other computers: more computers of theirs, if all use the same
/// approval password, and new names. Next to people, only names change.
pub(crate) fn catch_up(store: &Store, settings: &mut Settings) -> Result<()> {
    if !settings.people.iter().any(|p| p.mine || p.via.is_some()) {
        return Ok(());
    }
    let known = known(store, settings);
    let me = store.machine_key()?.public();
    for one in suggest(&known, settings, me, store.owner()?.public_key()) {
        if one.approved {
            settings.people.add(one.person)?;
        }
    }
    use_newest_names(&known, settings, me);
    Ok(())
}

fn use_newest_names(known: &Known, settings: &mut Settings, me: EndpointId) {
    let newest = |lists: &mut dyn Iterator<Item = &List>, machine: EndpointId| {
        let names = lists.flat_map(|list| &list.names);
        let names = names.filter(|named| named.machine == machine && named.at > 0);
        names.max_by_key(|named| named.at).cloned()
    };
    let own = |machine| {
        let mut lists = known
            .lists
            .iter()
            .filter(|(p, ..)| p.mine)
            .map(|(_, list, _)| list);
        newest(&mut lists, machine)
    };
    let people: Vec<Person> = settings.people.iter().cloned().collect();
    for person in &people {
        if person.mine {
            if let Some(new) = own(person.machine).filter(|new| new.at > named_at(settings, new.machine))
                && settings
                    .computer
                    .as_deref()
                    .is_none_or(|name| !same_name(name, &new.name))
                && settings.people.rename(&new.machine, new.name.clone()).is_ok()
            {
                note_name(settings, new);
            }
        } else if person.via.is_some() {
            let first = group(settings, person);
            let Some(theirs) = first.and_then(|first| settings.people.with_machine(&first)) else {
                continue;
            };
            let mut lists = known.lists.iter();
            let mut lists = lists
                .by_ref()
                .filter(|(p, ..)| group(settings, p) == first)
                .map(|(_, list, _)| list);
            // A person's computer always has their name before its own.
            if theirs.machine != person.machine
                && let Some(new) = newest(&mut lists, person.machine)
            {
                let name = format!("{} ({})", theirs.name, new.name);
                // If someone else has that name here, it keeps the old one.
                let _ = settings.people.rename(&person.machine, name);
            }
        }
    }
    if let Some(new) = own(me).filter(|new| new.at > named_at(settings, me))
        && !(settings.people.iter()).any(|p| p.mine && same_name(&p.name, &new.name))
    {
        settings.computer = Some(new.name.clone());
        note_name(settings, new);
    }
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The names of the person's computers, for the others.
fn names(settings: &Settings) -> Vec<Named> {
    let this = settings.machine.zip(settings.computer.as_ref());
    let others = settings.people.iter().filter(|p| p.mine);
    let all = this.into_iter().chain(others.map(|p| (p.machine, &p.name)));
    // Only what can be a computer's name: a number may have been added to a taken one.
    let all = all.filter(|(_, name)| clean_name(name).is_ok());
    all.map(|(machine, name)| Named {
        machine,
        name: name.clone(),
        at: named_at(settings, machine),
    })
    .take(MAX_COMPUTERS)
    .collect()
}

fn named_at(settings: &Settings, machine: EndpointId) -> u64 {
    let known = settings.names.iter().find(|named| named.machine == machine);
    known.map_or(0, |named| named.at)
}

fn note_name(settings: &mut Settings, new: Named) {
    let people = &settings.people;
    let me = settings.machine;
    (settings.names).retain(|n| {
        n.machine != new.machine && (me == Some(n.machine) || people.with_machine(&n.machine).is_some())
    });
    settings.names.push(new);
}

/// Notes that the person just chose this name.
fn name_now(settings: &mut Settings, machine: EndpointId, name: &str) {
    let new = Named {
        machine,
        name: name.to_owned(),
        // Newer than the last one, even if the clock was set back.
        at: now().max(named_at(settings, machine) + 1),
    };
    note_name(settings, new);
}

/// How the approval password of another computer of the person compares to the one here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Password {
    Same,
    /// It was changed there. The new one only has to be typed here once.
    Newer,
    /// It was changed here, and not typed there yet.
    Older,
    /// It has its own.
    Other,
    /// It is an older version, or hasn't been online since.
    Unknown,
}

pub fn password_of(store: &Store, settings: &Settings, computer: &Person) -> Result<Password> {
    let own = store.owner()?;
    let keys = keys_of(store, computer)?;
    let theirs = keys.last().context("no approval key")?;
    Ok(if theirs == own.public_key() {
        Password::Same
    } else if settings
        .key_changes
        .iter()
        .any(|change| change.old_key == *theirs)
    {
        Password::Older
    } else if known_owner(store, computer)?.is_none() {
        Password::Unknown
    } else if key_changes_since(store, computer, own.public_key())?.is_empty() {
        Password::Other
    } else {
        Password::Newer
    })
}

/// How that computer checks its approval password, if that fits its approval key.
fn known_owner(store: &Store, computer: &Person) -> Result<Option<Owner>> {
    let owner: Option<Owner> = store.read(&owner_file(&computer.machine)).ok().flatten();
    let keys = keys_of(store, computer)?;
    Ok(owner.filter(|owner| computer.mine && keys.last().is_some_and(|key| key == owner.public_key())))
}

/// The passwords that replaced the one here on the person's other computers, and the proof of that.
pub(crate) fn newer_passwords(store: &Store, settings: &Settings) -> Result<Vec<(Owner, Vec<KeyChange>)>> {
    let own = store.owner()?;
    let mut found: Vec<(Owner, Vec<KeyChange>)> = Vec::new();
    for computer in settings.people.iter().filter(|p| p.mine) {
        let changes = key_changes_since(store, computer, own.public_key())?;
        if let Some(owner) = known_owner(store, computer)?.filter(|_| !changes.is_empty())
            && found.iter().all(|(known, _)| known != &owner)
        {
            found.push((owner, changes));
        }
    }
    Ok(found)
}

/// How the password of the person's computer with this name is checked.
pub(crate) fn owner_of(store: &Store, settings: &Settings, computer: &str) -> Result<Owner> {
    let mut people = settings.people.iter();
    let computer = people
        .find(|person| person.mine && person.name == computer)
        .with_context(|| format!("no other computer of yours is called {computer:?}"))?;
    known_owner(store, computer)?.with_context(|| {
        format!(
            "{:?} has to be online first, with a Thisbe that is as new as this one",
            computer.name
        )
    })
}

/// Connects everyone that the person's other computers are connected with.
pub(crate) fn accept_all_from_own(store: &Store, settings: &mut Settings) -> Result<()> {
    for one in suggestions(store, settings)? {
        if one.via.mine {
            settings.people.add(one.person)?;
        }
    }
    Ok(())
}

/// What a new computer of the person gets from this one, once the words were compared.
pub fn welcome(settings: &Settings, owner: &Owner, approver: &Approver) -> Result<Welcome> {
    // Older than the list that is made when the new computer is saved here.
    let list = List::new(settings, now().saturating_sub(1), true);
    Ok(Welcome {
        person: settings.person.clone(),
        owner: owner.clone(),
        list: approver.sign(Purpose::Computers, &list)?,
    })
}

/// Sets this computer up like the person's other one that it just met.
pub fn set_up(store: &Store, machine: &SecretKey, computer: &str, joined: Joined) -> Result<String> {
    let Joined {
        other,
        welcome,
        approver,
    } = joined;
    let list = List::open(welcome.owner.public_key(), &other, &welcome.list)?;
    let mut settings = Settings::new(&welcome.person)?;
    settings.machine = Some(machine.public());
    let via = other.machine;
    let name = add_own(&mut settings, computer, other)?;
    for known in list.computers {
        // This one may have been connected before, under the same key.
        if known.machine != machine.public() && settings.people.with_machine(&known.machine).is_none() {
            settings.people.add(Person {
                mine: known.mine,
                via: Some(via),
                ..Person::new(known.name, known.machine, known.approval_key)
            })?;
        }
    }
    store.set_up_like(machine, &welcome.owner, &approver, &settings)?;
    let _lock = store.lock(crate::inbox::LOCK)?;
    store.write(&file(&via), &welcome.list)?;
    store.write(&owner_file(&via), &welcome.owner)?;
    Ok(name)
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
    let this_computer = clean_name(this_computer)?;
    if let Some(me) = settings.machine {
        name_now(settings, me, &this_computer);
    }
    settings.computer = Some(this_computer);
    let machine = other.machine;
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
    let name = settings.people.add(other)?;
    name_now(settings, machine, &name);
    Ok(name)
}

/// Changes what one of the person's own computers is called here: the connected one with this name, or this
/// computer. The others, and the people they are connected with, use the new name once they hear of it.
pub fn rename(settings: &mut Settings, computer: Option<&str>, name: &str) -> Result<()> {
    let name = clean_name(name)?;
    let same = |other: &str| same_name(other, &name);
    let Some(computer) = computer else {
        ensure!(
            !settings.people.iter().any(|p| p.mine && same(&p.name)),
            "another computer of yours is already called {name:?}"
        );
        if let Some(me) = settings.machine {
            name_now(settings, me, &name);
        }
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
    settings.people.rename(&machine, name.clone())?;
    name_now(settings, machine, &name);
    Ok(())
}

pub fn clean_name(name: &str) -> Result<String> {
    clean_line("the computer's name", name, MAX_NAME)
}
