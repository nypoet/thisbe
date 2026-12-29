//! The background program: sends this machine's status to connected people and receives theirs.
//!
//! Each machine connects to every other one and sends over its own connection. The settings are read
//! again every second, so removing a person or project takes effect without a restart. If they can't be
//! read or were changed without approval, everything stops.

use std::collections::{BTreeSet, HashMap};
use std::net::IpAddr;
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::TransportAddr;
use iroh::endpoint::{Connection, Incoming};
use iroh::{Endpoint, EndpointId, RelayUrl};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};

use crate::approval::{Owner, Signed};
use crate::computers::{self, Lists};
use crate::inbox::{self, MAX_SESSIONS, ReceivedStatus};
use crate::links::{Links, Listing};
use crate::models::lend::{Lender, Working, keep_working};
use crate::models::{self, ModelSettings, Offer};
use crate::network::{Network, own_address, receive, send};
use crate::notes::{self, Message, OutgoingNote};
use crate::projects::{Projects, Sees};
use crate::repo;
use crate::runner;
use crate::scan::PrivateWords;
use crate::sessions;
use crate::settings::{KeyChange, People, Settings};
use crate::status::{Outcome, OutgoingStatus, prepare};
use crate::store::Store;
use crate::tasks::{self, Shown};
use crate::version::{self, Version};
use crate::web;

pub const PROTOCOL: &[u8] = b"thisbe/status/1";
/// Separate, so that long notes never hold up a status and older versions can still share theirs. The
/// first version did not know freely shared notes.
pub const NOTES_PROTOCOL: &[u8] = b"thisbe/notes/2";
/// Only used by machines that know about tasks; others refuse the connection.
pub const TASKS_PROTOCOL: &[u8] = b"thisbe/tasks/1";
/// One connection for each request to a shared model.
pub const MODELS_PROTOCOL: &[u8] = b"thisbe/models/1";
const MAX_MESSAGE: usize = 512 * 1024;
const MAX_NOTE_MESSAGE: usize = 128 * 1024;
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// Git is asked for the branch and ignored files this often, even if nothing else changed.
const FULL_CHECK: Duration = Duration::from_secs(15);
const HEARTBEAT: Duration = Duration::from_secs(60);
/// The least time between two messages on one connection, for sending and for receiving.
const SEND_GAP: Duration = Duration::from_secs(2);
const RECEIVE_GAP: Duration = Duration::from_millis(500);
const NOTE_RECEIVE_GAP: Duration = Duration::from_millis(20);
const PATIENCE: Duration = Duration::from_secs(20);
const MAX_HANDSHAKES: usize = 16;
const REPO_CHECK: Duration = Duration::from_secs(5 * 60);
const REPO_GAP: Duration = Duration::from_secs(5);

#[derive(Serialize)]
struct Outgoing {
    version: &'static Version,
    sessions: Vec<OutgoingStatus>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    models: Vec<Offer>,
    /// The person's other computers.
    #[serde(skip_serializing_if = "Option::is_none")]
    computers: Option<Signed>,
    /// For the person's own computers, so that they can have the same approval password.
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<Owner>,
    /// For the person's own computers: the tasks on this one, if that changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    tasks: Option<Vec<Shown>>,
    /// For the person's own computers: where this one is in its network, also if they only meet through a relay.
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<IpAddr>,
    /// What the shared projects are called here.
    projects: Vec<Listing>,
}

#[derive(Deserialize)]
struct IncomingMessage {
    /// Missing from the first builds.
    #[serde(default)]
    version: Option<Version>,
    sessions: Vec<ReceivedStatus>,
    #[serde(default)]
    models: Vec<Offer>,
    #[serde(default)]
    computers: Option<Signed>,
    #[serde(default)]
    owner: Option<Owner>,
    /// Read later, so that something new in it doesn't stop the rest.
    #[serde(default)]
    tasks: Option<serde_json::Value>,
    #[serde(default)]
    address: Option<IpAddr>,
    #[serde(default)]
    projects: Vec<Listing>,
}

/// What may be sent right now, and to whom.
#[derive(Clone, Default)]
pub(crate) struct Current {
    /// Goes up when something other than a time changed.
    version: u64,
    pub people: People,
    pub projects: Projects,
    pub links: Links,
    private_words: PrivateWords,
    pub models: ModelSettings,
    /// Whether the use of this computer's models is paused.
    pub paused: bool,
    /// The models of this computer's owner that work now.
    pub working: BTreeSet<String>,
    sessions: Vec<OutgoingStatus>,
    notes: Arc<Vec<OutgoingNote>>,
    tasks: Vec<(EndpointId, tasks::Message)>,
    /// The tasks here, for the person's other computers.
    overview: Vec<Shown>,
    key_changes: Vec<KeyChange>,
    lists: Option<Lists>,
    owner: Option<Owner>,
    relay: Option<RelayUrl>,
    notes_repo: Option<String>,
}

