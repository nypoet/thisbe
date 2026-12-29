//! A local service for asking for models and seeing who can use our models.
//!
//! It runs while there is a lending or borrowing grant. Its address and key are in a file that
//! only this user can read. Nothing leaves before the project, the permission and the text were checked.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path as UrlPath, Request, State as Shared};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use iroh::Endpoint;
use iroh::endpoint::{Connection, RecvStream};
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

use super::{Ask, MAX_ANSWER, MAX_REQUEST, Refusal, Reply, State, count, request};
use crate::daemon::{Current, MODELS_PROTOCOL};
use crate::inbox;
use crate::network::{receive, send};
use crate::projects::{PRIVATE, Sees};
use crate::settings::{Person, Settings};
use crate::store::{Store, now};

const FILE: &str = "models.json";
const PATIENCE: Duration = Duration::from_secs(20);
/// A model may first have to be loaded.
const LONGEST: Duration = Duration::from_secs(15 * 60);
const LOOK_AGAIN: Duration = Duration::from_secs(5);

/// How programs on this computer find the service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Access {
    pub version: u32,
    pub url: String,
    pub key: String,
}

pub fn access(store: &Store) -> Result<Option<Access>> {
    store.read(Path::new(FILE))
}

/// Names for people that can be part of a model's name.
fn ids(settings: &Settings) -> BTreeMap<String, Person> {
    let mut all = BTreeMap::new();
    for person in settings.people.iter() {
        let plain = |c: char| match c.is_ascii_alphanumeric() {
            true => c.to_ascii_lowercase(),
            false => '-',
        };
        let name: String = person.name.chars().map(plain).collect();
        let mut id = name.trim_matches('-').to_owned();
        if id.is_empty() || all.contains_key(&id) {
            id = format!("{id}-{}", person.machine.fmt_short());
        }
        all.insert(id.trim_matches('-').to_owned(), person.clone());
    }
    all
}

struct Service {
    store: Store,
    endpoint: Endpoint,
    current: watch::Receiver<Arc<Current>>,
    port: u16,
    key: String,
}

/// Runs the service while models are shared in either direction. Problems here never stop sharing.
pub(crate) async fn serve(store: Store, endpoint: Endpoint, mut current: watch::Receiver<Arc<Current>>) {
    let mut last_problem = String::new();
    loop {
        let off = |now: &Arc<Current>| now.models.borrow.is_empty() && now.models.lend.is_empty();
        if off(&current.borrow_and_update()) {
            let _ = std::fs::remove_file(store.path(FILE));
            if current.wait_for(|now| !off(now)).await.is_err() {
                return;
            }
        }
        let result = tokio::select! {
            result = listen(store.clone(), endpoint.clone(), current.clone()) => result,
            ended = async { current.clone().wait_for(off).await.map(drop) } => match ended {
                Ok(()) => continue,
                Err(_) => return,
            },
        };
        let problem = result.err().map(|error| format!("{error:#}")).unwrap_or_default();
        if problem != last_problem {
            eprintln!("The local model service is unavailable: {problem}");
        }
        last_problem = problem;
        sleep(LOOK_AGAIN).await;
    }
}

async fn listen(store: Store, endpoint: Endpoint, current: watch::Receiver<Arc<Current>>) -> Result<()> {
    let old = access(&store).unwrap_or_default();
    // The same port as before if it is free, so that programs don't have to look it up again.
    let port = old
        .as_ref()
        .and_then(|old| old.url.rsplit(':').next()?.parse().ok());
    let mut listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port.unwrap_or(0))).await;
    if listener.is_err() && port.is_some() {
        listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await;
    }
    let listener = listener.context("could not open a port on this computer")?;
    let port = listener.local_addr()?.port();
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).context("could not get random data from the system")?;
    let access = Access {
        version: 1,
        url: format!("http://127.0.0.1:{port}"),
        key: crate::approval::to_hex(&key),
    };
    store.write(Path::new(FILE), &access)?;
    let service = Arc::new(Service {
        store,
        endpoint,
        current,
        port,
        key: access.key,
    });
    let router = Router::new()
        .route("/v1/lending", get(lending))
        .route("/v1/peers", get(peers))
        .route("/v1/peers/{id}/chat/completions", post(chat))
        .layer(DefaultBodyLimit::max(MAX_REQUEST))
        .layer(middleware::from_fn_with_state(service.clone(), guard))
        .with_state(service);
    axum::serve(listener, router).await?;
    Ok(())
}

async fn guard(Shared(service): Shared<Arc<Service>>, request: Request, next: Next) -> Response {
    if let Err(status) = may_ask(&service, request.headers()) {
        return status.into_response();
    }
    let mut response = next.run(request).await;
    let no_store = header::HeaderValue::from_static("no-store");
    response.headers_mut().insert(header::CACHE_CONTROL, no_store);
    response
}

