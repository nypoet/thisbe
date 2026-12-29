//! The web page, for the person at this computer only.
//!
//! It is off until the person turns it on, and listens on this computer only. Another website open in
//! the same browser can't use it: every request for data needs a key that only the sign-in link has, and
//! requests made under another name or from another page are refused. An agent on this computer could read
//! the key, so everything that needs approval still needs the password, a passkey, or a tab
//! that the person unlocked.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::future::IntoFuture;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use iroh::{EndpointId, RelayUrl};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

use crate::approval::{Approver, Owner, to_hex};
use crate::computers;
use crate::connect::Known;
use crate::mcp;
use crate::models::{self, Lend, direct};
use crate::network::Network;
use crate::notes::{self, Draft, NewDraft};
use crate::pairing::Invite;
use crate::projects::{ANY, PRIVATE, Sees};
use crate::settings::Settings;
use crate::status::{Outcome, prepare};
use crate::store::{Store, now};
use crate::tasks::{self, Accept, Alone, Level, NewTask, Progress, Reason, Rule};
use crate::workers::Worker;
use crate::{daemon, inbox, links, passkeys, repo, runner, sessions, version, workers};

mod meeting;
use meeting::{Free, Meeting};

const FILE: &str = "web.json";
const SUGGESTION: &str = "suggestion.json";
const PORT: u16 = 8479;
const MAX_REQUEST: usize = 128 * 1024;
const UNLOCK_TIME: Duration = Duration::from_secs(15 * 60);
const LOOK_AGAIN: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    pub port: u16,
    key: String,
}

impl Access {
    /// By name and not by number, because browsers only allow passkeys for names.
    /// The key is after the `#`, which browsers never send anywhere.
    pub fn link(&self) -> String {
        format!("http://localhost:{}/#{}", self.port, self.key)
    }
}

pub fn access(store: &Store) -> Result<Option<Access>> {
    store.read(Path::new(FILE))
}

/// Turns the page on, or changes its port. The sign-in link stays the same.
pub fn turn_on(store: &Store, port: Option<u16>) -> Result<Access> {
    let old = access(store)?;
    let key = match &old {
        Some(old) => old.key.clone(),
        None => random()?,
    };
    let port = port.or(old.as_ref().map(|old| old.port)).unwrap_or(PORT);
    let new = Access { port, key };
    if old.as_ref() != Some(&new) {
        store.write(Path::new(FILE), &new)?;
    }
    Ok(new)
}

fn random() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).context("could not get random data from the system")?;
    Ok(to_hex(&bytes))
}

/// Turns the page off. The sign-in link stops working for good.
pub fn turn_off(store: &Store) -> Result<()> {
    match std::fs::remove_file(store.path(FILE)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Serves the page whenever it is turned on. Problems here never stop sharing.
pub(crate) async fn serve(store: Store, network: Network) {
    let mut last_problem = String::new();
    loop {
        if let Ok(Some(access)) = access(&store) {
            let changed = async {
                while self::access(&store).is_ok_and(|now| now.as_ref() == Some(&access)) {
                    tokio::time::sleep(LOOK_AGAIN).await;
                }
            };
            let result = tokio::select! {
                result = listen(store.clone(), network.clone(), access.clone()) => result,
                () = changed => Ok(()),
            };
            let problem = result.err().map(|error| format!("{error:#}")).unwrap_or_default();
            if !problem.is_empty() && problem != last_problem {
                eprintln!("The web page is not available: {problem}");
            }
            last_problem = problem;
        }
        tokio::time::sleep(LOOK_AGAIN).await;
    }
}

async fn listen(store: Store, network: Network, access: Access) -> Result<()> {
    let problem = || format!("could not use port {}", access.port);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, access.port)).await;
    let listener = listener.with_context(problem)?;
    // "localhost" can mean this address too. If it were left free, another program could answer there.
    let second = match TcpListener::bind((Ipv6Addr::LOCALHOST, access.port)).await {
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            return Err(error).with_context(problem);
        }
        // Not every computer has IPv6.
        second => second.ok(),
    };
    let page = Arc::new(Page {
        store,
        network,
        access,
        one_password_at_a_time: Semaphore::new(1),
        unlocked: Mutex::default(),
        meeting: Mutex::default(),
    });
    let first = axum::serve(listener, router(page.clone())).into_future();
    match second {
        Some(second) => {
            tokio::try_join!(first, axum::serve(second, router(page)).into_future())?;
        }
        None => first.await?,
    }
    Ok(())
}

struct Page {
    store: Store,
    network: Network,
    access: Access,
    one_password_at_a_time: Semaphore,
    unlocked: Mutex<Vec<Unlocked>>,
    meeting: Mutex<Option<Meeting>>,
}

/// A tab in which the person typed the password a short time ago. The tab holds the token in memory
/// only, so an agent that can read files doesn't get it.
struct Unlocked {
    token: [u8; 32],
    since: Instant,
    /// Also by the clock, because `Instant` may stand still while the computer sleeps.
    until: u64,
    owner: Owner,
    approver: Arc<Approver>,
}

impl Page {
    /// The tabs that are still unlocked. Forgets the keys of the others.
    fn unlocked(&self) -> MutexGuard<'_, Vec<Unlocked>> {
        let mut all = self.unlocked.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|one| one.since.elapsed() < UNLOCK_TIME && now() < one.until);
        all
    }

    fn meeting(&self) -> MutexGuard<'_, Option<Meeting>> {
        self.meeting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

