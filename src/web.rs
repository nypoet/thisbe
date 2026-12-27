//! The web page, for the person at this computer only.
//!
//! It is off until the person turns it on, and listens on this computer only. Another website open in
//! the same browser can't use it: every request for data needs a key that only the sign-in link has, and
//! requests made under another name or from another page are refused. An agent on this computer could read
//! the key, so everything that needs approval still needs the password.

use std::cmp::Ordering;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use zeroize::Zeroizing;

use crate::approval::{Approver, Owner, to_hex};
use crate::notes::{self, Draft, NewDraft};
use crate::settings::Settings;
use crate::status::{Outcome, prepare};
use crate::store::{Store, now};
use crate::{daemon, inbox, repo, sessions, version};

const FILE: &str = "web.json";
const PORT: u16 = 8479;
const MAX_REQUEST: usize = 128 * 1024;
const LOOK_AGAIN: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    pub port: u16,
    key: String,
}

impl Access {
    /// The key is after the `#`, which browsers never send anywhere.
    pub fn link(&self) -> String {
        format!("http://127.0.0.1:{}/#{}", self.port, self.key)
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
        None => {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).context("could not get random data from the system")?;
            to_hex(&bytes)
        }
    };
    let port = port.or(old.as_ref().map(|old| old.port)).unwrap_or(PORT);
    let new = Access { port, key };
    if old.as_ref() != Some(&new) {
        store.write(Path::new(FILE), &new)?;
    }
    Ok(new)
}

/// Turns the page off. The sign-in link stops working for good.
pub fn turn_off(store: &Store) -> Result<()> {
    match std::fs::remove_file(store.path(FILE)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// Serves the page whenever it is turned on. Problems here never stop sharing.
pub(crate) async fn serve(store: Store) {
    let mut last_problem = String::new();
    loop {
        if let Ok(Some(access)) = access(&store) {
            let changed = async {
                while self::access(&store).is_ok_and(|now| now.as_ref() == Some(&access)) {
                    tokio::time::sleep(LOOK_AGAIN).await;
                }
            };
            let result = tokio::select! {
                result = listen(store.clone(), access.clone()) => result,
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

async fn listen(store: Store, access: Access) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, access.port)).await;
    let listener = listener.with_context(|| format!("could not use port {}", access.port))?;
    let page = Arc::new(Page {
        store,
        access,
        one_password_at_a_time: Semaphore::new(1),
    });
    Ok(axum::serve(listener, router(page)).await?)
}

struct Page {
    store: Store,
    access: Access,
    one_password_at_a_time: Semaphore,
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
            Json(json!({"error": format!("{error:#}")})),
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
    let settings = store.settings()?;
    let mut people = Vec::new();
    for person in settings.people.iter() {
        let latest = inbox::latest(store, &person.machine)?;
        people.push(json!({
            "name": person.name,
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
            "id": note.id, "author": note.author, "written_at": note.written_at,
            "content": note.content, "hidden": note.hidden, "blocked": blocked,
        })
    });
    let projects = settings.projects.iter().map(
        |p| json!({"name": p.name, "folder": p.root.display().to_string(), "missing": !p.root.is_dir()}),
    );
    Ok(json!({
        "now": now(),
        "person": settings.person,
        "version": version::text(),
        "people": people,
        "mine": mine,
        "drafts": drafts.collect::<Vec<_>>(),
        "notes": notes.collect::<Vec<_>>(),
        "refused_notes": all.refused,
        "projects": projects.collect::<Vec<_>>(),
        "words": settings.private_words.iter().collect::<Vec<_>>(),
        "hooks": sessions::hook_health(store)?,
        "notes_repo": settings.notes_repo,
        "last_sync": repo::last_sync(store)?,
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
}

async fn act(State(page): Shared, UrlPath(action): UrlPath<String>, Json(input): Json<Input>) -> Response {
    // Checking a password takes a lot of memory and must not be tried many times at once.
    let _permit = page.one_password_at_a_time.acquire().await;
    let asked = input.password.is_some();
    let task = page.clone();
    let result = tokio::task::spawn_blocking(move || perform(&task.store, &action, input)).await;
    let result = result.map_err(Into::into).flatten();
    if asked && result.is_err() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    answer(result)
}

fn perform(store: &Store, action: &str, input: Input) -> Result<Value> {
    let unlock = || -> Result<(Owner, Approver)> {
        let password = input
            .password
            .as_ref()
            .context("the approval password is missing")?;
        let owner = store.owner()?;
        let approver = owner.unlock(password)?;
        Ok((owner, approver))
    };
    let change = |edit: &dyn Fn(&mut Settings) -> Result<()>| -> Result<()> {
        // Mistakes are reported before the slower check of the password.
        edit(&mut store.settings()?)?;
        let (owner, approver) = unlock()?;
        let _lock = store.lock("settings")?;
        let mut settings = store.settings()?;
        edit(&mut settings)?;
        store.save(&owner, &approver, &settings)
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
            };
            let id = notes::draft(store, &project.context("choose a shared project")?.root, new)?;
            return Ok(json!({"id": id}));
        }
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
        "history" => {
            let versions = repo::versions(store, &store.settings()?, &own_note()?)?;
            return Ok(json!({"versions": versions}));
        }
        "add-project" => change(&|s| s.projects.add(&input.name, &input.folder).map(drop))?,
        "remove-project" => change(&|s| s.projects.remove(&input.name))?,
        "add-word" => change(&|s| s.private_words.add(&input.name))?,
        "remove-word" => change(&|s| s.private_words.remove(&input.name))?,
        "remove-person" => {
            change(&|s| s.people.remove(&input.name).map(drop))?;
            daemon::tidy_all(store, &store.settings()?)?;
        }
        _ => bail!("unknown action"),
    }
    Ok(json!({}))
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
