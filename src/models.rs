//! Using the models on each other's computers.
//!
//! A request goes from an agent's [Murmur](https://github.com/mariobx/Murmur) to the Thisbe beside it,
//! over the encrypted connection to the other person's Thisbe, and from there to their Murmur, or to
//! Ollama on the same computer if no Murmur is running there. It takes
//! two permissions, both signed with an approval password and both off at first: the owner lends certain
//! models for a project ([`Lend`]), and the asker lets that project use them ([`Borrow`]).
//!
//! Only counts are kept. The text of requests and answers is never saved or printed here, and the owner's
//! Murmur gets none unless it says that it doesn't save it either.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use iroh::EndpointId;
use jiff::ZonedDateTime;
use jiff::civil::date;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::projects::{ANY, PRIVATE, Projects, Sees};
use crate::settings::{Person, Settings};
use crate::status::clean_line;
use crate::store::Store;

pub mod borrow;
pub mod direct;
pub(crate) mod lend;
mod request;

const LOCK: &str = "models";
const USED: &str = "models/used.json";
const PAUSED: &str = "models/paused";
const MURMUR_PORT: u16 = 11435;
const OLLAMA_PORT: u16 = 11434;
const KEEP_DAYS: i64 = 30;
pub const REQUESTS_PER_DAY: usize = 200;
const MAX_MODELS: usize = 50;
const MAX_OFFERS: usize = 200;
const MAX_NAME: usize = 120;
/// Of one request, which can have many files in it.
const MAX_REQUEST: usize = 4 * 1024 * 1024;
const MAX_ANSWER: usize = 16 * 1024 * 1024;

// Settings

/// Part of the approved settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSettings {
    #[serde(default)]
    pub lend: Vec<Lend>,
    #[serde(default)]
    pub borrow: Vec<Borrow>,
    /// Projects that use other people's models but aren't shared. Others never learn their names, and each
    /// has at least one [`Borrow`].
    #[serde(default)]
    pub private: Projects,
    /// Where this computer's own Murmur listens, if not at the usual port.
    #[serde(default)]
    pub murmur_port: Option<u16>,
    /// The same for Ollama. Always on this computer itself.
    #[serde(default)]
    pub ollama_port: Option<u16>,
}

/// Someone may use these models of this computer's owner, for one project or, as
/// [`PRIVATE`](crate::projects::PRIVATE), for any that they don't share. As [`ANY`], another computer of the same
/// person may use them for everything, and nobody else ever may.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lend {
    pub machine: EndpointId,
    pub project: String,
    pub models: BTreeSet<String>,
    /// 0 for no limit.
    pub per_day: usize,
    /// Only between these full hours, by this computer's clock. From 22 to 7 is overnight.
    pub hours: Option<(u8, u8)>,
}

/// This project may use what someone lends, so its text may go to their computer. As [`ANY`], every project here
/// may use what another computer of the same person lends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Borrow {
    pub machine: EndpointId,
    pub project: String,
    /// Murmur may choose these by itself. Any others have to be named.
    pub auto: BTreeSet<String>,
}

impl ModelSettings {
    pub fn lent(&self, person: &Person, project: &str) -> Option<&Lend> {
        let mut all = self.lend.iter();
        all.find(|one| one.machine == person.machine && covers(&one.project, person, project))
    }

    pub fn borrowed(&self, person: &Person, project: &str) -> Option<&Borrow> {
        let mut all = self.borrow.iter();
        all.find(|one| one.machine == person.machine && covers(&one.project, person, project))
    }

    /// Replaces what this person may use for this project. Without models, that is nothing.
    pub fn lend(&mut self, new: Lend) -> Result<()> {
        ensure!(
            new.models.len() <= MAX_MODELS,
            "choose at most {MAX_MODELS} models"
        );
        for model in &new.models {
            check_name(model)?;
        }
        if let Some((from, to)) = new.hours {
            ensure!(
                from < 24 && to < 24 && from != to,
                "choose two different hours from 0 to 23"
            );
        }
        let any = (self.lend.iter()).any(|old| old.machine == new.machine && old.project == ANY);
        ensure!(
            !any || new.project == ANY,
            "this computer may already use models for all its projects; change or stop that instead"
        );
        // Permission for everything takes the place of all others.
        self.lend.retain(|old| {
            old.machine != new.machine
                || (old.project != new.project && (new.project != ANY || new.models.is_empty()))
        });
        if !new.models.is_empty() {
            self.lend.push(new);
        }
        Ok(())
    }