type Shared = State<Arc<Page>>;

fn router(page: Arc<Page>) -> Router {
    let file = |kind: &'static str, content: &'static str| {
        get(move || async move { ([(header::CONTENT_TYPE, kind)], content) })
    };
    Router::new()
        .route(
            "/",
            file("text/html; charset=utf-8", include_str!("../web/index.html")),
        )
        .route(
            "/app.js",
            file("text/javascript; charset=utf-8", include_str!("../web/app.js")),
        )
        .route(
            "/style.css",
            file("text/css; charset=utf-8", include_str!("../web/style.css")),
        )
        .route(
            "/logo.svg",
            file("image/svg+xml", include_str!("../assets/logo.svg")),
        )
        .route("/api/state", get(state))
        .route("/api/do/{action}", post(act))
        .layer(DefaultBodyLimit::max(MAX_REQUEST))
        .layer(middleware::from_fn_with_state(page.clone(), guard))
        .with_state(page)
}

/// Checks every request before anything else happens, and limits what the page itself may do.
async fn guard(State(page): Shared, request: Request, next: Next) -> Response {
    let mut response = match check(&page.access, request.uri().path(), request.headers()) {
        Ok(()) => next.run(request).await,
        Err(refusal) => refusal.into_response(),
    };
    let headers = response.headers_mut();
    for (name, value) in [
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (
            header::HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
        (header::CACHE_CONTROL, "no-store"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    response
}

fn check(access: &Access, path: &str, headers: &HeaderMap) -> Result<(), (StatusCode, &'static str)> {
    let text = |name| {
        headers
            .get(name)
            .map(|value: &HeaderValue| value.to_str().unwrap_or("?"))
    };
    // Another website can point its own name at this computer, but the browser still sends that name.
    let host = text(header::HOST).unwrap_or_default();
    let ours = [
        format!("127.0.0.1:{}", access.port),
        format!("localhost:{}", access.port),
    ];
    if !ours.iter().any(|name| name == host) {
        return Err((
            StatusCode::FORBIDDEN,
            "Open this page at the address that `thisbe web` shows.",
        ));
    }
    if text(header::ORIGIN).is_some_and(|origin| origin != format!("http://{host}")) {
        return Err((StatusCode::FORBIDDEN, "Requests from other pages are refused."));
    }
    if path.starts_with("/api/") {
        let key = text(header::AUTHORIZATION).and_then(|value| value.strip_prefix("Bearer "));
        // Comparing hashes takes the same time however much of the key is right.
        if key.is_none_or(|key| Sha256::digest(key) != Sha256::digest(&access.key)) {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Sign in with the link from `thisbe web`.",
            ));
        }
    }
    Ok(())
}

fn answer(result: Result<Value>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("{error:#}"), "locked": error.is::<Locked>()})),
        )
            .into_response(),
    }
}

async fn state(State(page): Shared) -> Response {
    let result = tokio::task::spawn_blocking(move || everything(&page.store)).await;
    answer(result.map_err(Into::into).flatten())
}

/// What the page shows. Text from other people was checked when it arrived, and the page only ever
/// inserts it as plain text.
fn everything(store: &Store) -> Result<Value> {
    if !store.is_set_up() {
        return Ok(json!({"new": true, "now": now(), "version": version::text()}));
    }
    let settings = store.settings()?;
    let mut people = Vec::new();
    let mut theirs = Vec::new();
    for person in settings.people.iter() {
        let latest = inbox::latest_here(store, &settings, person)?;
        theirs.extend(links::all_of(&settings, person, &latest.projects));
        people.push(json!({
            "name": person.name,
            "mine": person.mine,
            "password": person.mine.then(|| computers::password_of(store, &settings, person)).transpose()?,
            "via": person.via.and_then(|via| settings.people.with_machine(&via)).map(|via| &via.name),
            "machine": person.machine.fmt_short().to_string(),
            "last_seen": latest.last_seen,
            "online": now().saturating_sub(latest.last_seen) < inbox::OFFLINE_SECONDS,
            "version": latest.version.as_ref().map(ToString::to_string),
            "older": match latest.compared_to_mine() {
                Some(Ordering::Greater) => Some("you"),
                Some(Ordering::Less) => Some("them"),
                _ => None,
            },
            "sessions": latest.sessions,
        }));
    }
    let suggested = computers::suggestions(store, &settings)?.into_iter().map(|one| {
        json!({"id": one.person.machine, "name": one.person.name, "mine": one.person.mine,
            "via": one.via.name, "via_mine": one.via.mine})
    });
    let suggested: Vec<_> = suggested.collect();
    let mut mine = Vec::new();
    for report in sessions::reports(store)? {
        match prepare(&settings, &report) {
            Ok(Outcome::Ready { status, .. }) => mine.push(serde_json::to_value(status)?),
            Ok(Outcome::NotShared) => {}
            Ok(Outcome::Blocked(fields)) => {
                let reasons: Vec<_> = fields.iter().map(ToString::to_string).collect();
                mine.push(json!({"agent": report.agent, "blocked": reasons}));
            }
            Err(error) => mine.push(json!({"agent": report.agent, "blocked": [format!("{error:#}")]})),
        }
    }
    let drafts = notes::drafts(store)?.into_iter().map(|(id, draft)| {
        json!({"seal": seal(&id, &draft), "blocked": draft.content.blocked(&settings), "id": id, "draft": draft})
    });
    let all = notes::all(store, &settings)?;
    let notes = all.notes.into_iter().map(|note| {
        let blocked = if note.author.is_none() {
            note.content.blocked(&settings)
        } else {
            Vec::new()
        };
        json!({
            "id": note.id, "author": note.author, "written_at": note.written_at, "version": note.version,
            "content": note.content, "approved": note.approved, "hidden": note.hidden, "blocked": blocked,
            "topic": note.topic, "closed_by": note.closed_by,
            "reopened": note.reopened,
        })
    });
    let projects = settings.projects.iter().map(
        |p| json!({"name": p.name, "folder": p.root.display().to_string(), "missing": !p.root.is_dir(),
            "merge": p.merge, "later": p.others,
            "sees": settings.people.iter().map(|one| (one.name.clone(), p.sees(one))).collect::<HashMap<_, _>>()}),
    );
    Ok(json!({
        "now": now(),
        "person": settings.person,
        "version": version::text(),
        "people": people,
        "computer": settings.computer,
        "suggested": suggested,
        "mine": mine,
        "drafts": drafts.collect::<Vec<_>>(),
        "notes": notes.collect::<Vec<_>>(),
        "refused_notes": all.refused,
        "projects": projects.collect::<Vec<_>>(),
        "theirs": theirs,
        "passkeys": passkeys::all(store)?.iter().map(|p| {
            json!({"id": p.id, "name": p.name, "added_at": p.added_at})
        }).collect::<Vec<_>>(),
        "tasks": all_tasks(store, &settings)?,
        "models": shared_models(store, &settings)?,
        "agents": agents(),
        "mcp_command": std::env::current_exe().ok().map(|program| format!("{} mcp", program.display())),
        "suggestion": suggestion(store, &settings),
        "relay": settings.relay.as_ref().map(ToString::to_string),
        "words": settings.private_words.iter().collect::<Vec<_>>(),
        "hooks": sessions::hook_health(store)?,
        "notes_repo": settings.notes_repo,
        "last_sync": repo::last_sync(store)?,
    }))
}

