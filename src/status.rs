//! Turns what an agent reports into the only status that may be sent.

use std::collections::BTreeSet;
use std::fmt;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::projects::{Project, git};
use crate::scan::scan;
use crate::settings::Settings;

pub const MAX_SUMMARY: usize = 140;
pub const MAX_FILES: usize = 50;
pub(crate) const MAX_FILE_NAME: usize = 200;
const MAX_REPORTED_FILES: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Activity {
    Working,
    Waiting,
}

/// What an agent says about itself. Not trusted, and never sent as it is.
#[derive(Debug, Clone)]
pub struct Report {
    /// Tells this session apart from others. Made by `sessions::label`, so it says nothing private.
    pub session: String,
    pub folder: PathBuf,
    pub agent: String,
    pub activity: Activity,
    pub summary: Option<String>,
    pub files: Vec<PathBuf>,
    /// Seconds since 1970.
    pub updated_at: u64,
}

/// A status that passed every check. Its fields are private, so [`prepare`] is the only way to
/// make one, and there is no field for anything that has not been thought about.
#[derive(Debug, Clone, Serialize)]
pub struct OutgoingStatus {
    session: String,
    person: String,
    agent: String,
    project: String,
    branch: Option<String>,
    activity: Activity,
    summary: Option<String>,
    files: Vec<String>,
    /// How many shareable files did not fit in `files`.
    more_files: usize,
    /// Seconds since 1970.
    updated_at: u64,
}

impl OutgoingStatus {
    pub fn project(&self) -> &str {
        &self.project
    }
}

/// A file that will not be mentioned, and why. For this machine only.
#[derive(Debug, Clone)]
pub struct LeftOut {
    pub file: PathBuf,
    pub reason: &'static str,
}

#[derive(Debug)]
pub enum Outcome {
    Ready {
        status: OutgoingStatus,
        left_out: Vec<LeftOut>,
    },
    /// The folder is not in a shared project, so nothing may be sent.
    NotShared,
    /// Something looks like a secret, so nothing may be sent.
    Blocked(Vec<BlockedField>),
}

#[derive(Debug)]
pub struct BlockedField {
    pub field: &'static str,
    pub reason: String,
}

impl fmt::Display for BlockedField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.field, self.reason)
    }
}

pub fn prepare(settings: &Settings, report: &Report) -> Result<Outcome> {
    let Some(project) = &settings.projects.containing(&report.folder) else {
        return Ok(Outcome::NotShared);
    };

    let summary = report
        .summary
        .as_deref()
        .map(|text| -> Result<String> {
            let text = clean_line("the summary", text, MAX_SUMMARY)?;
            ensure!(
                !mentions_full_path(&text, project),
                "the summary contains a full path on this machine"
            );
            Ok(text)
        })
        .transpose()?;
    let (mut files, left_out) = shareable_files(project, report)?;
    let more_files = files.len().saturating_sub(MAX_FILES);
    files.truncate(MAX_FILES);

    let status = OutgoingStatus {
        session: session_label(&report.session)?,
        person: settings.person.clone(),
        agent: clean_line("the agent's name", &report.agent, 40)?,
        project: project.name.clone(),
        branch: current_branch(project)?,
        activity: report.activity,
        summary,
        files,
        more_files,
        updated_at: report.updated_at,
    };

    let blocked: Vec<_> = status
        .texts()
        .flat_map(|(field, text)| block_reasons(settings, field, text))
        .collect();
    if blocked.is_empty() {
        Ok(Outcome::Ready { status, left_out })
    } else {
        Ok(Outcome::Blocked(blocked))
    }
}

/// Secrets and private words in one piece of text.
pub(crate) fn block_reasons(settings: &Settings, field: &'static str, text: &str) -> Vec<BlockedField> {
    let secrets = scan(text, &settings.allowed);
    let secrets = secrets.into_iter().map(|finding| finding.to_string());
    let word = settings
        .private_words
        .find(text)
        .map(|word| format!("private word {word:?}"));
    secrets
        .chain(word)
        .map(|reason| BlockedField { field, reason })
        .collect()
}

impl OutgoingStatus {
    /// Every piece of text that will be sent. Listing the fields without `..` means that adding one
    /// does not compile until someone decides how it is scanned.
    fn texts(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let OutgoingStatus {
            session: _, // Checked by `session_label`.
            person,
            agent,
            project,
            branch,
            activity: _,
            summary,
            files,
            more_files: _,
            updated_at: _,
        } = self;
        [
            ("person", person.as_str()),
            ("agent", agent),
            ("project", project),
        ]
        .into_iter()
        .chain(branch.iter().map(|b| ("branch", b.as_str())))
        .chain(summary.iter().map(|s| ("summary", s.as_str())))
        .chain(files.iter().map(|f| ("file name", f.as_str())))
    }
}

/// Accepts only the 16 hexadecimal characters made by `sessions::label`.
pub(crate) fn session_label(text: &str) -> Result<String> {
    ensure!(
        text.len() == 16 && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "the session label is not valid"
    );
    Ok(text.to_owned())
}