    /// Replaces what this project may use from this person.
    pub fn borrow(&mut self, machine: EndpointId, project: &str, auto: Option<BTreeSet<String>>) {
        let any = (self.borrow.iter()).any(|old| old.machine == machine && old.project == ANY);
        if any && project != ANY {
            // It may do so anyway. Only the list of folders can change.
            if auto.is_none() && !self.borrow.iter().any(|one| one.project == project) {
                self.private.retain(|one| one.name != project);
            }
            return;
        }
        self.borrow.retain(|old| {
            old.machine != machine || (old.project != project && (project != ANY || auto.is_none()))
        });
        self.borrow.extend(auto.map(|auto| Borrow {
            machine,
            project: project.to_owned(),
            auto,
        }));
        self.drop_unused();
    }

    fn drop_unused(&mut self) {
        let borrow = &self.borrow;
        self.private
            .retain(|project| (borrow.iter()).any(|one| one.project == project.name || one.project == ANY));
    }

    fn port(&self, engine: Engine) -> u16 {
        match engine {
            Engine::Murmur => self.murmur_port.unwrap_or(MURMUR_PORT),
            Engine::Ollama => self.ollama_port.unwrap_or(OLLAMA_PORT),
        }
    }
}

/// Whether a permission is for this project. The one for everything only counts between computers of one person.
fn covers(allowed: &str, person: &Person, project: &str) -> bool {
    match allowed {
        ANY => person.mine,
        name => name == project,
    }
}

impl Offer {
    fn is_for(&self, person: &Person, project: &str) -> bool {
        covers(&self.project, person, project)
    }
}

impl Lend {
    fn is_open_at(&self, hour: i8) -> bool {
        self.hours.is_none_or(|(from, to)| {
            let hour = hour.unsigned_abs();
            match from < to {
                true => (from..to).contains(&hour),
                false => hour >= from || hour < to,
            }
        })
    }

    fn is_open(&self) -> bool {
        self.is_open_at(ZonedDateTime::now().hour())
    }
}

fn check_name(model: &str) -> Result<()> {
    ensure!(
        clean_line("a model's name", model, MAX_NAME)? == model,
        "a model's name has extra spaces"
    );
    Ok(())
}

/// A pause ends every use of this computer's models at once. It only takes away, so it needs no password.
/// Ending it gives back nothing but what the person approved before.
pub fn pause(store: &Store, on: bool) -> Result<()> {
    if on {
        return store.write(Path::new(PAUSED), &true);
    }
    match std::fs::remove_file(store.path(PAUSED)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

pub fn is_paused(store: &Store) -> bool {
    // If it can't be known, it counts as paused.
    store.path(PAUSED).try_exists().unwrap_or(true)
}

// What others are told

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ready,
    Paused,
    /// Their Murmur or the computer with the model is off.
    Unavailable,
}

/// One model that someone may use for one project, or for those they don't share. This is all they learn about the owner's computers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub project: String,
    pub model: String,
    pub state: State,
}

/// What this machine may use, given the models that work at the moment.
pub(crate) fn offers(
    settings: &ModelSettings,
    projects: &Projects,
    person: &Person,
    paused: bool,
    working: &BTreeSet<String>,
) -> Vec<Offer> {
    let lent = settings.lend.iter();
    let lent = lent.filter(|one| one.machine == person.machine && is_open_to(projects, person, one));
    let all = lent.flat_map(|one| one.models.iter().map(|model| (one.project.clone(), model)));
    all.take(MAX_OFFERS)
        .map(|(project, model)| Offer {
            project,
            model: model.clone(),
            state: match () {
                () if paused => State::Paused,
                () if working.contains(model) => State::Ready,
                () => State::Unavailable,
            },
        })
        .collect()
}

