//! The background program: sends this machine's status to connected people and receives theirs.
//!
//! Each machine connects to every other one and sends over its own connection. The settings are read
//! again every second, so removing a person or project takes effect without a restart. If they can't be
//! read or were changed without approval, everything stops.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::endpoint::{Connection, Incoming};
use iroh::{Endpoint, EndpointId};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout};

use crate::inbox::{self, MAX_SESSIONS, ReceivedStatus};
use crate::network::{Network, receive, send};
use crate::sessions;
use crate::settings::{People, Settings};
use crate::status::{Outcome, OutgoingStatus, prepare};
use crate::store::Store;

pub const PROTOCOL: &[u8] = b"thisbe/status/1";
const MAX_MESSAGE: usize = 512 * 1024;
const LOOK_AGAIN: Duration = Duration::from_secs(1);
/// Git is asked for the branch and ignored files this often, even if nothing else changed.
const FULL_CHECK: Duration = Duration::from_secs(15);
const HEARTBEAT: Duration = Duration::from_secs(60);
/// The least time between two messages on one connection, for sending and for receiving.
const SEND_GAP: Duration = Duration::from_secs(2);
const RECEIVE_GAP: Duration = Duration::from_millis(500);
const PATIENCE: Duration = Duration::from_secs(20);
const MAX_HANDSHAKES: usize = 16;

#[derive(Serialize)]
struct Outgoing {
    sessions: Vec<OutgoingStatus>,
}

#[derive(Deserialize)]
struct IncomingMessage {
    sessions: Vec<ReceivedStatus>,
}

/// What may be sent right now, and to whom.
#[derive(Clone, Default)]
struct Current {
    /// Goes up when something other than a time changed.
    version: u64,
    people: People,
    sessions: Vec<OutgoingStatus>,
}

pub fn is_running(store: &Store) -> Result<bool> {
    Ok(store.try_lock("daemon")?.is_none())
}

/// Runs until `stop` finishes. Only one can run per folder.
pub async fn run(store: Store, network: Network, stop: impl Future<Output = ()>) -> Result<()> {
    let Some(_lock) = store.try_lock("daemon")? else {
        bail!("Thisbe is already running")
    };
    inbox::tidy(&store, &store.settings()?)?;
    let endpoint = network.endpoint(store.machine_key()?, PROTOCOL).await?;
    let (publish, current) = watch::channel(Arc::new(Current::default()));
    let result = tokio::select! {
        () = stop => Ok(()),
        result = keep_current(store.clone(), publish) => result,
        () = send_to_everyone(endpoint.clone(), current.clone()) => Ok(()),
        () = accept_everyone(store, endpoint.clone(), current) => Ok(()),
    };
    endpoint.close().await;
    result
}

async fn keep_current(store: Store, publish: watch::Sender<Arc<Current>>) -> Result<()> {
    let mut last_check: Option<(Instant, String)> = None;
    let mut last_content = String::new();
    let mut last_error = String::new();
    let mut last_tidy = Instant::now();
    loop {
        let store = store.clone();
        let previous = last_check.take();
        let tidy = last_tidy.elapsed() > Duration::from_secs(3600);
        // Reading files and running git would block the network tasks.
        let (check, result) = tokio::task::spawn_blocking(move || look(&store, previous, tidy)).await?;
        last_check = check;
        if tidy {
            last_tidy = Instant::now();
        }
        match result {
            Ok(None) => {}
            Ok(Some((people, sessions))) => {
                last_error.clear();
                let content = without_times(&people, &sessions)?;
                let version = publish.borrow().version + u64::from(content != last_content);
                last_content = content;
                publish.send_replace(Arc::new(Current {
                    version,
                    people,
                    sessions,
                }));
            }
            Err(error) => {
                let error = format!("{error:#}");
                if error != last_error {
                    eprintln!("Sharing is stopped: {error}");
                    last_error = error;
                }
                last_content.clear();
                let version = publish.borrow().version + 1;
                publish.send_replace(Arc::new(Current {
                    version,
                    ..Current::default()
                }));
            }
        }
        sleep(LOOK_AGAIN).await;
    }
}

type Check = Option<(Instant, String)>;
type Shareable = Option<(People, Vec<OutgoingStatus>)>;

