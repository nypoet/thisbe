//! The owner's side: passes requests from other people on to this computer's Murmur.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use http_body_util::BodyExt;
use iroh::EndpointId;
use iroh::endpoint::{Connection, SendStream};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Serialize;
use tokio::sync::{Semaphore, watch};
use tokio::time::{sleep, timeout};

use super::{
    Ask, Lend, MAX_REQUEST, Offer, PrivateRequest, Refusal, Reply, State, ask_murmur, count, own_models,
    request, uncount, used_today,
};
use crate::daemon::Current;
use crate::inbox;
use crate::network::{receive, send};
use crate::projects::PRIVATE;
use crate::settings::Person;
use crate::store::{Store, now};

const PATIENCE: Duration = Duration::from_secs(60);
/// A model may first have to be loaded.
const LONGEST: Duration = Duration::from_secs(15 * 60);
const LOOK_AGAIN: Duration = Duration::from_secs(15);
/// Murmur decides whether its owner needs the computer. This only keeps others from piling up.
const MAX_AT_ONCE: usize = 2;
const MAX_WAITING: usize = 8;

/// The models that work now, shared with the part that tells others.
pub(crate) type Working = Arc<Mutex<BTreeSet<String>>>;

pub(crate) struct Lender {
    pub store: Store,
    pub current: watch::Receiver<Arc<Current>>,
    waiting: Semaphore,
    running: Semaphore,
}

/// The owner's local view. Never include another person's offers, session data or machine key.
#[derive(Serialize)]
pub(crate) struct Presence {
    person: String,
    connected_at: u64,
    last_seen: u64,
    grants: Vec<Offer>,
}

/// The signed settings establish permission. The last verified heartbeat establishes presence.
/// Neither an idle permission nor an active model request alone establishes both.
pub(crate) fn presence(store: &Store, current: &Current) -> Result<Vec<Presence>> {
    let mut peers = Vec::new();
    let used = if current.models.lend.iter().any(|l| l.per_day > 0) {
        used_today(store)?
    } else {
        Vec::new()
    };
    for person in current.people.iter() {
        let mut grants = Vec::new();
        for lent in &current.models.lend {
            if lent.machine != person.machine || !is_open_to(current, &lent.project) {
                continue;
            }
            let paused = current.paused || !lent.is_open();
            let exhausted = lent.per_day > 0
                && used
                    .iter()
                    .filter(|u| u.lent && u.machine == lent.machine && u.project == lent.project)
                    .map(|u| u.requests)
                    .sum::<usize>()
                    >= lent.per_day;
            for model in &lent.models {
                let state = match () {
                    () if paused => State::Paused,
                    () if exhausted || !current.working.contains(model) => State::Unavailable,
                    () => State::Ready,
                };
                grants.push(Offer {
                    // Shown to the owner as it is.
                    project: match &*lent.project {
                        PRIVATE => "private projects".into(),
                        name => name.to_owned(),
                    },
                    model: model.clone(),
                    state,
                });
            }
        }
        if grants.is_empty() {
            continue;
        }
        let latest = inbox::latest(store, &person.machine)?;
        if let Some(connected_at) = latest.online_since(now()) {
            peers.push(Presence {
                person: person.name.clone(),
                connected_at,
                last_seen: latest.last_seen,
                grants,
            });
        }
    }
    Ok(peers)
}

/// Asks Murmur which models work, but only while some are shared.
pub(crate) async fn keep_working(working: Working, mut current: watch::Receiver<Arc<Current>>) {
    loop {
        let models = current.borrow_and_update().models.clone();
        let found = match models.lend.is_empty() {
            true => BTreeSet::new(),
            false => own_models(models.port()).await.unwrap_or_default(),
        };
        *working.lock().unwrap_or_else(PoisonError::into_inner) = found;
        let changed = current.wait_for(|now| now.models != models);
        if let Ok(Err(_)) = timeout(LOOK_AGAIN, changed).await {
            return;
        }
    }
}

/// Projects that aren't shared are allowed as such, so they need no project here.
fn is_open_to(now: &Current, project: &String) -> bool {
    project == PRIVATE || now.projects.contains(project)
}

/// Checked again while the request is running and just before it goes to Murmur.
fn permission<'a>(
    now: &'a Current,
    machine: &EndpointId,
    ask: &Ask,
) -> Result<(&'a Person, &'a Lend), Refusal> {
    let person = now.people.with_machine(machine).ok_or(Refusal::ProjectOff)?;
    let lent = now
        .models
        .lent(machine, &ask.project)
        .ok_or(Refusal::ProjectOff)?;
    if !is_open_to(now, &ask.project) {
        Err(Refusal::ProjectOff)
    } else if !lent.models.contains(ask.model()) {
        Err(Refusal::ModelOff)
    } else if now.paused {
        Err(Refusal::Paused)
    } else if !lent.is_open() {
        Err(Refusal::OutsideHours)
    } else {
        Ok((person, lent))
    }
}

