//! Connecting with someone from the web page.
//!
//! Only the tab that started it, and so had an approval, gets the ticket. Without it nobody can see the
//! invite or say that the words match, not even an agent that has the page's key.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use crate::approval::{Approver, Owner};
use crate::computers;
use crate::network::Network;
use crate::pairing::{self, INVITE_LIFETIME, Invite, Me, Meet};
use crate::store::{Store, now};
use crate::tasks::Rule;

#[derive(Serialize)]
#[serde(tag = "stage", rename_all = "lowercase")]
enum Stage {
    Starting,
    Waiting { invite: String, until: u64 },
    Compare { name: String, words: String, own: bool },
    Finishing,
    Done { name: String },
    Failed { error: String },
}

/// What the person allowed for whoever they are connecting with.
pub(super) struct Free {
    pub(super) projects: Vec<String>,
    /// Whether tasks from them may start without asking.
    pub(super) accept: bool,
}

struct Shared {
    stage: Stage,
    answer: Option<oneshot::Sender<bool>>,
}

/// A meeting that is going on. Dropping it ends it.
pub(super) struct Meeting {
    ticket: [u8; 32],
    shared: Arc<Mutex<Shared>>,
    task: AbortHandle,
}

struct Page {
    shared: Arc<Mutex<Shared>>,
    own: bool,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Meet for Page {
    fn show_invite(&self, code: &str) {
        lock(&self.shared).stage = Stage::Waiting {
            invite: code.to_owned(),
            until: now() + INVITE_LIFETIME.as_secs(),
        };
    }

    async fn confirm(&self, name: &str, words: &str) -> Result<bool> {
        let (answer, answered) = oneshot::channel();
        *lock(&self.shared) = Shared {
            stage: Stage::Compare {
                name: name.to_owned(),
                words: words.to_owned(),
                own: self.own,
            },
            answer: Some(answer),
        };
        let answer = tokio::time::timeout(pairing::PATIENCE_FOR_PEOPLE, answered).await;
        let same = answer.context("nobody compared the words in time")??;
        lock(&self.shared).stage = Stage::Finishing;
        Ok(same)
    }
}

impl Meeting {
    /// Must be called inside the async runtime. `computer` is what to call this one, to connect it with
    /// another one of the same person.
    #[expect(clippy::too_many_arguments)]
    pub(super) fn start(
        store: Store,
        network: Network,
        invite: Option<Invite>,
        owner: Owner,
        approver: Arc<Approver>,
        ticket: &str,
        free: Free,
        computer: Option<String>,
    ) -> Result<Self> {
        let settings = store.settings()?;
        let me = Me::new(
            &settings.person,
            computer.as_deref(),
            &owner,
            &approver,
            store.machine_key()?,
        )?;
        let shared = Arc::new(Mutex::new(Shared {
            stage: Stage::Starting,
            answer: None,
        }));
        let page = Page {
            shared: shared.clone(),
            own: computer.is_some(),
        };
        let task = tokio::spawn(async move {
            let network = network.with_relay(settings.relay);
            let result = async {
                let person = pairing::meet(&network, invite, &me, &page).await?;
                let save = move || {
                    store.change(&owner, &approver, |s| {
                        let machine = person.machine;
                        let name = match &computer {
                            Some(computer) => computers::add_own(s, computer, person)?,
                            None => s.people.add(person)?,
                        };
                        for project in free.projects {
                            // It may have been removed meanwhile.
                            if s.projects.iter().any(|p| p.name == project) {
                                s.tasks.allow(Rule::free(machine, project, free.accept));
                            }
                        }
                        Ok(name)
                    })
                };
                tokio::task::spawn_blocking(save).await?
            };
            let stage = match result.await {
                Ok(name) => Stage::Done { name },
                Err(error) => Stage::Failed {
                    error: format!("{error:#}"),
                },
            };
            lock(&page.shared).stage = stage;
        });
        Ok(Meeting {
            ticket: Sha256::digest(ticket).into(),
            shared,
            task: task.abort_handle(),
        })
    }

    pub(super) fn check(&self, ticket: &str) -> Result<()> {
        let ticket: [u8; 32] = Sha256::digest(ticket).into();
        ensure!(ticket == self.ticket, "this was started somewhere else");
        Ok(())
    }

    pub(super) fn stage(&self) -> Result<Value> {
        Ok(serde_json::to_value(&lock(&self.shared).stage)?)
    }

    pub(super) fn answer(&self, same: bool) -> Result<()> {
        let answer = lock(&self.shared).answer.take();
        let answer = answer.context("there is nothing to compare now")?;
        answer.send(same).ok().context("it already ended")
    }
}

impl Drop for Meeting {
    fn drop(&mut self) {
        self.task.abort();
    }
}