/// The agents that are used here, and whether Thisbe was added to them.
fn agents() -> Vec<Value> {
    let looked = Known::ALL
        .into_iter()
        .filter_map(|agent| Some((agent, agent.look().ok()?)));
    looked
        .filter(|(_, (used, _))| *used)
        .map(|(agent, (_, added))| json!({"id": agent.id(), "name": agent.name(), "added": added}))
        .collect()
}

fn suggestion(store: &Store, settings: &Settings) -> Option<String> {
    let folder: PathBuf = store.read(Path::new(SUGGESTION)).ok()??;
    let new = folder.is_dir() && settings.projects.containing(&folder).is_none();
    new.then(|| folder.display().to_string())
}

fn all_tasks(store: &Store, settings: &Settings) -> Result<Value> {
    let name = |machine: EndpointId| settings.people.with_machine(&machine).map(|p| p.name.as_str());
    let sent = tasks::all_sent(store)?.into_iter().map(|one| {
        json!({
            "id": one.task.id, "seal": one.seal(), "to": name(one.task.to), "agent": one.agent,
            "project": settings.projects.now(&one.task.project), "title": one.task.title, "body": one.task.body,
            "at": one.task.written_at.min(now()), "sent": one.send, "alone": one.approval.is_none(),
            "progress": one.progress, "report": one.report, "withdrawn": one.withdrawn, "waits_for": one.waits_for,
        })
    });
    let elsewhere = tasks::elsewhere(store, settings)?.into_iter().map(|(computer, one)| {
        json!({
            "on": computer, "id": one.id, "from": (!one.sent).then_some(&one.person), "to": one.sent.then_some(&one.person),
            "agent": one.agent, "project": one.project, "title": one.title, "body": one.body, "at": one.at.min(now()),
            "sent": !one.draft, "approved": one.approved, "progress": one.progress, "report": one.report,
            "withdrawn": one.withdrawn, "waits_for": one.waits_for,
        })
    });
    let not_taken = Progress::Ended {
        reason: Reason::NotTaken,
    };
    let received = tasks::all_received(store)?;
    let waits: Vec<_> = received
        .iter()
        .map(|one| tasks::waits_for(settings, &received, one))
        .collect();
    let received = received.into_iter().zip(waits);
    let received = received
        .filter(|(one, _)| one.progress != not_taken)
        .filter_map(|(one, waits_for)| {
            let person = settings.people.with_machine(&one.from)?;
            Some(json!({
                "id": one.task.id, "seal": one.seal(), "from": person.name, "agent": one.agent,
                "project": settings.projects.now(one.project()), "title": one.task.title, "body": one.task.body,
                "at": one.received_at, "approved": tasks::is_approved(store, person, &one), "waits_for": waits_for,
                "progress": one.progress, "in_advance": one.in_advance, "in_session": one.in_session, "stopping": one.stop,
                "report": one.report, "report_shared": one.report_shared(),
                "report_blocked": one.report.is_some().then(|| runner::report_blocked(settings, &one)),
                "branch": one.branch, "files": one.files, "problem": one.problem,
            }))
        });
    let rules = settings.tasks.rules.iter().map(|rule| {
        json!({"machine": rule.machine, "person": name(rule.machine), "project": rule.project,
            "share": rule.share, "accept": rule.accept, "send_per_day": rule.send_per_day})
    });
    let background = settings.tasks.background.as_ref().map(|worker| {
        json!({"id": worker.known.as_deref().unwrap_or("other"), "name": worker.name(),
            "command": worker.command.join(" "), "limited": worker.can_be_limited(), "key": worker.key,
            "for_others": worker.may(Level::Edit, false)})
    });
    let workers = workers::found().into_iter();
    let workers = workers.map(|one| json!({"id": one.id, "name": one.name, "for_others": one.for_others}));
    Ok(json!({
        "on": settings.tasks.take,
        "background": background,
        "workers": workers.collect::<Vec<_>>(),
        "alone": settings.tasks.alone.iter().filter(|_| settings.tasks.take).collect::<Vec<_>>(),
        "idle_hours": tasks::IDLE_HOURS,
        "agents": mcp::known_agents(store)?,
        "send_per_day": tasks::FREE_TASKS_PER_DAY,
        "accept_per_day": tasks::STARTS_PER_DAY,
        "minutes": if settings.tasks.minutes > 0 { settings.tasks.minutes } else { runner::DEFAULT_MINUTES },
        "sent": sent.collect::<Vec<_>>(),
        "received": received.collect::<Vec<_>>(),
        "elsewhere": elsewhere.collect::<Vec<_>>(),
        "rules": rules.collect::<Vec<_>>(),
    }))
}