/// Turns away other websites, which can reach this port through the browser, and anyone without the key.
fn may_ask(service: &Service, headers: &HeaderMap) -> Result<(), StatusCode> {
    let text = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let host = format!("127.0.0.1:{}", service.port);
    if text(header::HOST) != Some(&host) || headers.contains_key(header::ORIGIN) {
        return Err(StatusCode::FORBIDDEN);
    }
    let key = text(header::AUTHORIZATION).and_then(|value| value.strip_prefix("Bearer "));
    // Comparing hashes takes the same time however much of the key is right.
    match key.is_some_and(|key| Sha256::digest(key) == Sha256::digest(&service.key)) {
        true => Ok(()),
        false => Err(StatusCode::UNAUTHORIZED),
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let error = json!({"error": {"message": self.text(), "type": "thisbe", "param": null, "code": self}});
        let status = StatusCode::from_u16(self.status()).expect("a usual status");
        (status, Json(error)).into_response()
    }
}

async fn lending(Shared(service): Shared<Arc<Service>>) -> Response {
    let listed = tokio::task::spawn_blocking(move || {
        let current = service.current.borrow().clone();
        super::lend::presence(&service.store, &current)
    })
    .await;
    match listed {
        Ok(Ok(peers)) => Json(json!({ "peers": peers })).into_response(),
        _ => Refusal::Unavailable.into_response(),
    }
}

async fn peers(Shared(service): Shared<Arc<Service>>, headers: HeaderMap) -> Response {
    let folder = folder(&headers);
    let listed = tokio::task::spawn_blocking(move || list(&service.store, folder)).await;
    match listed {
        Ok(Ok((project, peers))) => {
            let name = [("x-thisbe-project", encode(&project))];
            (name, Json(json!({"peers": peers}))).into_response()
        }
        Ok(Err(refusal)) => refusal.into_response(),
        Err(_) => Refusal::Unavailable.into_response(),
    }
}

/// The project that a folder belongs to, and what it may use of others.
fn list(store: &Store, folder: Option<PathBuf>) -> Result<(String, Vec<Value>), Refusal> {
    let settings = store.settings().map_err(|_| Refusal::Unavailable)?;
    let project = project(&settings, folder)?;
    let mut peers = Vec::new();
    for (id, person) in ids(&settings) {
        let Some(borrow) = settings.models.borrowed(&person, &project) else {
            continue;
        };
        let latest = inbox::latest_here(store, &settings, &person).map_err(|_| Refusal::Unavailable)?;
        let told = told(&settings, &person, &project);
        let offers = latest.models.iter().filter(|offer| offer.is_for(&person, told));
        let models = offers.map(|offer| {
            json!({
                "id": offer.model, "project": project, "auto": borrow.auto.contains(&offer.model),
                "available": latest.is_online() && offer.state == State::Ready,
                "reason": match offer.state {
                    _ if !latest.is_online() => Some(Refusal::Offline),
                    State::Ready => None,
                    State::Paused => Some(Refusal::Paused),
                    State::Unavailable => Some(Refusal::Unavailable),
                },
            })
        });
        let models: Vec<_> = models.collect();
        if !models.is_empty() {
            // Local display only. Keep routing and approvals scoped to this exact computer.
            let owner = crate::computers::group(&settings, &person)
                .and_then(|id| settings.people.with_machine(&id))
                .unwrap_or(&person);
            peers.push(json!({
                "id": id, "person": person.name, "owner": owner.name,
                "online": latest.is_online(), "models": models,
            }));
        }
    }
    Ok((project, peers))
}

/// What the project is called on this computer.
fn project(settings: &Settings, folder: Option<PathBuf>) -> Result<String, Refusal> {
    let folder = folder.ok_or(Refusal::ProjectUnknown)?;
    let shared = settings.projects.containing(&folder);
    let found = shared.or_else(|| settings.models.private.containing(&folder));
    Ok(found.ok_or(Refusal::ProjectUnknown)?.name)
}

/// What the owner of the model is told: the name only if they get something of the project anyway.
fn told<'a>(settings: &Settings, owner: &Person, project: &'a str) -> &'a str {
    match settings.projects.sees(owner, project) {
        Sees::Nothing => PRIVATE,
        Sees::Tasks | Sees::Everything => project,
    }
}

fn encode(text: &str) -> String {
    utf8_percent_encode(text, NON_ALPHANUMERIC).to_string()
}

async fn chat(
    Shared(service): Shared<Arc<Service>>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let store = service.store.clone();
    let folder = folder(&headers);
    let auto = headers.contains_key("x-thisbe-auto");
    let checked = tokio::task::spawn_blocking(move || check(&store, &id, folder, auto, &body)).await;
    let result = match checked {
        Ok(Ok((person, project, ask))) => ask_for(&service, person, project, ask).await,
        Ok(Err(refusal)) => Err(refusal),
        Err(_) => Err(Refusal::Unavailable),
    };
    result.unwrap_or_else(IntoResponse::into_response)
}

fn folder(headers: &HeaderMap) -> Option<PathBuf> {
    let folder = headers.get("x-thisbe-folder")?.to_str().ok()?;
    let folder = PathBuf::from(&*percent_decode_str(folder).decode_utf8().ok()?);
    folder.is_absolute().then_some(folder)
}

