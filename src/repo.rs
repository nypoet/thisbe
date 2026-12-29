//! The history of the person's notes in git, and the optional private repository they can sync through.
//!
//! Every machine writes only to its own branch. Nothing from a repository is ever checked out: files are
//! read as data and go through the same checks as notes from a direct connection, so links, hooks and
//! settings in it have no effect.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use iroh::EndpointId;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::approval::Signed;
use crate::notes::{self, Content, Message, Note};
use crate::projects::{Sees, git};
use crate::settings::{Person, Settings};
use crate::status::is_hidden;
use crate::store::{Store, now};

const FOLDER: &str = "notes/history.git";
const LAST_SYNC: &str = "notes/last-sync.json";
const LOCK: &str = "history";
const KEYS: &str = "keys.json";
const NEXT: &str = "refs/thisbe/next";
const REMOTE_OWN: &str = "refs/thisbe/own";
/// The same limits as for a direct connection.
const MAX_FILE_BYTES: u64 = 128 * 1024;
const MAX_FILES: usize = 1001;
const PATIENCE: Duration = Duration::from_secs(60);

static BRANCH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^refs/heads/[a-z0-9-]{1,40}/([0-9a-f]{64})$").expect("built-in pattern"));
static COMMIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}$").expect("built-in pattern"));

/// How the last sync with the repository went. For this machine only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastSync {
    pub at: u64,
    pub problem: Option<String>,
}

pub fn last_sync(store: &Store) -> Result<Option<LastSync>> {
    store.read(Path::new(LAST_SYNC))
}

pub(crate) fn save_last_sync(store: &Store, result: &Result<()>) -> Result<()> {
    let problem = result.as_ref().err().map(|error| format!("{error:#}"));
    store.write(Path::new(LAST_SYNC), &LastSync { at: now(), problem })
}

// The local history

/// Saves the notes as they are now, if anything changed since the last time. Returns the newest commit.
pub fn record(store: &Store, settings: &Settings) -> Result<Option<String>> {
    let _lock = store.lock(LOCK)?;
    let repo = open(store)?;
    record_onto(store, settings, &repo, None)
}

fn record_onto(
    store: &Store,
    settings: &Settings,
    repo: &Path,
    remote: Option<&str>,
) -> Result<Option<String>> {
    let branch = own_branch(store, settings)?;
    let last = commit_at(repo, &branch)?;
    let files = files(store, settings)?;
    if last.is_none() && files.is_empty() {
        return Ok(None);
    }
    let name: String = settings.person.chars().filter(|c| !"<>".contains(*c)).collect();
    let mut stream = Vec::new();
    // Never an email address, because the repository may be read by others.
    writeln!(
        stream,
        "commit {NEXT}\ncommitter {name} <notes@thisbe.invalid> {} +0000",
        now()
    )?;
    writeln!(stream, "data 12\nUpdate notes")?;
    let mut parents = last.iter().map(String::as_str).chain(remote);
    parents
        .next()
        .map(|first| writeln!(stream, "from {first}"))
        .transpose()?;
    parents
        .next()
        .map(|second| writeln!(stream, "merge {second}"))
        .transpose()?;
    writeln!(stream, "deleteall")?;
    for (path, content) in &files {
        writeln!(stream, "M 100644 inline {path}\ndata {}", content.len())?;
        stream.extend_from_slice(content.as_bytes());
        stream.push(b'\n');
    }
    let mut import = local(repo);
    import.args(["fast-import", "--quiet", "--force", "--date-format=raw"]);
    run_with_input(import, stream)?;
    let next = commit_at(repo, NEXT)?.context("git did not save the notes")?;
    if let Some(last) = &last
        && remote.is_none()
        && tree_of(repo, last)? == tree_of(repo, &next)?
    {
        return Ok(Some(last.clone()));
    }
    run(local(repo).args(["update-ref", &branch, &next]))?;
    Ok(Some(next))
}

