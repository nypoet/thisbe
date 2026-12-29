//! Everything the person has approved on this machine.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use iroh::{EndpointId, RelayUrl};
use serde::{Deserialize, Serialize};

use crate::approval::{Approver, Owner, Purpose, Signed};
use crate::computers::{Lists, Named};
use crate::links::{Link, Links};
use crate::models::{self, ModelSettings};
use crate::projects::{Projects, Sees};
use crate::scan::{Allowed, PrivateWords};
use crate::status::clean_line;
use crate::tasks::TaskSettings;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// The machine they are for. Several computers of one person can have the same approval password, and
    /// what was approved on one doesn't count on another.
    #[serde(default)]
    pub machine: Option<EndpointId>,
    /// The name other people see.
    pub person: String,
    pub projects: Projects,
    /// Which projects of others are which ones here.
    #[serde(default)]
    pub links: Links,
    pub allowed: Allowed,
    pub private_words: PrivateWords,
    pub people: People,
    /// A relay to use instead of iroh's public ones.
    pub relay: Option<RelayUrl>,
    /// A private git repository to sync notes through as well.
    #[serde(default)]
    pub notes_repo: Option<String>,
    #[serde(default)]
    pub tasks: TaskSettings,
    #[serde(default)]
    pub models: ModelSettings,
    /// What this computer is called among the person's own ones.
    #[serde(default)]
    pub computer: Option<String>,
    /// When each of the person's computers got its name, so that the newest one wins everywhere.
    #[serde(default)]
    pub names: Vec<Named>,
    /// The person's own computers that were taken away.
    #[serde(default)]
    pub removed: Vec<EndpointId>,
    /// What others are told about the person's computers. Made again for each change.
    #[serde(default)]
    pub lists: Option<Lists>,
    /// Proof, for people who know an older approval key, of which key replaced it.
    pub key_changes: Vec<KeyChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyChange {
    pub old_key: String,
    /// The new public key, signed with the old one.
    pub new_key: Signed,
}

impl Settings {
    pub fn new(person: &str) -> Result<Self> {
        Ok(Settings {
            machine: None,
            person: clean_line("your name", person, 40)?,
            projects: Projects::default(),
            links: Links::default(),
            allowed: Allowed::new()?,
            private_words: PrivateWords::default(),
            people: People::default(),
            relay: None,
            notes_repo: None,
            tasks: TaskSettings::default(),
            models: ModelSettings::default(),
            computer: None,
            names: Vec::new(),
            removed: Vec::new(),
            lists: None,
            key_changes: Vec::new(),
        })
    }

    /// Whether this machine is another computer of the person at this one.
    pub fn is_mine(&self, machine: &EndpointId) -> bool {
        self.people
            .with_machine(machine)
            .is_some_and(|person| person.mine)
    }

    /// Connects someone who was just met or accepted. A further computer of someone gets what the one that
    /// vouched for it gets, and anyone else gets nothing until the person chooses it.
    pub fn connect(&mut self, person: Person) -> Result<String> {
        let via = person.via.and_then(|via| self.people.with_machine(&via)).cloned();
        for project in self.projects.iter_mut() {
            project.keep_others_out(self.people.iter());
            if let Some(via) = via.as_ref().filter(|via| !via.mine && !person.mine) {
                project.shares.push((person.machine, project.sees(via)));
            }
        }
        self.people.add(person)
    }

    /// Whether this machine gets anything of the project.
    pub fn is_shown(&self, machine: &EndpointId, project: &str) -> bool {
        let person = self.people.with_machine(machine);
        person.is_some_and(|person| self.projects.sees(person, project) != Sees::Nothing)
    }

    /// Chooses what someone gets of a project. With nothing, what was allowed for it ends too.
    pub fn show(&mut self, project: &str, machine: EndpointId, sees: Sees) -> Result<()> {
        ensure!(
            self.people.with_machine(&machine).is_some(),
            "that person is not connected"
        );
        (self.projects.named(project)?).show(self.people.iter(), machine, sees);
        if sees == Sees::Nothing {
            (self.tasks.rules).retain(|rule| rule.machine != machine || rule.project != project);
            (self.models.lend).retain(|lent| lent.machine != machine || lent.project != project);
        }
        Ok(())
    }