pub fn is_running(store: &Store) -> Result<bool> {
    Ok(store.try_lock("daemon")?.is_none())
}

/// Runs until `stop` finishes. Only one can run per folder.
pub async fn run(store: Store, network: Network, stop: impl Future<Output = ()>) -> Result<()> {
    let Some(_lock) = store.try_lock("daemon")? else {
        bail!("Thisbe is already running")
    };
    let mut stop = pin!(stop);
    // One page all the way through, so that setting up in it doesn't cut the connection.
    let mut page = pin!(web::serve(store.clone(), network.clone()));
    if !store.is_set_up() {
        let set_up = async {
            while !store.is_set_up() {
                sleep(LOOK_AGAIN).await;
            }
        };
        tokio::select! {
            () = &mut stop => return Ok(()),
            () = &mut page => {}
            () = set_up => {}
        }
    }
    let settings = store.settings()?;
    tidy_all(&store, &settings)?;
    let first = Current {
        relay: settings.relay,
        ..Current::default()
    };
    let (publish, current) = watch::channel(Arc::new(first));
    let open = Mutex::new(None);
    let working = Working::default();
    let result = tokio::select! {
        () = &mut stop => Ok(()),
        result = keep_current(store.clone(), publish, working.clone()) => result,
        () = keep_working(working.clone(), current.clone()) => Ok(()),
        result = share(&store, &network, &open, current.clone()) => result,
        () = sync_with_repo(store.clone(), current.clone()) => Ok(()),
        () = runner::run(store.clone()) => Ok(()),
        () = &mut page => Ok(()),
    };
    let endpoint = open.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(endpoint) = endpoint {
        Endpoint::close(&endpoint).await;
    }
    result
}

/// Sends and receives, and starts again when the person chooses another relay.
async fn share(
    store: &Store,
    network: &Network,
    open: &Mutex<Option<Endpoint>>,
    mut current: watch::Receiver<Arc<Current>>,
) -> Result<()> {
    loop {
        let relay = current.borrow().relay.clone();
        let network = network.with_relay(relay.clone());
        let endpoint = network
            .endpoint(
                store.machine_key()?,
                &[PROTOCOL, NOTES_PROTOCOL, TASKS_PROTOCOL, MODELS_PROTOCOL],
            )
            .await?;
        *open.lock().unwrap_or_else(PoisonError::into_inner) = Some(endpoint.clone());
        tokio::select! {
            () = send_to_everyone(endpoint.clone(), current.clone()) => return Ok(()),
            () = accept_everyone(store.clone(), endpoint.clone(), current.clone()) => return Ok(()),
            () = models::borrow::serve(store.clone(), endpoint.clone(), current.clone()) => return Ok(()),
            changed = async { current.wait_for(|c| c.relay != relay).await.map(drop) } => changed?,
        }
        endpoint.close().await;
    }
}

async fn keep_current(store: Store, publish: watch::Sender<Arc<Current>>, working: Working) -> Result<()> {
    let mut last_check: Check = None;
    let mut last_content = String::new();
    let mut last_error = String::new();
    let mut last_tidy = Instant::now();
    loop {
        let store = store.clone();
        let previous = last_check.take();
        let tidy = last_tidy.elapsed() > Duration::from_secs(3600);
        let working = working.lock().unwrap_or_else(PoisonError::into_inner).clone();
        // Reading files and running git would block the network tasks.
        let (check, result) =
            tokio::task::spawn_blocking(move || look(&store, previous, tidy, working)).await?;
        last_check = check;
        if tidy {
            last_tidy = Instant::now();
        }
        match result {
            Ok(None) => {}
            Ok(Some(shareable)) => {
                last_error.clear();
                let content = without_times(&shareable)?;
                let version = publish.borrow().version + u64::from(content != last_content);
                last_content = content;
                publish.send_replace(Arc::new(Current { version, ..shareable }));
            }
            Err(error) => {
                let error = format!("{error:#}");
                if error != last_error {
                    eprintln!("Sharing is stopped: {error}");
                    last_error = error;
                }
                last_content.clear();
                let version = publish.borrow().version + 1;
                let relay = publish.borrow().relay.clone();
                publish.send_replace(Arc::new(Current {
                    version,
                    relay,
                    ..Current::default()
                }));
            }
        }
        sleep(LOOK_AGAIN).await;
    }
}