/// What goes into the person's branch: each signed note, and the same text to read on a website.
fn files(store: &Store, settings: &Settings) -> Result<Vec<(String, String)>> {
    // Everyone who can open the repository could read them, so only what was approved for everyone, and
    // nothing about a project that someone connected doesn't get.
    let mut notes = notes::outgoing(store, settings)?;
    let all = |project: &str| {
        let mut people = settings.people.iter();
        people.all(|person| settings.projects.sees(person, project) == Sees::Everything)
    };
    notes.retain(|one| one.approved() && one.note().content.as_ref().is_none_or(|c| all(&c.project)));
    if notes.is_empty() {
        return Ok(Vec::new());
    }
    let mut files = vec![("README.md".to_owned(), readme(&settings.person))];
    if !settings.key_changes.is_empty() {
        files.push((KEYS.into(), serde_json::to_string_pretty(&settings.key_changes)?));
    }
    for note in &notes {
        files.push((
            format!("{}.json", note.id()),
            serde_json::to_string_pretty(note.signed())?,
        ));
        if let Some(content) = &note.note().content {
            let name = format!("{}-{}.md", slug(&content.title, "note"), notes::short(note.id()));
            files.push((name, readable(content)));
        }
    }
    Ok(files)
}

fn readme(person: &str) -> String {
    format!(
        "# Notes by {person}\n\nShared with [Thisbe](https://github.com/nypoet/thisbe).\n\nThe `.md` files are \
         for reading here. Thisbe itself only reads the signed `.json` files, so changing\nanything here has \
         no effect. Removed notes stay in the history.\n"
    )
}

fn readable(content: &Content) -> String {
    let reply = content
        .reply_to
        .as_deref()
        .map(|id| format!(", reply to {}", notes::short(id)));
    let topic = content.topic.as_ref().map(|topic| format!(", topic: {topic}"));
    format!(
        "# {}\n\nProject: {}{}{}\n\n{}\n",
        content.title,
        content.project,
        topic.unwrap_or_default(),
        reply.unwrap_or_default(),
        content.body
    )
}

/// Lowercase letters, digits and single dashes only, so it is safe in a file or branch name.
fn slug(text: &str, otherwise: &str) -> String {
    let words = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty());
    let slug: String = words
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
        .chars()
        .take(40)
        .collect();
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        otherwise.into()
    } else {
        slug.into()
    }
}

fn own_branch(store: &Store, settings: &Settings) -> Result<String> {
    Ok(format!(
        "refs/heads/{}/{}",
        slug(&settings.person, "person"),
        store.machine_key()?.public()
    ))
}

/// Every version of one of the person's own notes, oldest first.
pub fn versions(store: &Store, settings: &Settings, id: &str) -> Result<Vec<Note>> {
    let _lock = store.lock(LOCK)?;
    let repo = open(store)?;
    let file = format!("{id}.json");
    let Some(newest) = commit_at(&repo, &own_branch(store, settings)?)? else {
        return Ok(Vec::new());
    };
    let commits = run(local(&repo).args(["log", "--reverse", "--format=%H", &newest, "--", &file]))?;
    let mut versions: Vec<Note> = Vec::new();
    for commit in String::from_utf8(commits)?.lines() {
        // The file is missing where the note was held back, for example by a private word.
        let Ok(text) = run(local(&repo).args(["cat-file", "blob", &format!("{commit}:{file}")])) else {
            continue;
        };
        let signed: Signed = serde_json::from_slice(&text)?;
        let note = notes::open_mine(store, settings, &signed)?;
        // Changing the password signs a version again.
        if versions.last().is_none_or(|last| last.version != note.version) {
            versions.push(note);
        }
    }
    Ok(versions)
}

/// The history's own repository, which has no working files.
fn open(store: &Store) -> Result<PathBuf> {
    let repo = store.path(FOLDER);
    if !repo.join("HEAD").exists() {
        std::fs::create_dir_all(&repo)?;
        // No template, because the person's own may contain hooks.
        let options = ["init", "--quiet", "--bare", "--template=", "--object-format=sha1"];
        run(local(&repo).args(options))?;
    }
    Ok(repo)
}