/// Projects that aren't shared are allowed as such, so they need no project here.
fn is_open_to(projects: &Projects, person: &Person, lent: &Lend) -> bool {
    match &*lent.project {
        PRIVATE => true,
        ANY => person.mine,
        name => projects.sees(person, name) != Sees::Nothing,
    }
}

/// Checks what another machine says it offers.
pub(crate) fn check_offers(offers: &[Offer]) -> Result<()> {
    ensure!(offers.len() <= MAX_OFFERS, "too many models in one message");
    for offer in offers {
        ensure!(
            clean_line("project", &offer.project, 40)? == offer.project,
            "project has extra spaces"
        );
        check_name(&offer.model)?;
    }
    Ok(())
}

// Between machines

#[derive(Debug, Serialize, Deserialize)]
struct Ask {
    /// [`PRIVATE`](crate::projects::PRIVATE) for a project that isn't shared.
    project: String,
    body: Map<String, Value>,
}

/// Comes before the answer itself, which is passed on as it is until the stream ends.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Refused(Refusal),
    Answer { stream: bool },
}

/// Why there is no answer. Fixed texts only, because an error message could say something about a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    NotSupported,
    ProjectUnknown,
    ProjectOff,
    ModelOff,
    SecretFound,
    OwnerBusy,
    LimitReached,
    OutsideHours,
    Offline,
    Paused,
    Unavailable,
}

impl Refusal {
    pub fn status(self) -> u16 {
        match self {
            Refusal::NotSupported => 400,
            Refusal::ProjectUnknown | Refusal::ProjectOff | Refusal::ModelOff | Refusal::SecretFound => 403,
            Refusal::OwnerBusy | Refusal::LimitReached | Refusal::OutsideHours => 429,
            Refusal::Offline | Refusal::Paused | Refusal::Unavailable => 503,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Refusal::NotSupported => "Shared models only take chat requests with text.",
            Refusal::ProjectUnknown => "Thisbe doesn't know which project this is for, so nothing was sent.",
            Refusal::ProjectOff => "This project may not use this person's models, so nothing was sent.",
            Refusal::ModelOff => "This model is not shared for this project.",
            Refusal::SecretFound => {
                "This looks like it has a password, a key or a private word in it, so nothing was sent."
            }
            Refusal::OwnerBusy => "The owner is using their computer for their own work.",
            Refusal::LimitReached => "Today's limit is reached.",
            Refusal::OutsideHours => "The owner doesn't share this model at this hour.",
            Refusal::Offline => "The other computer can't be reached.",
            Refusal::Paused => "The owner has paused sharing their models.",
            Refusal::Unavailable => "The model is not available now.",
        }
    }
}

// Counting

/// How often a model was used on one day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Used {
    day: i64,
    /// Whether someone else used this computer's model, and not the other way around.
    pub lent: bool,
    pub machine: EndpointId,
    pub project: String,
    pub model: String,
    pub requests: usize,
}

/// The number of today's date, by this computer's clock.
fn today() -> i64 {
    let since = ZonedDateTime::now().date().duration_since(date(2000, 1, 1));
    since.as_hours() / 24
}

/// Everything used today.
pub fn used_today(store: &Store) -> Result<Vec<Used>> {
    let mut all: Vec<Used> = store.read(Path::new(USED))?.unwrap_or_default();
    all.retain(|one| one.day == today());
    Ok(all)
}

/// Adds one request, or returns false if `limit` was already reached for this person and project.
///
/// `project` is the name on this computer.
fn count(
    store: &Store,
    lent: bool,
    person: &Person,
    project: &str,
    model: &str,
    limit: usize,
) -> Result<bool> {
    let _lock = store.lock(LOCK)?;
    let day = today();
    let mut all: Vec<Used> = store.read(Path::new(USED))?.unwrap_or_default();
    all.retain(|one| one.day <= day && one.day > day - KEEP_DAYS);
    let same = |one: &Used| {
        one.day == day && one.lent == lent && one.machine == person.machine && one.project == project
    };
    let sum: usize = all.iter().filter(|one| same(one)).map(|one| one.requests).sum();
    if limit > 0 && sum >= limit {
        return Ok(false);
    }
    match all.iter_mut().find(|one| same(one) && one.model == model) {
        Some(one) => one.requests += 1,
        None => all.push(Used {
            day,
            lent,
            machine: person.machine,
            project: project.to_owned(),
            model: model.to_owned(),
            requests: 1,
        }),
    }
    store.write(Path::new(USED), &all)?;
    Ok(true)
}

