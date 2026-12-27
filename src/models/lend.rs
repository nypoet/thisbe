//! The owner's side: passes requests from other people on to this computer's Murmur.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context, Result};
use http_body_util::BodyExt;
use iroh::EndpointId;
use iroh::endpoint::{Connection, SendStream};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::sync::{Semaphore, watch};
use tokio::time::{sleep, timeout};

use super::{
    Ask, Lend, MAX_REQUEST, PrivateRequest, Refusal, Reply, ask_murmur, count, own_models, request, uncount,
};
use crate::daemon::Current;
use crate::network::{receive, send};
use crate::settings::Person;
use crate::store::Store;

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
    if !now.projects.contains(&ask.project) {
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
        if !count(&self.store, true, person, ask, lent.per_day)? {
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