fn local(repo: &Path) -> Command {
    let mut git = git(repo);
    git.arg("-c")
        .arg(format!("core.hooksPath={}", repo.join("no-hooks").display()));
    git
}

fn commit_at(repo: &Path, name: &str) -> Result<Option<String>> {
    let output = local(repo)
        .args(["rev-parse", "--verify", "--quiet", name])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(Some(String::from_utf8(output.stdout)?.trim().to_owned())),
        Some(1) => Ok(None),
        _ => bail!("git could not read the history: {}", error_text(&output.stderr)),
    }
}

fn tree_of(repo: &Path, commit: &str) -> Result<Vec<u8>> {
    run(local(repo).args(["rev-parse", "--verify", &format!("{commit}^{{tree}}")]))
}

fn run(git: &mut Command) -> Result<Vec<u8>> {
    let output = git.output().context("could not run git")?;
    ensure!(output.status.success(), "git: {}", error_text(&output.stderr));
    Ok(output.stdout)
}

/// What git said, on one line. Part of it can come from a server, so it may not control the terminal.
fn error_text(error: &[u8]) -> String {
    let text = String::from_utf8_lossy(error);
    let lines = text
        .split(is_hidden)
        .map(str::trim)
        .filter(|line| !line.is_empty());
    lines.collect::<Vec<_>>().join(" ")
}

fn run_with_input(mut git: Command, input: Vec<u8>) -> Result<Vec<u8>> {
    let git = git
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = git.spawn().context("could not run git")?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    // A separate thread, because git may fill its output before it has read everything.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output()?;
    let wrote = writer.join().expect("writer thread does not panic");
    ensure!(output.status.success(), "git: {}", error_text(&output.stderr));
    wrote.context("could not write to git")?;
    Ok(output.stdout)
}

// The optional private repository

/// Accepts the usual ways to name a repository, and nothing that could run a program or hide a password.
pub fn check_address(address: &str) -> Result<()> {
    ensure!(
        !address.chars().any(|c| is_hidden(c) || c.is_whitespace()),
        "that address has spaces in it"
    );
    if let Some((scheme, rest)) = address.split_once("://") {
        ensure!(
            ["https", "ssh", "file"].contains(&scheme),
            "use an https, ssh or file address"
        );
        let server = rest.split('/').next().unwrap_or_default();
        let user = server.rsplit_once('@').map(|(user, _)| user);
        ensure!(
            user.is_none_or(|user| !user.contains(':')),
            "leave the password out of the address"
        );
        ensure!(
            scheme != "https" || user.is_none(),
            "leave the user name or token out of the address"
        );
        let host = server.rsplit_once('@').map_or(server, |(_, host)| host);
        let named = scheme == "file" || !host.is_empty();
        ensure!(
            named && !server.starts_with('-') && !host.starts_with('-'),
            "that is not a repository address"
        );
        return Ok(());
    }
    // The short form, such as git@github.com:sam/notes.git
    static SHORT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\w.][\w.-]*@[\w.][\w.-]*:[^:-][^:]*$").expect("built-in pattern"));
    ensure!(
        SHORT.is_match(address),
        "that is not a repository address, such as git@github.com:sam/notes.git"
    );
    Ok(())
}

/// Refuses a repository that anyone can read, or that is used for something else.
pub async fn check_suitable(store: &Store, address: &str) -> Result<()> {
    check_address(address)?;
    let repo = open(store)?;
    let remote = remote_git(&repo, true)
        .args(["ls-remote", "--", address])
        .output()
        .await?;
    let error = error_text(&remote.stderr);
    ensure!(
        remote.status.success(),
        "git could not open that repository: {error}"
    );
    let names = String::from_utf8(remote.stdout)?;
    let mut names = names.lines().filter_map(|line| line.split('\t').nth(1));
    if let Some(other) = names.find(|name| *name != "HEAD" && !BRANCH.is_match(name)) {
        bail!("that repository already contains something else ({other:?}); use a new, empty one");
    }
    if let Some(public) = web_address(address) {
        let mut anyone = remote_git(&repo, false);
        // No saved sign-in: succeeds only if everyone can read it.
        anyone.args([
            "-c",
            "credential.helper=",
            "-c",
            "http.extraHeader=",
            "ls-remote",
            "--",
            &public,
        ]);
        let answer = tokio::time::timeout(PATIENCE, anyone.output()).await;
        let answer = answer.context("could not find out whether that repository is private")??;
        ensure!(
            !answer.status.success(),
            "that repository is public; use a private one"
        );
    }
    Ok(())
}