/// Accepts one line of ordinary text. Hidden characters are refused because they can disguise a
/// secret from the scan or change how the text looks to the person reading it.
pub fn clean_line(what: &str, text: &str, max: usize) -> Result<String> {
    let text = text.trim();
    ensure!(!text.is_empty(), "{what} is empty");
    ensure!(
        text.chars().count() <= max,
        "{what} is longer than {max} characters"
    );
    ensure!(
        !text.chars().any(is_hidden),
        "{what} must be one line without hidden characters"
    );
    Ok(text.to_owned())
}

pub(crate) fn is_hidden(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}'
            | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
}

static FULL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:^|[^\w./])(?:/(?:home|users|root|opt|etc|var|tmp|mnt|media|srv|usr|private|volumes|run|data)/|~[\w-]*/|[a-z]:[\\/]|\\\\\w)|file://"#,
    )
    .expect("built-in pattern")
});

static HOME_FOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^\w./])(?:/(?:home|users)/\w|[a-z]:[\\/]users[\\/]\w)").expect("built-in pattern")
});

/// Less strict than for a summary: a note may mention `/etc/hosts`, but not someone's own folders.
pub(crate) fn mentions_home_folder(text: &str, project: &Project) -> bool {
    HOME_FOLDER.is_match(text) || project.root.to_str().is_some_and(|root| text.contains(root))
}

fn mentions_full_path(text: &str, project: &Project) -> bool {
    FULL_PATH.is_match(text) || project.root.to_str().is_some_and(|root| text.contains(root))
}

fn shareable_files(project: &Project, report: &Report) -> Result<(Vec<String>, Vec<LeftOut>)> {
    ensure!(
        report.files.len() <= MAX_REPORTED_FILES,
        "more than {MAX_REPORTED_FILES} files were reported"
    );
    let folder = dunce::canonicalize(&report.folder)?;
    let mut names = BTreeSet::new();
    let mut left_out = Vec::new();
    for file in &report.files {
        match name_in_project(project, &folder.join(file)) {
            Ok(name) => {
                names.insert(name);
            }
            Err(reason) => left_out.push(LeftOut {
                file: file.clone(),
                reason,
            }),
        }
    }
    for name in ignored_by_git(project, &names)? {
        names.remove(&name);
        left_out.push(LeftOut {
            file: name.into(),
            reason: "ignored by git",
        });
    }
    Ok((names.into_iter().collect(), left_out))
}

/// The file's path inside the project, after following links, or why it cannot be shared.
fn name_in_project(project: &Project, file: &Path) -> Result<String, &'static str> {
    let real = resolve(file).ok_or("could not be found")?;
    let inside = real
        .strip_prefix(&project.root)
        .map_err(|_| "outside the project")?;
    let mut parts = Vec::new();
    for part in inside.components() {
        match part {
            Component::Normal(p) => parts.push(p.to_str().ok_or("not a valid text name")?),
            _ => return Err("not a normal path"),
        }
    }
    if parts.is_empty() {
        return Err("is the project folder itself");
    }
    if parts.iter().any(|p| p.eq_ignore_ascii_case(".git")) {
        return Err("part of git's own files");
    }
    let nested = real
        .ancestors()
        .take_while(|dir| *dir != project.root)
        .any(|dir| dir.join(".git").exists());
    if nested {
        return Err("in a different repository");
    }
    let name = parts.join("/");
    if name.chars().any(is_hidden) {
        return Err("has hidden characters in its name");
    }
    if name.chars().count() > MAX_FILE_NAME {
        return Err("has a very long name");
    }
    Ok(name)
}

/// Follows links. A deleted file has no real path, so its closest existing folder is used.
fn resolve(file: &Path) -> Option<PathBuf> {
    let existing = file
        .ancestors()
        .find_map(|dir| Some((dir, dunce::canonicalize(dir).ok()?)))?;
    let rest = file.strip_prefix(existing.0).ok()?;
    if !rest.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    // Joining an empty path would add a trailing separator.
    Some(if rest.as_os_str().is_empty() {
        existing.1
    } else {
        existing.1.join(rest)
    })
}

fn ignored_by_git(project: &Project, names: &BTreeSet<String>) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = git(&project.root)
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run git")?;
    // The leading `./` stops git from reading a name such as `:(top)x` as a pattern.
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input: Vec<u8> = names
        .iter()
        .flat_map(|n| [b"./", n.as_bytes(), b"\0"].concat())
        .collect();
    // A separate thread, because git may fill its output before it has read everything.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output()?;
    let wrote = writer.join().expect("writer thread does not panic");
    // 0: some are ignored. 1: none are. Anything else means the answer is unknown.
    if !matches!(output.status.code(), Some(0 | 1)) {
        bail!(
            "git could not say which files are ignored: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    wrote.context("could not send file names to git")?;
    output
        .stdout
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| {
            let name = name
                .strip_prefix(b"./")
                .context("git returned an unexpected name")?;
            String::from_utf8(name.to_vec()).context("git returned an unreadable name")
        })
        .collect()
}

fn current_branch(project: &Project) -> Result<Option<String>> {
    let output = git(&project.root)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .context("could not run git")?;
    match output.status.code() {
        Some(0) => clean_line("the branch name", &String::from_utf8(output.stdout)?, 200).map(Some),
        Some(1) => Ok(None), // Not on a branch.
        _ => bail!(
            "git could not read the branch: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}