/// What was seen at the last check, to avoid repeating work.
struct Seen {
    at: Instant,
    everything: String,
    /// The settings and the time of the last change to a note.
    for_notes: String,
    notes: Arc<Vec<OutgoingNote>>,
}

type Check = Option<Seen>;

/// Deletes what is too old, or from people who are no longer connected.
pub fn tidy_all(store: &Store, settings: &Settings) -> Result<()> {
    inbox::tidy(store, settings)?;
    notes::tidy(store, settings)?;
    tasks::tidy(store, settings)
}

/// Works out what may be sent, or `None` if nothing can have changed since the last check.
fn look(
    store: &Store,
    previous: Check,
    tidy: bool,
    working: BTreeSet<String>,
) -> (Check, Result<Option<Current>>) {
    let read = || -> Result<_> { Ok((store.owner()?, store.settings()?, sessions::reports(store)?)) };
    let (owner, settings, reports) = match read() {
        Ok(read) => read,
        Err(error) => return (None, Err(error)),
    };
    if tidy && let Err(error) = tidy_all(store, &settings) {
        eprintln!("Could not delete old data: {error:#}");
    }
    let for_notes = format!("{settings:?}{:?}", notes::last_change(store));
    let paused = models::is_paused(store);
    let everything = format!(
        "{for_notes}{reports:?}{:?}{paused}{working:?}",
        tasks::last_change(store)
    );
    if let Some(seen) = &previous
        && seen.everything == everything
        && seen.at.elapsed() < FULL_CHECK
    {
        return (previous, Ok(None));
    }
    let notes = match previous {
        Some(seen) if seen.for_notes == for_notes => seen.notes,
        _ => match notes::outgoing(store, &settings) {
            Ok(notes) => Arc::new(notes),
            Err(error) => return (None, Err(error)),
        },
    };
    let tasks = match tasks::outgoing(store, &settings) {
        Ok(tasks) => tasks,
        Err(error) => return (None, Err(error)),
    };
    let overview = if settings.people.iter().any(|person| person.mine) {
        tasks::overview(store, &settings)
    } else {
        Ok(Vec::new())
    };
    let overview = match overview {
        Ok(overview) => overview,
        Err(error) => return (None, Err(error)),
    };
    let current = Current {
        version: 0,
        tasks,
        overview,
        sessions: shareable(&settings, &reports),
        people: settings.people,
        projects: settings.projects,
        links: settings.links,
        private_words: settings.private_words,
        models: settings.models,
        paused,
        working,
        notes: notes.clone(),
        key_changes: settings.key_changes,
        lists: settings.lists,
        owner: Some(owner),
        relay: settings.relay,
        notes_repo: settings.notes_repo,
    };
    let seen = Seen {
        at: Instant::now(),
        everything,
        for_notes,
        notes,
    };
    (Some(seen), Ok(Some(current)))
}

fn shareable(settings: &Settings, reports: &[crate::status::Report]) -> Vec<OutgoingStatus> {
    let ready = reports
        .iter()
        .filter_map(|report| match prepare(settings, report) {
            Ok(Outcome::Ready { status, .. }) => Some(status),
            // `thisbe status` shows the person why a session is blocked.
            Ok(Outcome::NotShared | Outcome::Blocked(_)) | Err(_) => None,
        });
    ready.take(MAX_SESSIONS).collect()
}

fn without_times(current: &Current) -> Result<String> {
    let mut value = serde_json::to_value(&current.sessions)?;
    for session in value.as_array_mut().into_iter().flatten() {
        session["updated_at"] = 0.into();
    }
    Ok(format!(
        "{:?}{:?}{:?}{:?}{}{:?}{:?}{value}",
        current.people,
        current.lists,
        current.projects,
        current.models,
        current.paused,
        current.working,
        current.overview
    ))
}