/// The https form of an address on a server that could also be open to everyone.
fn web_address(address: &str) -> Option<String> {
    if address.starts_with("https://") {
        return Some(address.to_owned());
    }
    let (server, path) = match address.strip_prefix("ssh://") {
        Some(rest) => rest.split_once('/')?,
        None if address.contains("://") => return None,
        None => address.split_once(':')?,
    };
    let server = server.rsplit_once('@').map_or(server, |(_, server)| server);
    let server = server.split(':').next()?;
    Some(format!("https://{server}/{path}"))
}

/// Git for commands that use the network. Stopped if Thisbe stops.
fn remote_git(repo: &Path, may_ask: bool) -> tokio::process::Command {
    let mut git = local(repo);
    git.args([
        "-c",
        "transfer.fsckObjects=true",
        "-c",
        "protocol.ext.allow=never",
    ]);
    if !may_ask {
        git.env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env("SSH_ASKPASS_REQUIRE", "never");
        let ssh = local(repo).args(["config", "core.sshCommand"]).output();
        if !ssh.is_ok_and(|o| o.status.success()) {
            git.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=20");
        }
    }
    let mut git = tokio::process::Command::from(git);
    git.kill_on_drop(true);
    git
}

async fn run_remote(repo: &Path, arguments: &[&str]) -> Result<String> {
    let mut git = remote_git(repo, false);
    let output = tokio::time::timeout(PATIENCE, git.args(arguments).output()).await;
    let output = output.context("the notes repository took too long to answer")??;
    ensure!(output.status.success(), "git: {}", error_text(&output.stderr));
    Ok(String::from_utf8(output.stdout)?)
}

/// What was already read from each machine's branch, and with which approval key.
pub type AlreadyRead = HashMap<EndpointId, (String, String)>;

/// Sends the person's notes to their repository and reads everyone else's from it.
pub async fn sync(store: &Store, already_read: &mut AlreadyRead) -> Result<()> {
    let settings = store.settings()?;
    let Some(address) = settings.notes_repo.clone() else {
        return Ok(());
    };
    check_address(&address)?;
    let (repo, own) = in_background(store, {
        let settings = settings.clone();
        move |store| Ok((open(store)?, record(store, &settings)?))
    })
    .await?;

    let list = run_remote(&repo, &["ls-remote", "--heads", "--", &address]).await?;
    let branches: Vec<_> = list
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(commit, name)| COMMIT.is_match(commit) && BRANCH.is_match(name))
        .collect();

    let own_name = own_branch(store, &settings)?;
    if let Some(mut own) = own {
        let theirs = branches
            .iter()
            .find(|(_, name)| *name == own_name)
            .map(|(commit, _)| *commit);
        if let Some(theirs) = theirs.filter(|theirs| *theirs != own) {
            own = join_histories(store, &settings, &repo, &address, &own_name, own, theirs).await?;
        }
        if theirs != Some(own.as_str()) {
            ensure!(
                store.settings()?.notes_repo.as_ref() == Some(&address),
                "the repository was changed"
            );
            let what = format!("{own}:{own_name}");
            run_remote(&repo, &["push", "--quiet", "--no-verify", "--", &address, &what]).await?;
        }
    }

    let mut problems = Vec::new();
    for person in settings.people.iter() {
        let machine = person.machine.to_string();
        for (commit, name) in &branches {
            if BRANCH.captures(name).is_none_or(|c| c[1] != machine) {
                continue;
            }
            let read = (commit.to_string(), person.approval_key.clone());
            if already_read.get(&person.machine) == Some(&read) {
                continue;
            }
            let into = format!("refs/received/{machine}");
            fetch(&repo, &address, name, &into, true).await?;
            let person = person.clone();
            let refused = in_background(store, {
                let (repo, person) = (repo.clone(), person.clone());
                move |store| take_in(store, &repo, &into, &person)
            })
            .await?;
            if refused > 0 {
                problems.push(format!("{refused} files from {} were refused", person.name));
            }
            already_read.insert(person.machine, read);
        }
    }
    ensure!(problems.is_empty(), "{}", problems.join("; "));
    Ok(())
}