/// Keeps what was counted for a project that has another name now.
pub fn rename_used(store: &Store, old: &str, new: &str) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let mut all: Vec<Used> = store.read(Path::new(USED))?.unwrap_or_default();
    let named = all.iter_mut().filter(|one| one.project == old);
    named.for_each(|one| new.clone_into(&mut one.project));
    store.write(Path::new(USED), &all)
}

/// Takes one request back that the model never answered.
fn uncount(store: &Store, person: &Person, project: &str, ask: &Ask) -> Result<()> {
    let _lock = store.lock(LOCK)?;
    let mut all: Vec<Used> = store.read(Path::new(USED))?.unwrap_or_default();
    let found = all.iter_mut().find(|one| {
        one.lent
            && one.day == today()
            && one.machine == person.machine
            && one.project == project
            && one.model == ask.model()
    });
    if let Some(one) = found {
        one.requests = one.requests.saturating_sub(1);
    }
    store.write(Path::new(USED), &all)
}

impl Ask {
    fn model(&self) -> &str {
        self.body.get("model").and_then(Value::as_str).unwrap_or_default()
    }

    fn stream(&self) -> bool {
        self.body.get("stream").is_some_and(|stream| *stream == true)
    }
}

// This computer's own models

/// The program that runs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Murmur,
    Ollama,
}

pub struct Own {
    pub engine: Engine,
    pub models: BTreeSet<String>,
}

struct PrivateRequest {
    body: Vec<u8>,
    /// Only for Murmur, which shows them to the owner.
    peer: Option<Peer>,
}

struct Peer {
    name: String,
    available: usize,
}

/// Sends one request to a program on this computer. Dropping the answer cancels it. There is no proxy, and
/// nothing is sent again or to where an answer points.
async fn ask_local(port: u16, path: &str, body: Option<PrivateRequest>) -> Result<Response<Incoming>> {
    let connect = TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    let stream = timeout(Duration::from_secs(3), connect).await?;
    let stream = stream.context("it is not running on this computer")?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
    // Ends by itself as soon as the answer is read or dropped.
    tokio::spawn(connection);
    let request = Request::builder()
        .uri(path)
        .header("host", format!("127.0.0.1:{port}"));
    let request = match body {
        None => request.body(Full::default()),
        Some(chat) => {
            let request = request.method("POST").header("content-type", "application/json");
            let request = match chat.peer {
                None => request,
                Some(peer) => request
                    .header("x-murmur-private", "1")
                    .header("x-murmur-peer", peer.name)
                    // Only this computer's own models can be lent. Counts are for its local Swarm display.
                    .header("x-murmur-peer-nodes", "1")
                    .header("x-murmur-peer-models", peer.available),
            };
            request.body(Full::new(Bytes::from(chat.body)))
        }
    };
    Ok(sender.send_request(request?).await?)
}

/// The models on this computer that work now. If Murmur is running, it knows them all, also Ollama's, and
/// when the owner needs the computer. So Ollama is only asked without it, and no model is there twice.
pub async fn own_models(settings: &ModelSettings) -> Result<Own> {
    let port = settings.port(Engine::Murmur);
    let connect = TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    let murmur = timeout(Duration::from_secs(3), connect).await;
    let engine = match murmur.context("Murmur takes too long to answer")? {
        Ok(_) => Engine::Murmur,
        Err(_) => Engine::Ollama,
    };
    let port = settings.port(engine);
    let mut models = match engine {
        Engine::Murmur => murmur_models(port).await?,
        Engine::Ollama => ollama_models(port).await?,
    };
    models.retain(|name| check_name(name).is_ok());
    Ok(Own { engine, models })
}

