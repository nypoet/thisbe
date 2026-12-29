//! The list of projects a person has chosen to share. Everything else stays unmentioned.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use iroh::EndpointId;
use serde::{Deserialize, Serialize};

use crate::settings::Person;
use crate::status::clean_line;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// The name other people see.
    pub name: String,
    /// The top folder of the git repository. Never sent.
    pub root: PathBuf,
    /// What was chosen for each machine.
    #[serde(default)]
    pub shares: Vec<(EndpointId, Sees)>,
    /// What other people get if nothing was chosen for them. Before that was possible, it was everything.
    #[serde(default = "everything")]
    pub others: Sees,
    /// Whether the person's agents may merge what others did for them, if every check passes.
    #[serde(default)]
    pub merge: bool,
}

/// How much of a project someone gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sees {
    /// Not even that it exists.
    Nothing,
    /// Tasks and what is said about them, but no status and no notes.
    Tasks,
    Everything,
}

fn everything() -> Sees {
    Sees::Everything
}

impl Project {
    pub fn sees(&self, person: &Person) -> Sees {
        let chosen = self.shares.iter().find(|(machine, _)| *machine == person.machine);
        match chosen {
            Some((_, sees)) => *sees,
            None if person.mine => Sees::Everything,
            None => self.others,
        }
    }

    /// Chooses what someone gets. Whoever is connected later then gets nothing until that is chosen too.
    pub fn show<'a>(
        &mut self,
        people: impl IntoIterator<Item = &'a Person>,
        machine: EndpointId,
        sees: Sees,
    ) {
        self.keep_others_out(people);
        self.shares.retain(|(old, _)| *old != machine);
        self.shares.push((machine, sees));
    }

    /// Leaves everything as it is for these people, and gives nothing to anyone else.
    pub(crate) fn keep_others_out<'a>(&mut self, people: impl IntoIterator<Item = &'a Person>) {
        if self.others == Sees::Nothing {
            return;
        }
        let now: Vec<_> = (people.into_iter().filter(|person| !person.mine))
            .map(|person| (person.machine, self.sees(person)))
            .collect();
        self.shares
            .retain(|(old, _)| now.iter().all(|(machine, _)| machine != old));
        self.shares.extend(now);
        self.others = Sees::Nothing;
    }
}

/// Stands for any project that isn't shared, so its name stays on this computer. No project can have it.
pub const PRIVATE: &str = "*";
/// Stands for every project of another computer of the same person, shared or not. No project can have it.
pub const ANY: &str = "**";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projects(Vec<Project>);

impl Projects {
    pub fn iter(&self) -> impl Iterator<Item = &Project> {
        self.0.iter()
    }

    /// What someone gets of the project with this name. Of one that isn't on the list, that is nothing.
    pub fn sees(&self, person: &Person, name: &str) -> Sees {
        let project = self.0.iter().find(|project| project.name == name);
        project.map_or(Sees::Nothing, |project| project.sees(person))
    }

    pub fn named(&mut self, name: &str) -> Result<&mut Project> {
        let project = self.0.iter_mut().find(|project| project.name == name);
        project.with_context(|| format!("no shared project is called {name:?}"))
    }

    pub(crate) fn iter_mut(&mut self) -> impl Iterator<Item = &mut Project> {
        self.0.iter_mut()
    }

    /// Adds a project that only the person's own computers get.
    pub fn add(&mut self, name: &str, folder: &Path) -> Result<&mut Project> {
        let name = clean_line("the project name", name, 40)?;
        ensure!(
            name != PRIVATE && name != ANY,
            "a project can't be called {name:?}"
        );
        let root =
            dunce::canonicalize(folder).with_context(|| format!("could not find {}", folder.display()))?;
        ensure!(
            root.join(".git").exists(),
            "{} is not the top folder of a git repository",
            root.display()
        );
        ensure!(root.to_str().is_some(), "the folder's path is not valid text");
        ensure!(
            self.0.iter().all(|p| p.name != name),
            "a project called {name:?} is already on the list"
        );
        ensure!(
            self.0.iter().all(|p| p.root != root),
            "{} is already on the list",
            root.display()
        );
        self.0.push(Project {
            name,
            root,
            shares: Vec::new(),
            others: Sees::Nothing,
            merge: false,
        });
        Ok(self.0.last_mut().expect("just added"))
    }

    pub fn remove(&mut self, name: &str) -> Result<()> {
        let before = self.0.len();
        self.0.retain(|p| p.name != name);
        ensure!(self.0.len() < before, "no shared project is called {name:?}");
        Ok(())
    }

    /// The project with exactly this folder.
    pub(crate) fn at(&self, folder: &Path) -> Option<&Project> {
        let root = dunce::canonicalize(folder).ok()?;
        self.0.iter().find(|p| p.root == root)
    }

    pub(crate) fn retain(&mut self, keep: impl Fn(&Project) -> bool) {
        self.0.retain(keep);
    }

    /// The project on this list that a folder belongs to, if any.
    ///
    /// A separate repository inside a shared one is a different project, so it does not count.
    /// A git worktree of a shared project does count, and is returned with its own folder as `root`.
    pub fn containing(&self, folder: &Path) -> Option<Project> {
        let folder = dunce::canonicalize(folder).ok()?;
        let repo = folder.ancestors().find(|dir| dir.join(".git").exists())?;
        if let Some(project) = self.0.iter().find(|p| p.root == repo) {
            return Some(project.clone());
        }
        let project = self.0.iter().find(|p| is_worktree(p, repo))?;
        Some(Project {
            root: repo.to_owned(),
            ..project.clone()
        })
    }
}

/// Both sides must agree. The folder has to point into the project's git data, and the project has to
/// list the folder, so neither a folder claiming to be a worktree nor an old entry is enough.
fn is_worktree(project: &Project, folder: &Path) -> bool {
    let points_to_project = || -> Option<bool> {
        let link = std::fs::read_to_string(folder.join(".git")).ok()?;
        let data = dunce::canonicalize(folder.join(link.strip_prefix("gitdir:")?.trim())).ok()?;
        Some(data.parent()? == dunce::canonicalize(project.root.join(".git/worktrees")).ok()?)
    };
    let project_lists_it = || -> Option<bool> {
        let output = git(&project.root)
            .args(["worktree", "list", "--porcelain", "-z"])
            .output()
            .ok()?;
        let listed = String::from_utf8(output.stdout).ok()?;
        let found = listed
            .split('\0')
            .filter_map(|line| line.strip_prefix("worktree "))
            .any(|path| dunce::canonicalize(path).is_ok_and(|path| path == folder));
        Some(output.status.success() && found)
    };
    points_to_project() == Some(true) && project_lists_it() == Some(true)
}

/// Git, run in `folder` and nowhere else.
pub(crate) fn git(folder: &Path) -> Command {
    let mut git = Command::new("git");
    // Inside a git hook these variables would point git at another repository.
    for (key, _) in std::env::vars_os().filter(|(key, _)| is_git_variable(key)) {
        git.env_remove(key);
    }
    git.args(["-c", "core.fsmonitor=false", "-C"])
        .arg(folder)
        .stdin(Stdio::null());
    git
}

fn is_git_variable(key: &OsStr) -> bool {
    key.to_str()
        .is_some_and(|k| k.to_ascii_uppercase().starts_with("GIT_"))
}