impl Lender {
    pub fn new(store: Store, current: watch::Receiver<Arc<Current>>) -> Self {
        Lender {
            store,
            current,
            waiting: Semaphore::new(MAX_WAITING),
            running: Semaphore::new(MAX_AT_ONCE),
        }
    }

    /// Answers one request. The connection is only for that, so closing it cancels the request.
    pub async fn answer(&self, connection: &Connection) -> Result<()> {
        let _permit = self.waiting.try_acquire().context("too many requests")?;
        let (mut answer, mut question) = timeout(PATIENCE, connection.accept_bi()).await??;
        let mut ask: Ask = receive(&mut question, MAX_REQUEST, PATIENCE).await?;
        let machine = connection.remote_id();
        let mut current = self.current.clone();

        let refused = permission(&current.borrow(), &machine, &ask).err();
        let result = match refused {
            Some(refusal) => Err(refusal),
            None => match request::clean(std::mem::take(&mut ask.body)) {
                Err(refusal) => Err(refusal),
                Ok(body) => {
                    ask.body = body;
                    let taken_back = async {
                        while permission(&current.borrow_and_update(), &machine, &ask).is_ok() {
                            // Also without news, because of the hours.
                            if let Ok(Err(_)) = timeout(PATIENCE, current.changed()).await {
                                return;
                            }
                        }
                    };
                    tokio::select! {
                        result = self.pass_on(&machine, &ask, &mut answer) => result?,
                        _ = connection.closed() => return Ok(()),
                        // Without an ending, so that a part never looks like the whole answer.
                        () = taken_back => return Ok(()),
                        () = sleep(LONGEST) => return Ok(()),
                    }
                }
            },
        };
        if let Err(refusal) = result {
            timeout(PATIENCE, send(&mut answer, &Reply::Refused(refusal))).await??;
        }
        answer.finish()?;
        // Closing right away would lose what is still on its way.
        let _ = timeout(PATIENCE, answer.stopped()).await;
        Ok(())
    }

    async fn pass_on(
        &self,
        machine: &EndpointId,
        ask: &Ask,
        answer: &mut SendStream,
    ) -> Result<Result<(), Refusal>> {
        let Ok(_permit) = self.running.try_acquire() else {
            return Ok(Err(Refusal::OwnerBusy));
        };
        // Asked right before, because another version may have been started since.
        let port = self.current.borrow().models.port();
        let Ok(own) = own_models(port).await else {
            return Ok(Err(Refusal::Unavailable));
        };
        let now = self.current.borrow().clone();
        let (person, lent) = match permission(&now, machine, ask) {
            Ok(allowed) => allowed,
            Err(reason) => return Ok(Err(reason)),
        };
        if now.models.port() != port || !own.contains(ask.model()) {
            return Ok(Err(Refusal::Unavailable));
        }
        if !count(&self.store, true, person, &ask.project, ask.model(), lent.per_day)? {
            return Ok(Err(Refusal::LimitReached));
        }
        let chat = PrivateRequest {
            person: utf8_percent_encode(&person.name, NON_ALPHANUMERIC).to_string(),
            body: serde_json::to_vec(&ask.body)?,
            available: lent.models.intersection(&own).count(),
        };
        let sent = ask_murmur(port, "/v1/chat/completions", Some(chat)).await;
        let mut given = match sent {
            Ok(given) if given.status().is_success() => given,
            other => {
                uncount(&self.store, person, ask)?;
                let busy = other.is_ok_and(|given| given.status().as_u16() == 429);
                return Ok(Err(match busy {
                    true => Refusal::OwnerBusy,
                    false => Refusal::Unavailable,
                }));
            }
        };
        timeout(PATIENCE, send(answer, &Reply::Answer { stream: ask.stream() })).await??;
        while let Some(part) = given.frame().await {
            if let Ok(part) = part?.into_data() {
                // Someone who stops reading must not keep the model.
                timeout(PATIENCE, answer.write_all(&part)).await??;
            }
        }
        Ok(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_tracks_approved_projects_and_their_separate_limits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::new(dir.path());
        let machine = iroh::SecretKey::from_bytes(&[3; 32]).public();
        let person = Person::new("Alex".into(), machine, String::new());
        let mut current = Current::default();
        current.people.add(person.clone())?;
        current.projects.extend(["a".into(), "b".into()]);
        current.working.insert("shared".into());
        for project in ["a", "b", "removed", PRIVATE] {
            current.models.lend(Lend {
                machine,
                project: project.into(),
                models: BTreeSet::from(["shared".into()]),
                per_day: 1,
                hours: None,
            })?;
        }
        assert!(presence(&store, &current)?.is_empty());
        inbox::save(&store, &machine, None, vec![], vec![])?;
        assert!(count(&store, true, &person, "a", "shared", 1)?);
        let peers = presence(&store, &current)?;
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].grants.len(), 3);
        assert_eq!(peers[0].grants[0].state, State::Unavailable);
        assert_eq!(peers[0].grants[1].state, State::Ready);
        assert_eq!(peers[0].grants[2].project, "private projects");
        current.people.remove("Alex")?;
        assert!(presence(&store, &current)?.is_empty());
        Ok(())
    }
}