/// Syncs notes through the person's git repository, if they chose one.
async fn sync_with_repo(store: Store, mut current: watch::Receiver<Arc<Current>>) {
    let mut already_read = repo::AlreadyRead::new();
    let mut last_problem = None;
    loop {
        let now = current.borrow_and_update().clone();
        if now.notes_repo.is_some() {
            let result = repo::sync(&store, &mut already_read).await;
            let problem = result.as_ref().err().map(|error| format!("{error:#}"));
            if problem != last_problem {
                match &problem {
                    Some(problem) => eprintln!("Could not sync with the notes repository: {problem}"),
                    None => eprintln!("Syncing with the notes repository again"),
                }
                last_problem = problem;
            }
            if let Err(error) = repo::save_last_sync(&store, &result) {
                eprintln!("Could not save the result of the last sync: {error:#}");
            }
        }
        sleep(REPO_GAP).await;
        let news = current.wait_for(|c| {
            c.notes_repo != now.notes_repo || c.people != now.people || !Arc::ptr_eq(&c.notes, &now.notes)
        });
        if let Ok(Err(_)) = timeout(REPO_CHECK, news).await {
            return;
        }
    }
}

async fn send_to_everyone(endpoint: Endpoint, mut current: watch::Receiver<Arc<Current>>) {
    let mut tasks = JoinSet::new();
    let mut running: HashMap<(EndpointId, &[u8]), tokio::task::AbortHandle> = HashMap::new();
    loop {
        let people = current.borrow_and_update().people.clone();
        running.retain(|_, task| !task.is_finished());
        for person in people.iter() {
            for protocol in [PROTOCOL, NOTES_PROTOCOL, TASKS_PROTOCOL] {
                running.entry((person.machine, protocol)).or_insert_with(|| {
                    tasks.spawn(send_to(
                        endpoint.clone(),
                        person.machine,
                        protocol,
                        current.clone(),
                    ))
                });
            }
        }
        while tasks.try_join_next().is_some() {}
        if current.changed().await.is_err() {
            return;
        }
    }
}

/// Keeps one machine up to date for as long as it is connected to this one in the settings.
async fn send_to(
    endpoint: Endpoint,
    machine: EndpointId,
    protocol: &'static [u8],
    mut current: watch::Receiver<Arc<Current>>,
) {
    let mut pause = Duration::from_secs(5);
    while is_connected(&current, &machine) {
        if protocol == NOTES_PROTOCOL {
            // No need for a connection until there is something to send. A new approval key is, even without
            // notes: the lists of computers are signed with it.
            let ready = |c: &Arc<Current>| {
                !c.key_changes.is_empty()
                    || c.notes.iter().any(|note| note.is_for(&machine))
                    || c.people.with_machine(&machine).is_none()
            };
            if current.wait_for(ready).await.is_err() {
                return;
            }
        }
        if protocol == TASKS_PROTOCOL {
            let ready = |c: &Arc<Current>| {
                c.tasks.iter().any(|(to, _)| *to == machine) || c.people.with_machine(&machine).is_none()
            };
            if current.wait_for(ready).await.is_err() {
                return;
            }
        }
        if let Ok(Ok(connection)) = timeout(PATIENCE, endpoint.connect(machine, protocol)).await {
            let started = Instant::now();
            let _ = match protocol {
                TASKS_PROTOCOL => send_tasks(&connection, &machine, &mut current).await,
                NOTES_PROTOCOL => send_notes(&connection, &machine, &mut current).await,
                _ => send_updates(&connection, &machine, &mut current).await,
            };
            connection.close(0u32.into(), b"");
            if started.elapsed() > HEARTBEAT {
                pause = Duration::from_secs(5);
            }
        }
        sleep(pause).await;
        pause = (pause * 2).min(Duration::from_secs(60));
    }
}

async fn send_updates(
    connection: &Connection,
    machine: &EndpointId,
    current: &mut watch::Receiver<Arc<Current>>,
) -> Result<()> {
    let mut shown = None;
    loop {
        let now = current.borrow_and_update().clone();
        // Checked for every message, right before sending.
        let Some(person) = now.people.with_machine(machine) else {
            return Ok(());
        };
        let sees = |project: &str| now.projects.sees(person, project);
        let mut overview = now.overview.clone();
        overview.retain(|one| sees(&one.project) != Sees::Nothing);
        let overview = Some(overview).filter(|all| person.mine && shown.as_ref() != Some(all));
        let mut sessions = now.sessions.clone();
        sessions.retain(|one| sees(one.project()) == Sees::Everything);
        let mut message = Outgoing {
            tasks: overview.clone(),
            version: version::this(),
            sessions,
            models: models::offers(&now.models, &now.projects, person, now.paused, &now.working),
            computers: now.lists.as_ref().map(|lists| lists.for_person(person).clone()),
            owner: now.owner.clone().filter(|_| person.mine),
            address: person.mine.then(own_address).flatten(),
            projects: now.projects.listed_for(person, &now.private_words),
        };
        while serde_json::to_vec(&message)?.len() > MAX_MESSAGE {
            // The oldest task goes first.
            if message.tasks.as_mut().and_then(Vec::pop).is_none() {
                message.sessions.pop();
            }
        }
        let mut stream = timeout(PATIENCE, connection.open_uni()).await??;
        timeout(PATIENCE, send(&mut stream, &message)).await??;
        stream.finish()?;
        shown = overview.or(shown);

        let sent = Instant::now();
        let news = current.wait_for(|c| c.version != now.version);
        tokio::select! {
            _ = timeout(HEARTBEAT, news) => {}
            _ = connection.closed() => return Ok(()),
        }
        sleep(SEND_GAP.saturating_sub(sent.elapsed())).await;
    }
}