/// The branch in the repository can be ahead if this machine's own history was lost. Nothing is
/// overwritten: both histories are kept.
async fn join_histories(
    store: &Store,
    settings: &Settings,
    repo: &Path,
    address: &str,
    branch: &str,
    own: String,
    theirs: &str,
) -> Result<String> {
    let known = local(repo)
        .args(["merge-base", "--is-ancestor", theirs, &own])
        .output()?;
    if known.status.success() {
        return Ok(own);
    }
    fetch(repo, address, branch, REMOTE_OWN, false).await?;
    let (repo, settings) = (repo.to_owned(), settings.clone());
    in_background(store, move |store| {
        let _lock = store.lock(LOCK)?;
        let theirs = commit_at(&repo, REMOTE_OWN)?.context("git did not fetch the notes")?;
        record_onto(store, &settings, &repo, Some(&theirs))?.context("there are no notes")
    })
    .await
}

async fn fetch(repo: &Path, address: &str, branch: &str, into: &str, newest_only: bool) -> Result<()> {
    let what = format!("+{branch}:{into}");
    let mut arguments = vec!["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"];
    if newest_only {
        arguments.push("--depth=1");
    }
    arguments.extend(["--", address, &what]);
    run_remote(repo, &arguments).await.map(drop)
}

/// Reads another person's branch. Returns how many files were refused.
fn take_in(store: &Store, repo: &Path, commit: &str, person: &Person) -> Result<usize> {
    let list = run(local(repo).args(["ls-tree", "-z", "-l", commit]))?;
    let mut wanted = Vec::new();
    for line in String::from_utf8_lossy(&list).split('\0') {
        let Some((about, name)) = line.split_once('\t') else {
            continue;
        };
        let mut about = about.split_whitespace();
        let (mode, kind, object, size) = (about.next(), about.next(), about.next(), about.next());
        let small = size
            .and_then(|s| s.parse().ok())
            .is_some_and(|size: u64| size <= MAX_FILE_BYTES);
        let ours = name == KEYS
            || name
                .strip_suffix(".json")
                .is_some_and(|id| notes::full_id(id).is_ok());
        if let (Some("100644"), Some("blob"), Some(object), true, true) = (mode, kind, object, small, ours) {
            wanted.push((name != KEYS, object.to_owned()));
        }
    }
    ensure!(
        wanted.len() <= MAX_FILES,
        "{} has too many notes in the repository",
        person.name
    );
    // The key changes come first, because the notes are signed with the newest key.
    wanted.sort();
    let mut refused = 0;
    for (is_note, object) in wanted {
        let text = run(local(repo).args(["cat-file", "blob", &object]))?;
        let message = if is_note {
            serde_json::from_slice(&text).map(Message::Note)
        } else {
            serde_json::from_slice(&text).map(Message::KeyChanges)
        };
        let result = message
            .map_err(Into::into)
            .and_then(|message| notes::receive(store, person, message));
        refused += usize::from(result.is_err());
    }
    Ok(refused)
}

async fn in_background<T: Send + 'static>(
    store: &Store,
    work: impl FnOnce(&Store) -> Result<T> + Send + 'static,
) -> Result<T> {
    let store = store.clone();
    tokio::task::spawn_blocking(move || work(&store)).await?
}
