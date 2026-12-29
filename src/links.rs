//! Which project of someone else is which one here. Everyone can call a project what they like.
//!
//! Each project has an id that never changes. Machines tell those who get something of a project its id, its
//! name and what it was called before, because notes and tasks are signed with the name they had then. The
//! same name means the same project, unless the person chose something else.

use anyhow::{Result, ensure};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::projects::{ANY, PRIVATE, Project, Projects};
use crate::settings::{Person, Settings};
use crate::status::clean_line;

/// What a machine says about one of its projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub id: String,
    pub name: String,
    /// What it was called before.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub was: Vec<String>,
}

pub const MAX_LISTED: usize = 200;
/// How many earlier names are kept.
pub const MAX_NAMES: usize = 10;

impl Listing {
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            self.id.len() == 32 && self.id.bytes().all(|b| b.is_ascii_hexdigit()),
            "unsuitable project id"
        );
        ensure!(self.was.len() <= MAX_NAMES, "too many names for one project");
        for name in self.names() {
            ensure!(
                clean_line("the project name", name, 40)? == name && ![PRIVATE, ANY].contains(&name),
                "unsuitable project name"
            );
        }
        Ok(())
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        [&self.name].into_iter().chain(&self.was).map(String::as_str)
    }
}

pub(crate) fn check_all(all: &[Listing]) -> Result<()> {
    ensure!(all.len() <= MAX_LISTED, "too many projects in one message");
    all.iter().try_for_each(Listing::check)
}

/// The person's choice for one project of someone else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub machine: EndpointId,
    /// The other machine's id for it.
    pub theirs: String,
    /// The name here, or nothing if it is none of the person's.
    pub mine: Option<String>,
}

/// Part of the approved settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Links(Vec<Link>);

impl Links {
    pub fn set(&mut self, link: Link) {
        // One project here is one project there.
        self.0.retain(|old| {
            old.machine != link.machine
                || (old.theirs != link.theirs && (old.mine.is_none() || old.mine != link.mine))
        });
        self.0.push(link);
    }

    /// Goes back to comparing names.
    pub fn forget(&mut self, machine: &EndpointId, theirs: &str) {
        self.0
            .retain(|old| old.machine != *machine || old.theirs != theirs);
    }

    pub(crate) fn retain(&mut self, keep: impl Fn(&Link) -> bool) {
        self.0.retain(keep);
    }

    pub(crate) fn rename(&mut self, old: &str, new: &str) {
        let all = self.0.iter_mut().filter_map(|link| link.mine.as_mut());
        all.filter(|mine| *mine == old)
            .for_each(|mine| new.clone_into(mine));
    }

    pub fn chosen(&self, machine: &EndpointId, theirs: &str) -> Option<&Link> {
        let mut all = self.0.iter();
        all.find(|link| link.machine == *machine && link.theirs == theirs)
    }

    /// The project here that is this one of theirs.
    pub fn project<'a>(
        &self,
        projects: &'a Projects,
        machine: &EndpointId,
        theirs: &Listing,
    ) -> Option<&'a Project> {
        if let Some(link) = self.chosen(machine, &theirs.id) {
            return projects.own(link.mine.as_deref()?);
        }
        let mut same = projects
            .iter()
            .filter(|mine| theirs.names().any(|name| mine.is_called(name)));
        // Not if it could be more than one, or if this one is chosen for another of theirs.
        let found = same.next().filter(|_| same.next().is_none())?;
        let taken = |link: &Link| link.machine == *machine && link.mine.as_ref() == Some(&found.name);
        (!self.0.iter().any(taken)).then_some(found)
    }

    /// The project here that this machine means with a name. Older versions list nothing, and then only the
    /// name counts.
    pub fn named<'a>(
        &self,
        projects: &'a Projects,
        machine: &EndpointId,
        listed: &[Listing],
        name: &str,
    ) -> Option<&'a Project> {
        let now = listed.iter().find(|one| one.name == name);
        let mut before = listed.iter().filter(|one| one.was.iter().any(|was| was == name));
        match now.or_else(|| before.next()) {
            Some(theirs) => self.project(projects, machine, theirs),
            None => projects.own(name),
        }
    }
}