    /// Disconnects someone. What was allowed for them must not come back if they are connected again.
    pub fn remove_person(&mut self, name: &str) -> Result<()> {
        let person = self.people.remove(name)?;
        for project in self.projects.iter_mut() {
            project.shares.retain(|(machine, _)| *machine != person.machine);
        }
        if person.mine {
            self.removed.retain(|machine| *machine != person.machine);
            self.removed.push(person.machine);
            let extra = self.removed.len().saturating_sub(MAX_REMOVED);
            self.removed.drain(..extra);
        }
        self.tasks.rules.retain(|rule| rule.machine != person.machine);
        self.links.retain(|link| link.machine != person.machine);
        models::forget(self, |machine, _| *machine == person.machine);
        Ok(())
    }

    /// Shares a project, at first only between the person's own computers. One that was only on the list for
    /// using other people's models keeps doing that, and they still don't learn its name.
    pub fn share_project(&mut self, name: &str, folder: &Path) -> Result<()> {
        let mut projects = self.projects.clone();
        let new = projects.add(name, folder)?.clone();
        let before = self.models.private.at(&new.root).map(|old| old.name.clone());
        ensure!(
            (self.models.private.iter()).all(|p| p.name != new.name || p.root == new.root),
            "another folder that uses other people's models has this name already"
        );
        if let Some(before) = before {
            self.models.private.retain(|p| p.root != new.root);
            let borrow = self.models.borrow.iter_mut();
            borrow
                .filter(|one| one.project == before)
                .for_each(|one| one.project.clone_from(&new.name));
        }
        self.projects = projects;
        Ok(())
    }

    /// Lets a project that isn't shared use what someone lends. Without a folder, it is one that does already.
    pub fn borrow_private(
        &mut self,
        machine: EndpointId,
        name: &str,
        folder: Option<&Path>,
        auto: BTreeSet<String>,
    ) -> Result<()> {
        let mut private = self.models.private.clone();
        // It may already use someone else's models.
        let known = folder
            .and_then(|folder| private.at(folder))
            .map(|p| p.name.clone());
        let name = match (known, folder) {
            (Some(known), _) => known,
            (None, None) => name.to_owned(),
            (None, Some(folder)) => {
                let new = private.add(name, folder)?;
                ensure!(
                    !(self.projects.iter()).any(|p| p.is_called(&new.name) || p.root == new.root),
                    "this name or folder is already a project that you share"
                );
                new.name.clone()
            }
        };
        ensure!(private.iter().any(|p| p.name == name), "choose a private project");
        self.models.private = private;
        self.models.borrow(machine, &name, Some(auto));
        Ok(())
    }

    /// Gives a project another name here. Others keep theirs, and everything that was chosen stays.
    pub fn rename_project(&mut self, old: &str, new: &str) -> Result<()> {
        let mut projects = self.projects.clone();
        let new = projects.rename(old, new)?;
        ensure!(
            self.models.private.iter().all(|p| p.name != new),
            "another folder that uses other people's models has this name already"
        );
        self.projects = projects;
        self.links.rename(old, &new);
        let rules = self.tasks.rules.iter_mut().map(|one| &mut one.project);
        let alone = self.tasks.alone.iter_mut().map(|one| &mut one.project);
        let lend = self.models.lend.iter_mut().map(|one| &mut one.project);
        let borrow = self.models.borrow.iter_mut().map(|one| &mut one.project);
        let all = rules.chain(alone).chain(lend).chain(borrow);
        all.filter(|name| *name == old)
            .for_each(|name| name.clone_from(&new));
        Ok(())
    }