/// Everything that is checked before anything leaves this computer.
///
/// `auto` means that no person or agent named the model, so it must be one that was ticked for that.
fn check(
    store: &Store,
    id: &str,
    folder: Option<PathBuf>,
    auto: bool,
    body: &[u8],
) -> Result<(Person, String, Ask), Refusal> {
    let settings = store.settings().map_err(|_| Refusal::Unavailable)?;
    let project = project(&settings, folder)?;
    let person = ids(&settings).remove(id).ok_or(Refusal::ProjectOff)?;
    let borrow = settings.models.borrowed(&person, &project);
    let borrow = borrow.ok_or(Refusal::ProjectOff)?;
    let body: Map<String, Value> = serde_json::from_slice(body).map_err(|_| Refusal::NotSupported)?;
    let ask = Ask {
        project: told(&settings, &person, &project).to_owned(),
        body: request::clean(body)?,
    };
    let latest = inbox::latest_here(store, &settings, &person).map_err(|_| Refusal::Unavailable)?;
    let mut offers = latest.models.iter();
    let offer = offers.find(|offer| offer.is_for(&person, &ask.project) && offer.model == ask.model());
    let offer = offer.ok_or(Refusal::ModelOff)?;
    if auto && !borrow.auto.contains(ask.model()) {
        return Err(Refusal::ModelOff);
    }
    if request::has_secret(&settings, &ask.body) {
        return Err(Refusal::SecretFound);
    }
    match offer.state {
        _ if !latest.is_online() => Err(Refusal::Offline),
        State::Paused => Err(Refusal::Paused),
        State::Unavailable => Err(Refusal::Unavailable),
        State::Ready => Ok((person, project, ask)),
    }
}

/// Closing the connection is what cancels the request, so it must happen however this ends.
struct Closing(Connection);

impl Drop for Closing {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"");
    }
}

/// `project` is what this computer calls it.
async fn ask_for(service: &Service, person: Person, project: String, ask: Ask) -> Result<Response, Refusal> {
    let connect = service.endpoint.connect(person.machine, MODELS_PROTOCOL);
    let connection = timeout(PATIENCE, connect).await;
    let connection = Closing(connection.ok().and_then(Result::ok).ok_or(Refusal::Offline)?);

    // Both sides can take their permission back at any time.
    let mut current = service.current.clone();
    let (machine, borrower) = (person.machine, project.clone());
    let taken_back = move |now: &Arc<Current>| {
        let person = now.people.with_machine(&machine);
        person.is_none_or(|person| now.models.borrowed(person, &borrower).is_none())
    };
    let begin = async {
        let (mut question, mut answer) = connection.0.open_bi().await?;
        send(&mut question, &ask).await?;
        question.finish()?;
        let reply: Reply = receive(&mut answer, 1024, LONGEST).await?;
        anyhow::Ok((reply, answer))
    };
    let (reply, answer) = tokio::select! {
        begun = begin => begun.map_err(|_| Refusal::Offline)?,
        _ = current.wait_for(&taken_back) => return Err(Refusal::ProjectOff),
    };
    let stream = match reply {
        Reply::Refused(refusal) => return Err(refusal),
        Reply::Answer { stream } => stream,
    };
    let (store, for_count) = (service.store.clone(), person.clone());
    let model = ask.model().to_owned();
    let count = move || count(&store, false, &for_count, &project, ask.model(), 0);
    let counted = tokio::task::spawn_blocking(count).await;
    if let Err(error) = counted.map_err(Into::into).flatten() {
        eprintln!("Could not count a request: {error:#}");
    }

    let start = (answer, connection, current, taken_back, 0);
    let parts = futures_util::stream::try_unfold(start, |mut state| async move {
        let (answer, _, current, taken_back, size) = &mut state;
        let part = tokio::select! {
            part = next(answer, size) => part?,
            _ = current.wait_for(&*taken_back) => bail!("this project may no longer use this model"),
        };
        Ok(part.map(|part| (part, state)))
    });
    let kind = match stream {
        true => "text/event-stream",
        false => "application/json",
    };
    let headers = [
        ("content-type", kind.to_owned()),
        ("x-thisbe-person", encode(&person.name)),
        ("x-thisbe-model", encode(&model)),
    ];
    let mut response = Response::new(Body::from_stream(parts));
    for (name, value) in headers {
        let value = value.parse().expect("only plain characters");
        response.headers_mut().insert(name, value);
    }
    Ok(response)
}

/// The next part, or `None` only if the other side ended the answer properly.
async fn next(answer: &mut RecvStream, size: &mut usize) -> Result<Option<Bytes>> {
    let part = timeout(LONGEST, answer.read_chunk(64 * 1024)).await??;
    let Some(part) = part else {
        return Ok(None);
    };
    *size += part.len();
    ensure!(*size <= MAX_ANSWER, "the answer is too long");
    Ok(Some(part))
}

/// Whether anything was heard lately.
impl inbox::Latest {
    fn is_online(&self) -> bool {
        now().saturating_sub(self.last_seen) < inbox::OFFLINE_SECONDS
    }
}