const ONLY_OWN: &str = "only your own computers can use models for all projects";

/// Which models people may use of each other, and how often they did today.
fn shared_models(store: &Store, settings: &Settings) -> Result<Value> {
    let name = |machine: EndpointId| settings.people.with_machine(&machine).map(|p| p.name.as_str());
    let used = models::used_today(store)?;
    let today = |lent: bool, machine: EndpointId, project: &str| -> usize {
        let same = used
            .iter()
            .filter(|one| one.lent == lent && one.machine == machine)
            // Here it is counted for each project, and there for the permission that was used.
            .filter(|one| one.project == project || (!lent && project == ANY));
        same.map(|one| one.requests).sum()
    };
    let lend = settings.models.lend.iter().map(|one| {
        json!({"person": name(one.machine), "project": one.project, "models": one.models, "per_day": one.per_day,
            "hours": one.hours, "today": today(true, one.machine, &one.project)})
    });
    let borrow = settings.models.borrow.iter().map(|one| {
        json!({"person": name(one.machine), "project": one.project, "auto": one.auto,
            "today": today(false, one.machine, &one.project)})
    });
    let mut offers = Vec::new();
    for person in settings.people.iter() {
        let latest = inbox::latest_here(store, settings, person)?;
        let online = now().saturating_sub(latest.last_seen) < inbox::OFFLINE_SECONDS;
        for offer in latest.models {
            // Nothing can be allowed for another project of theirs that isn't shared here.
            let shared = settings.projects.sees(person, &offer.project) != Sees::Nothing;
            if shared || offer.project == PRIVATE || (offer.project == ANY && person.mine) {
                offers.push(
                    json!({"person": person.name, "project": offer.project, "model": offer.model,
                    "state": offer.state, "online": online}),
                );
            }
        }
    }
    let private = settings.models.private.iter().map(|project| {
        json!({"name": project.name, "folder": project.root, "missing": !project.root.join(".git").exists()})
    });
    Ok(json!({
        "paused": models::is_paused(store),
        "private": private.collect::<Vec<_>>(),
        "per_day": models::REQUESTS_PER_DAY,
        "lend": lend.collect::<Vec<_>>(),
        "borrow": borrow.collect::<Vec<_>>(),
        "offers": offers,
    }))
}

/// Identifies exactly what the person was shown, so nothing else can be approved.
fn seal(id: &str, draft: &Draft) -> String {
    let text = serde_json::to_vec(&(id, draft)).expect("a draft is plain data");
    to_hex(&Sha256::digest(text))
}

#[derive(Deserialize)]
struct Input {
    password: Option<Zeroizing<String>>,
    /// Instead of the password: the token of an unlocked tab.
    unlocked: Option<Zeroizing<String>>,
    /// Instead of the password: the secret of the passkey with this id.
    passkey: Option<String>,
    secret: Option<Zeroizing<String>>,
    new_password: Option<Zeroizing<String>>,
    /// The API key for the background agent.
    key: Option<Zeroizing<String>>,
    /// The other person's name.
    #[serde(default)]
    person: String,
    level: Option<Level>,
    #[serde(default)]
    on: bool,
    #[serde(default)]
    minutes: u64,
    #[serde(default)]
    idle_hours: u64,
    /// The agent that looks for work itself, or any.
    #[serde(default)]
    lead: String,
    /// What to call this computer, when connecting one of the person's own.
    #[serde(default)]
    computer: String,
    /// Projects to share freely with the person who is being connected, or the computers to connect.
    #[serde(default)]
    free: Vec<String>,
    #[serde(default)]
    share: bool,
    #[serde(default)]
    accept: bool,
    #[serde(default)]
    accept_per_day: Option<usize>,
    #[serde(default)]
    send_per_day: Option<usize>,
    /// Private projects that use someone's models already, to use another person's too.
    #[serde(default)]
    projects: BTreeSet<String>,
    #[serde(default)]
    models: BTreeSet<String>,
    #[serde(default)]
    per_day: Option<usize>,
    /// The first and last hour, if not the whole day.
    #[serde(default)]
    hours: Option<(u8, u8)>,
    #[serde(default)]
    ticket: String,
    #[serde(default)]
    same: bool,
    /// What each person gets of a project.
    #[serde(default)]
    sees: HashMap<String, Sees>,
    /// Whether agents here may merge what others did for them.
    #[serde(default)]
    merge: bool,
    #[serde(default)]
    id: String,
    #[serde(default)]
    seal: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    folder: PathBuf,
    #[serde(default)]
    title: String,
    #[serde(default)]
    text: String,
    reply_to: Option<String>,
    replaces: Option<String>,
    topic: Option<String>,
    /// The notes that a summary closes.
    #[serde(default)]
    closes: Vec<String>,
}