async fn get_json(port: u16, path: &str) -> Result<Value> {
    let answer = ask_local(port, path, None).await?;
    ensure!(answer.status().is_success(), "it did not answer as expected");
    let body = Limited::new(answer, MAX_REQUEST).collect().await;
    let body = body.map_err(|_| anyhow!("it did not answer as expected"))?;
    serde_json::from_slice(&body.to_bytes()).context("it did not answer as expected")
}

/// What Ollama runs on this computer itself, and can chat.
async fn ollama_models(port: u16) -> Result<BTreeSet<String>> {
    let answer = timeout(Duration::from_secs(10), get_json(port, "/api/tags")).await;
    let answer = answer.context("Ollama takes too long to answer")?;
    let answer = answer.context("neither Murmur nor Ollama can be used on this computer")?;
    let models = answer["models"].as_array().context("Ollama listed no models")?;
    let own = models.iter().filter(|model| {
        let empty =
            |field: &str| model[field].as_str().is_none_or(str::is_empty) && !model[field].is_object();
        let chats = |all: &Vec<Value>| all.iter().any(|one| one == "completion");
        // Older versions don't say what a model can do.
        empty("remote_host") && empty("remote_model") && model["capabilities"].as_array().is_none_or(chats)
    });
    let names = own.filter_map(|model| model["name"].as_str());
    Ok(names.filter(|name| !is_hosted(name)).map(Into::into).collect())
}

/// Ollama also lists models that run at its company, under these names.
fn is_hosted(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(":cloud") || name.ends_with("-cloud") || name.contains("-cloud:")
}

/// A Murmur that might save what others ask, or doesn't say where a model runs, offers none.
async fn murmur_models(port: u16) -> Result<BTreeSet<String>> {
    let get = async |path: &str| get_json(port, path).await.context("Murmur can't be used");
    let both = async {
        let health = get("/health").await?;
        ensure!(
            health["private_requests"]
                .as_u64()
                .is_some_and(|version| version >= 1),
            "this Murmur can't keep other people's requests private yet; update it first"
        );
        get("/v1/models?local_only=true").await
    };
    let models = timeout(Duration::from_secs(10), both).await;
    let models = models.context("Murmur takes too long to answer")??;
    let models = models["data"].as_array().context("Murmur listed no models")?;
    let own = models.iter().filter(|model| model["place"] == "own");
    let names = own.filter_map(|model| model["id"].as_str());
    Ok(names.map(Into::into).collect())
}

/// Forgets everything about a person or project that is removed, so that it can't come back by itself.
pub(crate) fn forget(settings: &mut Settings, gone: impl Fn(&EndpointId, &str) -> bool) {
    let models = &mut settings.models;
    models.lend.retain(|one| !gone(&one.machine, &one.project));
    models.borrow.retain(|one| !gone(&one.machine, &one.project));
    models.drop_unused();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosted_models_are_known_by_name() {
        for name in ["big:cloud", "Big:Cloud", "gpt-oss:120b-cloud", "big-cloud:latest"] {
            assert!(is_hosted(name), "{name}");
        }
        for name in ["qwen3:8b", "cloudy:7b", "someone/cloud-7b:q8_0"] {
            assert!(!is_hosted(name), "{name}");
        }
    }

    #[test]
    fn hours_can_go_past_midnight() {
        let machine = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let mut lend = Lend {
            machine,
            project: "p".into(),
            models: BTreeSet::new(),
            per_day: 0,
            hours: None,
        };
        assert!((0..24).all(|hour| lend.is_open_at(hour)));
        lend.hours = Some((9, 17));
        let open = |lend: &Lend| (0..24).filter(|hour| lend.is_open_at(*hour)).collect::<Vec<_>>();
        assert_eq!(open(&lend), (9..17).collect::<Vec<_>>());
        lend.hours = Some((22, 2));
        assert_eq!(open(&lend), [0, 1, 22, 23]);
    }
}