/// One project of someone else, for the person to see or choose what it is here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Found {
    pub person: String,
    pub id: String,
    pub name: String,
    pub mine: Option<String>,
    /// Whether the person chose that, also if they chose none.
    pub chosen: bool,
    /// One here with almost the same name, if nothing is known yet.
    pub suggested: Option<String>,
}

/// Everything this person shares, and what it is here.
pub fn all_of(settings: &Settings, person: &Person, listed: &[Listing]) -> Vec<Found> {
    let projects = &settings.projects;
    let found = listed.iter().map(|theirs| {
        let mine = settings.links.project(projects, &person.machine, theirs);
        let chosen = settings.links.chosen(&person.machine, &theirs.id).is_some();
        let same = |one: &&Project| theirs.names().any(|name| plain(name) == plain(&one.name));
        let suggested = projects.iter().find(same).filter(|_| mine.is_none() && !chosen);
        Found {
            person: person.name.clone(),
            id: theirs.id.clone(),
            name: theirs.name.clone(),
            mine: mine.map(|project| project.name.clone()),
            chosen,
            suggested: suggested.map(|project| project.name.clone()),
        }
    });
    found.collect()
}

/// Without capitals, spaces and signs.
fn plain(name: &str) -> String {
    let letters = name.chars().filter(|c| c.is_alphanumeric());
    let plain: String = letters.flat_map(char::to_lowercase).collect();
    if plain.is_empty() { name.to_owned() } else { plain }
}

/// What to call someone's project here.
pub(crate) fn label(projects: &Projects, found: Option<&Project>, person: &str, name: &str) -> String {
    match found {
        Some(project) => project.name.clone(),
        // It must not look like the one here with the same name.
        None if projects.own(name).is_some() => format!("{name} ({person})"),
        None => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(id: char, name: &str, was: &[&str]) -> Listing {
        Listing {
            id: id.to_string().repeat(32),
            name: name.into(),
            was: was.iter().map(|&was| was.into()).collect(),
        }
    }

    #[test]
    fn names_are_compared_until_the_person_chooses() {
        let temp = tempfile::tempdir().unwrap();
        let mut settings = Settings::new("Alex").unwrap();
        for name in ["scholarr", "garden"] {
            std::fs::create_dir_all(temp.path().join(name).join(".git")).unwrap();
            settings.projects.add(name, &temp.path().join(name)).unwrap();
        }
        let machine = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let person = Person::new("Sam".into(), machine, String::new());
        let listed = [listing('a', "Scholarr", &[]), listing('b', "Beds", &["garden"])];
        let found = all_of(&settings, &person, &listed);
        assert_eq!(found[0].suggested.as_deref(), Some("scholarr"));
        assert_eq!(
            (&found[0].mine, found[1].mine.as_deref()),
            (&None, Some("garden"))
        );

        // A project here can only be one of theirs.
        settings.link(machine, &listed[0].id, Some("garden")).unwrap();
        let found = all_of(&settings, &person, &listed);
        assert_eq!(
            (found[0].mine.as_deref(), &found[1].mine),
            (Some("garden"), &None)
        );
        settings.rename_project("garden", "flowers").unwrap();
        let name = |settings: &Settings, name: &str| {
            let found = (settings.links).named(&settings.projects, &machine, &listed, name);
            found.map(|project| project.name.clone())
        };
        assert_eq!(name(&settings, "Scholarr").as_deref(), Some("flowers"));
        assert_eq!(name(&settings, "garden"), None);
        settings.link(machine, &listed[0].id, None).unwrap();
        assert_eq!(name(&settings, "Scholarr"), None);
        assert!(settings.link(machine, &listed[0].id, Some("unknown")).is_err());

        for bad in ["*", "**", " a", ""] {
            assert!(listing('a', bad, &[]).check().is_err(), "{bad:?}");
        }
        assert!(listing('x', "fine", &[]).check().is_err());
        assert!(listing('a', "fine", &["*"]).check().is_err());
    }
}