async fn act(State(page): Shared, UrlPath(action): UrlPath<String>, Json(input): Json<Input>) -> Response {
    // Checking a password takes a lot of memory and must not be tried many times at once.
    let asked = input.password.is_some();
    let _permit = match asked {
        true => page.one_password_at_a_time.acquire().await.ok(),
        false => None,
    };
    let task = page.clone();
    let result = tokio::task::spawn_blocking(move || perform(&task, &action, input)).await;
    let result = result.map_err(Into::into).flatten();
    if asked && result.is_err() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    answer(result)
}

/// Tells the page to ask for the password again.
#[derive(Debug)]
struct Locked;

impl std::fmt::Display for Locked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this tab is locked again; approve it once more")
    }
}

impl std::error::Error for Locked {}

/// Runs where waiting is allowed.
fn perform(page: &Arc<Page>, action: &str, input: Input) -> Result<Value> {
    let store = &page.store;
    let with_password = || -> Result<(Owner, Arc<Approver>)> {
        let password = input.password.as_ref();
        let (owner, approver) = store.unlock(password.context("the approval password is missing")?)?;
        Ok((owner, Arc::new(approver)))
    };
    let unlock = || -> Result<(Owner, Arc<Approver>)> {
        if let (Some(id), Some(secret)) = (&input.passkey, &input.secret) {
            let owner = store.owner()?;
            let approver = passkeys::unlock(store, &owner, id, secret)?;
            return Ok((owner, Arc::new(approver)));
        }
        let Some(token) = &input.unlocked else {
            return with_password();
        };
        let (token, owner) = (hash(token), store.owner()?);
        let all = page.unlocked();
        let found = all
            .iter()
            .find(|one| one.token == token && one.owner.public_key() == owner.public_key());
        Ok((owner, found.ok_or(Locked)?.approver.clone()))
    };
    let change = |edit: &dyn Fn(&mut Settings) -> Result<()>| -> Result<()> {
        // Mistakes are reported before the slower check of the password.
        edit(&mut store.settings()?)?;
        let (owner, approver) = unlock()?;
        store.change(&owner, &approver, edit)
    };
    let own_note = || -> Result<String> {
        let all = notes::all(store, &store.settings()?)?;
        let note = all.find(&input.id)?;
        ensure!(note.author.is_none(), "only the author can do that");
        Ok(note.id.clone())
    };
    match action {
        "draft" => {
            let settings = store.settings()?;
            let project = settings.projects.iter().find(|p| p.name == input.name);
            let new = NewDraft {
                agent: "you",
                title: &input.title,
                body: &input.text,
                reply_to: input.reply_to.as_deref(),
                replaces: input.replaces.as_deref(),
                topic: input.topic.as_deref(),
                closes: &input.closes.iter().map(String::as_str).collect::<Vec<_>>(),
            };
            let id = notes::draft(store, &project.context("choose a shared project")?.root, new)?;
            return Ok(json!({"id": id}));
        }
        "unlock" => {
            let (owner, approver) = with_password()?;
            return keep_unlocked(page, owner, approver);
        }
        "set-up" => {
            let password = input.new_password.as_ref().context("the password is missing")?;
            store.set_up(&input.name, password)?;
            // They just typed it, and the next steps need it too.
            let owner = store.owner()?;
            let approver = Arc::new(owner.unlock(password)?);
            return keep_unlocked(page, owner, approver);
        }
        // Another computer of theirs already knows the person, so this one is set up like it.
        "set-up-like" => {
            ensure!(!store.is_set_up(), "Thisbe is already set up here");
            let invite = Invite::parse(&input.text)?;
            ensure!(
                invite.is_own(),
                "this invite is from someone else; make one on your other computer with Add a computer"
            );
            let computer = computers::clean_name(&input.computer)?;
            let ticket = random()?;
            let (store, network) = (store.clone(), page.network.clone());
            *page.meeting() = Some(Meeting::start_new(store, network, invite, computer, &ticket));
            return Ok(json!({"ticket": ticket}));
        }
        "use-password" => {
            let theirs = input.new_password.as_ref();
            let theirs = theirs.context("the password of your other computer is missing")?;
            let (owner, approver) = unlock()?;
            store.use_password_of(&owner, &approver, &input.person, theirs)?;
            page.unlocked().clear();
        }
        "connect-agent" => {
            let agent = Known::ALL.into_iter().find(|agent| agent.id() == input.id);
            let program = std::env::current_exe()?;
            let program = program.to_str().context("the path to thisbe is not valid text")?;
            let changes = agent.context("choose an agent")?.install(program)?;
            return Ok(json!({"changes": changes}));
        }
        "lock" => {
            let token = input.unlocked.as_ref().map(|token| hash(token));
            page.unlocked().retain(|one| Some(one.token) != token);
        }
        // Always with the password, so that a borrowed unlocked tab can't leave a way in.
        "add-passkey" => {
            let (_, approver) = with_password()?;
            let secret = input.secret.as_ref().context("the passkey gave no secret")?;
            passkeys::add(store, &approver, &input.id, &input.name, secret)?;
        }
        "remove-passkey" => {
            unlock()?;
            passkeys::remove(store, &input.id)?;
        }
        "change-password" => {
            let old = input
                .password
                .as_ref()
                .context("the current password is missing")?;
            let new = input
                .new_password
                .as_ref()
                .context("the new password is missing")?;
            store.change_password(old, new)?;
            page.unlocked().clear();
        }
        "set-relay" => {
            let relay = match input.name.trim() {
                "" => None,
                url => Some(url.parse::<RelayUrl>().context("that is not a relay address")?),
            };
            change(&|s| {
                s.relay.clone_from(&relay);
                Ok(())
            })?;
        }
        "set-repo" => {
            let address = Some(input.name.trim()).filter(|address| !address.is_empty());
            let (owner, approver) = unlock()?;
            if let Some(address) = address {
                Handle::current().block_on(repo::check_suitable(store, address))?;
            }
            store.change(&owner, &approver, |s| {
                s.notes_repo = address.map(Into::into);
                Ok(())
            })?;
        }
        "meet" => {
            let invite = match input.text.trim() {
                "" => None,
                code => Some(Invite::parse(code)?),
            };
            let computer = match input.computer.trim() {
                "" => None,
                name => Some(computers::clean_name(name)?),
            };
            if let Some(invite) = &invite {
                ensure!(
                    computer.is_some() || !invite.is_own(),
                    "this invite is for your own computers; use it under Your computers"
                );
                ensure!(
                    invite.is_own() || computer.is_none(),
                    "this invite is from someone else; use it under People"
                );
            }
            let (owner, approver) = unlock()?;
            let ticket = random()?;
            ensure!(
                !input.accept || !input.free.is_empty(),
                "choose a project to share freely first"
            );
            let free = Free {
                projects: input.free,
                accept: input.accept,
            };
            let (store, network) = (store.clone(), page.network.clone());
            let new = Meeting::start(store, network, invite, owner, approver, &ticket, free, computer)?;
            *page.meeting() = Some(new);
            return Ok(json!({"ticket": ticket}));
        }
        "meeting" | "meeting-answer" | "meeting-password" | "meeting-end" => {
            let mut meeting = page.meeting();
            let current = meeting.as_ref().context("nobody is being connected")?;
            current.check(&input.ticket)?;
            match action {
                "meeting" => return current.stage(),
                "meeting-answer" => current.answer(input.same)?,
                "meeting-password" => {
                    let password = input.new_password.context("the password is missing")?;
                    current.password(password)?;
                }
                _ => *meeting = None,
            }
        }
        "draft-task" => {
            let settings = store.settings()?;
            let project = settings.projects.iter().find(|p| p.name == input.name);
            let new = NewTask {
                agent: "you",
                to: &input.person,
                title: &input.title,
                body: &input.text,
            };
            let folder = &project.context("choose a shared project")?.root;
            let (id, _) = tasks::draft(store, folder, new, false)?;
            return Ok(json!({"id": id}));
        }
        "approve-task" => {
            let (_, approver) = unlock()?;
            tasks::approve(store, &approver, &input.id, &input.seal)?;
        }
        "send-task" => tasks::send_freely(store, &input.id, &input.seal)?,
        "withdraw-task" => tasks::withdraw(store, &input.id, false)?,
        "forget-task" => tasks::forget(store, &input.id)?,
        "accept-task" => {
            let settings = store.settings()?;
            let level = input.level.context("choose what your agent may do")?;
            let one = tasks::all_received(store)?.into_iter();
            let one = one.into_iter().find(|one| one.task.id == input.id);
            let from = one.context("that task is gone")?.from;
            ensure!(
                match level {
                    Level::Session => settings.tasks.take,
                    Level::Edit | Level::Full => settings.may_run(level, &from),
                },
                "your settings don't allow that"
            );
            let (_, approver) = unlock()?;
            tasks::accept(store, &approver, &input.id, &input.seal, level)?;
        }
        "end-task" => tasks::end(store, &input.id)?,
        "approve-report" => {
            let (_, approver) = unlock()?;
            tasks::approve_report(store, &approver, &input.id, &input.seal)?;
        }
        "task-diff" => {
            let all = tasks::all_received(store)?;
            let one = all.iter().find(|one| one.task.id == input.id);
            let diff = runner::diff(&store.settings()?, one.context("that task is gone")?)?;
            return Ok(json!({"diff": diff}));
        }
        "set-tasks" => change(&|s| {
            s.tasks.take = input.on;
            Ok(())
        })?,
        "set-alone" => change(&|s| {
            if !input.on {
                s.tasks.stop_alone(&input.name);
                return Ok(());
            }
            s.work_alone(Alone {
                project: input.name.clone(),
                idle_hours: input.idle_hours,
                lead: Some(input.lead.clone()).filter(|lead| !lead.is_empty()),
            })
        })?,
        "set-background" => {
            // No key is kept before the password was checked.
            let (owner, approver) = unlock()?;
            let worker = match input.id.as_str() {
                "" => None,
                "other" => Some(Worker::other(&input.name)?),
                known => Some(match input.key.as_deref().map(|key| key.trim()) {
                    None | Some("") => Worker::known(known)?.with_kept_key(store)?,
                    Some(key) => Worker::known(known)?.with_key(store, key)?,
                }),
            };
            if worker.as_ref().is_none_or(|worker| !worker.key) {
                workers::forget_key(store)?;
            }
            store.change(&owner, &approver, |s| match &worker {
                Some(worker) => s.tasks.work_in_background(worker.clone(), input.minutes),
                None => {
                    s.tasks.background = None;
                    Ok(())
                }
            })?;
        }
        "allow-tasks" => change(&|s| {
            let machine = find_person(s, &input.person)?;
            check_project(s, &machine, &input.name)?;
            // 0 means no limit, so a missing number must not count as 0.
            let limit = |chosen: bool, number: Option<usize>| -> Result<Option<usize>> {
                if !chosen {
                    return Ok(None);
                }
                let number = number.context("choose how many tasks a day, or 0 for no limit")?;
                ensure!(number <= 100, "choose at most 100, or 0 for no limit");
                Ok(Some(number))
            };
            let accept = limit(input.accept, input.accept_per_day)?;
            s.tasks.allow(Rule {
                machine,
                project: input.name.clone(),
                share: input.share,
                accept: accept.map(|per_day| Accept { until: None, per_day }),
                send_per_day: limit(input.share, input.send_per_day)?,
            });
            Ok(())
        })?,
        "find-models" => {
            let settings = store.settings()?.models;
            let found = Handle::current().block_on(models::own_models(&settings))?;
            return Ok(json!({"models": found.models, "engine": found.engine}));
        }
        "check-connections" => {
            return Ok(serde_json::to_value(
                Handle::current().block_on(direct::connections(store))?,
            )?);
        }
        "remove-direct" => {
            unlock()?;
            Handle::current().block_on(direct::remove_direct(store, &input.name))?;
        }
        "pause-models" => models::pause(store, input.on)?,
        "lend-models" => {
            let settings = store.settings()?;
            let machine = find_person(&settings, &input.person)?;
            let mut old = settings.models.lend.iter();
            let old = old.find(|one| one.machine == machine && one.project == input.name);
            let old = old.map(|old| old.models.clone()).unwrap_or_default();
            if !input.models.is_subset(&old) {
                // Only what runs on this computer may be shared.
                let own = Handle::current()
                    .block_on(models::own_models(&settings.models))?
                    .models;
                ensure!(
                    input
                        .models
                        .iter()
                        .all(|model| own.contains(model) || old.contains(model)),
                    "only models on your own computers can be shared"
                );
            }
            let per_day = match input.models.is_empty() {
                true => 0,
                false => input
                    .per_day
                    .context("choose how many requests a day, or 0 for no limit")?,
            };
            change(&|s| {
                if ![PRIVATE, ANY].contains(&&*input.name) {
                    check_project(s, &machine, &input.name)?;
                }
                ensure!(input.name != ANY || s.is_mine(&machine), "{ONLY_OWN}");
                s.models.lend(Lend {
                    machine,
                    project: input.name.clone(),
                    models: input.models.clone(),
                    per_day,
                    hours: input.hours,
                })
            })?;
        }
        "borrow-models" => change(&|s| {
            let machine = find_person(s, &input.person)?;
            if input.name == ANY {
                ensure!(s.is_mine(&machine), "{ONLY_OWN}");
                s.models
                    .borrow(machine, ANY, input.on.then(|| input.models.clone()));
                return Ok(());
            }
            let folder = Some(input.folder.as_path()).filter(|folder| !folder.as_os_str().is_empty());
            for name in &input.projects {
                let shared = s.projects.iter().any(|p| p.name == *name);
                // One that they get something of has its own permission.
                if shared && !s.is_shown(&machine, name) {
                    s.models.borrow(machine, name, Some(input.models.clone()));
                } else {
                    s.borrow_private(machine, name, None, input.models.clone())?;
                }
            }
            if !input.projects.is_empty() && input.name.is_empty() && folder.is_none() {
                return Ok(());
            }
            let private = folder.is_some() || s.models.private.iter().any(|p| p.name == input.name);
            if input.on && private {
                return s.borrow_private(machine, &input.name, folder, input.models.clone());
            }
            ensure!(
                private || s.projects.iter().any(|p| p.name == input.name),
                "choose a project"
            );
            let auto = input.on.then(|| input.models.clone());
            s.models.borrow(machine, &input.name, auto);
            Ok(())
        })?,
        "discard" => notes::discard(store, &input.id)?,
        "approve" => {
            let (id, draft) = notes::find_draft(store, &input.id)?;
            ensure!(
                seal(&id, &draft) == input.seal,
                "this draft has changed; read it again"
            );
            let (owner, approver) = unlock()?;
            notes::approve(store, &owner, &approver, &id, &draft)?;
            record(store);
        }
        "share-draft" => {
            let (id, draft) = notes::find_draft(store, &input.id)?;
            ensure!(
                seal(&id, &draft) == input.seal,
                "this draft has changed; read it again"
            );
            let names = notes::share_freely(store, &id)?;
            ensure!(
                !names.is_empty(),
                "this can't be shared without your approval now, for example because today's limit is reached"
            );
        }
        "remove-free-note" => notes::remove_free(store, &own_note()?)?,
        "remove-note" => {
            let id = own_note()?;
            let (owner, approver) = unlock()?;
            notes::remove(store, &owner, &approver, &id)?;
            record(store);
        }
        "hide" | "unhide" => {
            let all = notes::all(store, &store.settings()?)?;
            notes::hide(store, &all.find(&input.id)?.id, action == "hide")?;
        }
        "reopen-topic" => {
            let all = notes::all(store, &store.settings()?)?;
            notes::reopen(store, &all.find(&input.id)?.id, input.on)?;
        }
        "history" => {
            let versions = repo::versions(store, &store.settings()?, &own_note()?)?;
            return Ok(json!({"versions": versions}));
        }
        "add-project" => change(&|s| {
            s.share_project(&input.name, &input.folder)?;
            show(s, input.name.trim(), &input)
        })?,
        "set-project" => {
            change(&|s| show(s, &input.name, &input))?;
            tasks::let_go(store, &store.settings()?)?;
        }
        "rename-project" => {
            change(&|s| s.rename_project(&input.name, &input.title))?;
            models::rename_used(store, &input.name, input.title.trim())?;
        }
        "link-project" => {
            change(&|s| {
                let machine = find_person(s, &input.person)?;
                let listed = inbox::latest(store, &machine)?.projects;
                ensure!(
                    listed.iter().any(|one| one.id == input.id),
                    "they no longer share this project"
                );
                s.link(
                    machine,
                    &input.id,
                    Some(&*input.name).filter(|name| !name.is_empty()),
                )
            })?;
            tasks::let_go(store, &store.settings()?)?;
        }
        "remove-project" => {
            change(&|s| s.remove_project(&input.name))?;
            tasks::let_go(store, &store.settings()?)?;
        }
        "add-word" => change(&|s| s.private_words.add(&input.name))?,
        "remove-word" => change(&|s| s.private_words.remove(&input.name))?,
        "accept-computers" => change(&|s| computers::accept(store, s, &input.free))?,
        "rename-computer" => change(&|s| {
            let other = Some(input.person.as_str()).filter(|name| !name.is_empty());
            computers::rename(s, other, &input.name)
        })?,
        "remove-person" => {
            change(&|s| s.remove_person(&input.name))?;
            daemon::tidy_all(store, &store.settings()?)?;
        }
        _ => bail!("unknown action"),
    }
    Ok(json!({}))
}