/// Sends every note once per connection, so nothing is missed while a machine was off.
async fn send_notes(
    connection: &Connection,
    machine: &EndpointId,
    current: &mut watch::Receiver<Arc<Current>>,
) -> Result<()> {
    let mut sent: HashMap<String, Signed> = HashMap::new();
    let mut sent_keys = Vec::new();
    loop {
        let now = current.borrow_and_update().clone();
        if now.people.with_machine(machine).is_none() {
            return Ok(());
        }
        if now.key_changes != sent_keys {
            send_note(connection, &Message::KeyChanges(now.key_changes.clone())).await?;
            sent_keys = now.key_changes.clone();
        }
        for note in now.notes.iter().filter(|note| note.is_for(machine)) {
            // Something may just have been removed, so look again before every note.
            if current.has_changed()? {
                break;
            }
            if sent.get(note.id()) != Some(note.signed()) {
                send_note(connection, &Message::Note(note.signed().clone())).await?;
                sent.insert(note.id().to_owned(), note.signed().clone());
            }
        }
        tokio::select! {
            changed = current.changed() => changed?,
            _ = connection.closed() => return Ok(()),
        }
    }
}

/// Sends each task and how it goes once per connection, and again when it changes.
async fn send_tasks(
    connection: &Connection,
    machine: &EndpointId,
    current: &mut watch::Receiver<Arc<Current>>,
) -> Result<()> {
    let mut sent: HashMap<String, tasks::Message> = HashMap::new();
    loop {
        let now = current.borrow_and_update().clone();
        if now.people.with_machine(machine).is_none() {
            return Ok(());
        }
        let keys = tasks::Message::KeyChanges(now.key_changes.clone());
        let keys = (!now.key_changes.is_empty()).then_some(&keys);
        let theirs = now.tasks.iter().filter(|(to, _)| to == machine);
        for message in keys.into_iter().chain(theirs.map(|(_, message)| message)) {
            if current.has_changed()? {
                break;
            }
            if sent.get(&message.key()) != Some(message) {
                send_note(connection, message).await?;
                sent.insert(message.key(), message.clone());
            }
        }
        tokio::select! {
            changed = current.changed() => changed?,
            _ = connection.closed() => return Ok(()),
        }
    }
}

async fn send_note(connection: &Connection, message: &impl Serialize) -> Result<()> {
    let mut stream = timeout(PATIENCE, connection.open_uni()).await??;
    timeout(PATIENCE, send(&mut stream, message)).await??;
    stream.finish()?;
    Ok(())
}

/// The open connection from each machine for each protocol.
type Open = Arc<Mutex<HashMap<(EndpointId, Vec<u8>), Connection>>>;

async fn accept_everyone(store: Store, endpoint: Endpoint, current: watch::Receiver<Arc<Current>>) {
    let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
    let open = Open::default();
    let lender = Arc::new(Lender::new(store.clone(), current.clone()));
    let mut tasks = JoinSet::new();
    while let Some(incoming) = endpoint.accept().await {
        while tasks.try_join_next().is_some() {}
        let Ok(permit) = handshakes.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let (store, current, open) = (store.clone(), current.clone(), open.clone());
        let lender = lender.clone();
        tasks.spawn(async move {
            let accepted = accept(incoming, &current).await;
            drop(permit);
            if let Ok(connection) = accepted {
                if connection.alpn() == MODELS_PROTOCOL {
                    let result = lender.answer(&connection).await;
                    connection.close(u32::from(result.is_err()).into(), b"");
                    return;
                }
                let key = (connection.remote_id(), connection.alpn().to_vec());
                let connections = || open.lock().unwrap_or_else(PoisonError::into_inner);
                // The limits on messages are per connection, so a new one replaces the old one.
                let old = connections().insert(key.clone(), connection.clone());
                if let Some(old) = old {
                    old.close(0u32.into(), b"replaced");
                }
                let result = receive_updates(&store, &connection, current).await;
                connection.close(u32::from(result.is_err()).into(), b"");
                let mut connections = connections();
                if connections
                    .get(&key)
                    .is_some_and(|now| now.stable_id() == connection.stable_id())
                {
                    connections.remove(&key);
                }
            }
        });
    }
}