/// Works out what may be sent, or `None` if nothing can have changed since the last check.
fn look(store: &Store, previous: Check, tidy: bool) -> (Check, Result<Shareable>) {
    let read = || -> Result<_> { Ok((store.settings()?, sessions::reports(store)?)) };
    let (settings, reports) = match read() {
        Ok(read) => read,
        Err(error) => return (None, Err(error)),
    };
    if tidy && let Err(error) = inbox::tidy(store, &settings) {
        eprintln!("Could not delete old statuses: {error:#}");
    }
    let seen = format!("{settings:?}{reports:?}");
    if let Some((at, before)) = previous
        && before == seen
        && at.elapsed() < FULL_CHECK
    {
        return (Some((at, seen)), Ok(None));
    }
    let sessions = shareable(&settings, &reports);
    (
        Some((Instant::now(), seen)),
        Ok(Some((settings.people, sessions))),
    )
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

fn without_times(people: &People, sessions: &[OutgoingStatus]) -> Result<String> {
    let mut value = serde_json::to_value(sessions)?;
    for session in value.as_array_mut().into_iter().flatten() {
        session["updated_at"] = 0.into();
    }
    Ok(format!("{people:?}{value}"))
}

async fn send_to_everyone(endpoint: Endpoint, mut current: watch::Receiver<Arc<Current>>) {
    let mut tasks = JoinSet::new();
    let mut running: HashMap<EndpointId, tokio::task::AbortHandle> = HashMap::new();
    loop {
        let people = current.borrow_and_update().people.clone();
        running.retain(|_, task| !task.is_finished());
        for person in people.iter() {
            running
                .entry(person.machine)
                .or_insert_with(|| tasks.spawn(send_to(endpoint.clone(), person.machine, current.clone())));
        }
        while tasks.try_join_next().is_some() {}
        if current.changed().await.is_err() {
            return;
        }
    }
}

/// Keeps one machine up to date for as long as it is connected to this one in the settings.
async fn send_to(endpoint: Endpoint, machine: EndpointId, mut current: watch::Receiver<Arc<Current>>) {
    let mut pause = Duration::from_secs(5);
    while is_connected(&current, &machine) {
        if let Ok(Ok(connection)) = timeout(PATIENCE, endpoint.connect(machine, PROTOCOL)).await {
            let started = Instant::now();
            let _ = send_updates(&connection, &machine, &mut current).await;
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
    loop {
        let now = current.borrow_and_update().clone();
        // Checked for every message, right before sending.
        if now.people.with_machine(machine).is_none() {
            return Ok(());
        }
        let mut message = Outgoing {
            sessions: now.sessions.clone(),
        };
        while serde_json::to_vec(&message)?.len() > MAX_MESSAGE {
            message.sessions.pop();
        }
        let mut stream = timeout(PATIENCE, connection.open_uni()).await??;
        timeout(PATIENCE, send(&mut stream, &message)).await??;
        stream.finish()?;

        let sent = Instant::now();
        let news = current.wait_for(|c| c.version != now.version);
        tokio::select! {
            _ = timeout(HEARTBEAT, news) => {}
            _ = connection.closed() => return Ok(()),
        }
        sleep(SEND_GAP.saturating_sub(sent.elapsed())).await;
    }
}

async fn accept_everyone(store: Store, endpoint: Endpoint, current: watch::Receiver<Arc<Current>>) {
    let handshakes = Arc::new(Semaphore::new(MAX_HANDSHAKES));
    let mut tasks = JoinSet::new();
    while let Some(incoming) = endpoint.accept().await {
        while tasks.try_join_next().is_some() {}
        let Ok(permit) = handshakes.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let (store, current) = (store.clone(), current.clone());
        tasks.spawn(async move {
            let accepted = accept(incoming, &current).await;
            drop(permit);
            if let Ok(connection) = accepted {
                let result = receive_updates(&store, &connection, current).await;
                connection.close(u32::from(result.is_err()).into(), b"");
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
    connection.set_max_concurrent_uni_streams(1u32.into());
    connection.set_max_concurrent_bi_streams(0u32.into());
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
        let message: IncomingMessage = receive(&mut stream, MAX_MESSAGE, PATIENCE).await?;
        if !is_connected(&current, &machine) {
            return Ok(());
        }
        let store = store.clone();
        tokio::task::spawn_blocking(move || {
            // Two connections from one machine must not mix their writes.
            let _lock = store.lock("inbox")?;
            inbox::save(&store, &machine, message.sessions)
        })
        .await??;
        sleep(RECEIVE_GAP).await;
    }
}

fn is_connected(current: &watch::Receiver<Arc<Current>>, machine: &EndpointId) -> bool {
    current.borrow().people.with_machine(machine).is_some()
}