fn find_person(settings: &Settings, name: &str) -> Result<EndpointId> {
    let person = settings.people.iter().find(|person| person.name == name);
    Ok(person.context("choose a person")?.machine)
}

fn check_project(settings: &Settings, machine: &EndpointId, name: &str) -> Result<()> {
    ensure!(
        settings.is_shown(machine, name),
        "choose a project that you share with them"
    );
    Ok(())
}

/// Saves what each person gets of a project.
fn show(settings: &mut Settings, project: &str, input: &Input) -> Result<()> {
    for (name, sees) in &input.sees {
        let machine = find_person(settings, name)?;
        settings.show(project, machine, *sees)?;
    }
    settings.projects.named(project)?.merge = input.merge;
    Ok(())
}

/// Lets the tab that asked approve things for a while.
fn keep_unlocked(page: &Arc<Page>, owner: Owner, approver: Arc<Approver>) -> Result<Value> {
    let token = random()?;
    page.unlocked().push(Unlocked {
        token: hash(&token),
        since: Instant::now(),
        until: now() + UNLOCK_TIME.as_secs(),
        owner,
        approver,
    });
    // So that the key does not stay in memory after the tab is closed.
    let page = Arc::downgrade(page);
    Handle::current().spawn(async move {
        tokio::time::sleep(UNLOCK_TIME).await;
        if let Some(page) = page.upgrade() {
            drop(page.unlocked());
        }
    });
    Ok(json!({"token": token, "seconds": UNLOCK_TIME.as_secs()}))
}