    /// Chooses which project here is the one that someone else calls `theirs`, or none.
    pub fn link(&mut self, machine: EndpointId, theirs: &str, mine: Option<&str>) -> Result<()> {
        if let Some(mine) = mine {
            self.projects.named(mine)?;
        }
        self.links.set(Link {
            machine,
            theirs: theirs.to_owned(),
            mine: mine.map(str::to_owned),
        });
        Ok(())
    }

    /// Whether notes and reports about this project may go to this machine without asking.
    pub fn shares_freely(&self, machine: &EndpointId, project: &str) -> bool {
        self.tasks.shares_freely(machine, self.projects.now(project))
    }

    /// Stops sharing a project. The same name could mean something else later.
    pub fn remove_project(&mut self, name: &str) -> Result<()> {
        self.projects.remove(name)?;
        self.tasks.rules.retain(|rule| rule.project != name);
        self.tasks.stop_alone(name);
        self.links.retain(|link| link.mine.as_deref() != Some(name));
        models::forget(self, |_, project| project == name);
        Ok(())
    }

    /// Records the change from one approval key to the next.
    pub fn change_key(&mut self, old: &Owner, approver: &Approver, new: &Owner) -> Result<()> {
        let new_key = approver.sign(Purpose::KeyChange, &new.public_key())?;
        self.key_changes.push(KeyChange {
            old_key: old.public_key().to_owned(),
            new_key,
        });
        Ok(())
    }
}

/// Someone else's machine that was paired with this one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub name: String,
    pub machine: EndpointId,
    /// Their public approval key when we paired.
    pub approval_key: String,
    /// Whether it is another computer of the person at this one.
    #[serde(default)]
    pub mine: bool,
    /// The connected computer that vouched for this one, if there was no invite.
    #[serde(default)]
    pub via: Option<EndpointId>,
}

impl Person {
    pub fn new(name: String, machine: EndpointId, approval_key: String) -> Self {
        Person {
            name,
            machine,
            approval_key,
            mine: false,
            via: None,
        }
    }
}

const MAX_REMOVED: usize = 50;
/// What Thisbe calls the person at this machine, so nobody else may have these names.
const RESERVED: [&str; 2] = ["you", "your user"];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct People(Vec<Person>);

impl People {
    pub fn iter(&self) -> impl Iterator<Item = &Person> {
        self.0.iter()
    }

    pub fn with_machine(&self, machine: &EndpointId) -> Option<&Person> {
        self.0.iter().find(|p| p.machine == *machine)
    }

    /// Adds a person, with a number after their name if it is already taken. Returns the name.
    pub fn add(&mut self, mut person: Person) -> Result<String> {
        ensure!(
            self.with_machine(&person.machine).is_none(),
            "that machine is already connected"
        );
        let name = person.name;
        person.name = (1..)
            .map(|n| {
                if n == 1 {
                    name.clone()
                } else {
                    format!("{name} ({n})")
                }
            })
            .find(|name| {
                let name = name.to_lowercase();
                !RESERVED.contains(&name.as_str()) && self.0.iter().all(|p| p.name.to_lowercase() != name)
            })
            .expect("numbers don't run out");
        self.0.push(person);
        Ok(self.0.last().expect("just added").name.clone())
    }

    /// Changes what a machine is called here. What is allowed for it stays the same.
    pub(crate) fn rename(&mut self, machine: &EndpointId, name: String) -> Result<()> {
        let lower = name.to_lowercase();
        ensure!(
            !RESERVED.contains(&lower.as_str())
                && (self.0.iter()).all(|p| p.machine == *machine || p.name.to_lowercase() != lower),
            "the name {name:?} is already taken"
        );
        let person = self.0.iter_mut().find(|p| p.machine == *machine);
        person.context("that machine is not connected")?.name = name;
        Ok(())
    }

    pub fn remove(&mut self, name: &str) -> Result<Person> {
        let index = self.0.iter().position(|p| p.name == name);
        Ok(self
            .0
            .remove(index.with_context(|| format!("nobody connected is called {name:?}"))?))
    }
}