/// Completes the handshake, which proves who is calling, and turns away anyone not connected.
async fn accept(incoming: Incoming, current: &watch::Receiver<Arc<Current>>) -> Result<Connection> {
    let connection = timeout(PATIENCE, incoming).await.context("too slow")??;
    if !is_connected(current, &connection.remote_id()) {
        connection.close(1u32.into(), b"not connected");
        bail!("unknown machine");
    }
    // One message at a time, and no other kind of stream.
    let asks = connection.alpn() == MODELS_PROTOCOL;
    connection.set_max_concurrent_uni_streams(u32::from(!asks).into());
    connection.set_max_concurrent_bi_streams(u32::from(asks).into());
    Ok(connection)
}

async fn receive_updates(
    store: &Store,
    connection: &Connection,
    mut current: watch::Receiver<Arc<Current>>,
) -> Result<()> {
    let machine = connection.remote_id();
    loop {
        let mut stream = tokio::select! {
            stream = connection.accept_uni() => stream?,
            _ = current.wait_for(|c| c.people.with_machine(&machine).is_none()) => return Ok(()),
        };
        let gap = if connection.alpn() == NOTES_PROTOCOL {
            let message: Message = receive(&mut stream, MAX_NOTE_MESSAGE, PATIENCE).await?;
            let Some(person) = current.borrow().people.with_machine(&machine).cloned() else {
                return Ok(());
            };
            let store = store.clone();
            tokio::task::spawn_blocking(move || notes::receive(&store, &person, message)).await??;
            NOTE_RECEIVE_GAP
        } else if connection.alpn() == TASKS_PROTOCOL {
            let message: tasks::Message = receive(&mut stream, MAX_NOTE_MESSAGE, PATIENCE).await?;
            let Some(person) = current.borrow().people.with_machine(&machine).cloned() else {
                return Ok(());
            };
            let store = store.clone();
            tokio::task::spawn_blocking(move || tasks::receive(&store, &person, message)).await??;
            NOTE_RECEIVE_GAP
        } else {
            let message: IncomingMessage = receive(&mut stream, MAX_MESSAGE, PATIENCE).await?;
            let Some(person) = current.borrow().people.with_machine(&machine).cloned() else {
                return Ok(());
            };
            let store = store.clone();
            let mut addresses: Vec<_> = (connection.paths().iter())
                .filter_map(|path| match path.remote_addr() {
                    TransportAddr::Ip(address) => Some(address.ip().to_canonical()),
                    _ => None,
                })
                .chain(message.address.map(|address| address.to_canonical()))
                .filter(|_| person.mine)
                .collect();
            addresses.sort_unstable();
            addresses.dedup();
            tokio::task::spawn_blocking(move || {
                // Two connections from one machine must not mix their writes.
                let _lock = store.lock(inbox::LOCK)?;
                // It comes again every minute, for example when a new approval key is known here.
                if let Some(list) = &message.computers
                    && let Err(error) = computers::receive(&store, &person, list)
                {
                    eprintln!("Ignored a list of computers from {:?}: {error:#}", person.name);
                }
                if person.mine
                    && let Some(owner) = &message.owner
                {
                    computers::receive_owner(&store, &person, owner)?;
                }
                if let Some(all) = message.tasks
                    && let Err(error) = tasks::receive_overview(&store, &person, all)
                {
                    eprintln!("Ignored the tasks on {:?}: {error:#}", person.name);
                }
                inbox::save(
                    &store,
                    &machine,
                    message.version,
                    message.sessions,
                    message.models,
                )?;
                inbox::save_addresses(&store, &machine, addresses)?;
                inbox::save_projects(&store, &machine, message.projects)
            })
            .await??;
            RECEIVE_GAP
        };
        sleep(gap).await;
    }
}

fn is_connected(current: &watch::Receiver<Arc<Current>>, machine: &EndpointId) -> bool {
    current.borrow().people.with_machine(machine).is_some()
}