/// Remembers the folder in which `thisbe` was started, to suggest its project.
pub fn suggest(store: &Store, folder: &Path) -> Result<()> {
    let folder = dunce::canonicalize(folder)?;
    let project = folder.ancestors().find(|folder| folder.join(".git").exists());
    store.write(Path::new(SUGGESTION), &project)
}

fn hash(token: &str) -> [u8; 32] {
    Sha256::digest(token).into()
}

fn record(store: &Store) {
    // The note itself is saved. The background program tries again with the next change.
    if let Err(error) = store
        .settings()
        .and_then(|settings| repo::record(store, &settings))
    {
        eprintln!("Could not save the history: {error:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlocked_tabs_are_forgotten_when_their_time_is_over() {
        let page = Page {
            store: Store::new("unused"),
            network: Network::Public { relay: None },
            access: Access {
                port: 0,
                key: String::new(),
            },
            one_password_at_a_time: Semaphore::new(1),
            unlocked: Mutex::default(),
            meeting: Mutex::default(),
        };
        let (owner, approver) = Owner::create("correct horse battery").unwrap();
        let approver = Arc::new(approver);
        let add = |name: &str, since, until| {
            let one = Unlocked {
                token: hash(name),
                since,
                until,
                owner: owner.clone(),
                approver: approver.clone(),
            };
            page.unlocked.lock().unwrap().push(one);
        };
        let later = now() + 60;
        add("good", Instant::now(), later);
        // The computer slept, so only the clock went on.
        add("slept", Instant::now(), now());
        // The clock was set back.
        if let Some(before) = Instant::now().checked_sub(UNLOCK_TIME) {
            add("clock", before, later);
        }
        let left: Vec<_> = page.unlocked().iter().map(|one| one.token).collect();
        assert_eq!(left, [hash("good")]);
    }
}
