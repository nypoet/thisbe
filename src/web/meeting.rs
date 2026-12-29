//! Connecting with someone from the web page.
//!
//! Only the tab that started it, and so had an approval, gets the ticket. Without it nobody can see the
//! invite or say that the words match, not even an agent that has the page's key.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, bail, ensure};
use iroh::SecretKey;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use zeroize::Zeroizing;

use crate::approval::{Approver, Owner};
use crate::computers;
use crate::network::Network;
use crate::pairing::{self, INVITE_LIFETIME, Invite, Me, Meet};
use crate::projects::Sees;
use crate::store::{Store, now};
use crate::tasks::Rule;

#[derive(Serialize)]
#[serde(tag = "stage", rename_all = "lowercase")]
enum Stage {
    Starting,
    Waiting {
        invite: String,
        until: u64,
    },
    Compare {
        name: String,
        words: String,
        own: bool,
    },
    /// The words matched, and a new computer needs the person's password.
    Password {
        name: String,
        tries: usize,
    },
    Finishing,
    Done {
        name: String,
    },
    Failed {
        error: String,
    },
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
    password: Option<oneshot::Sender<Zeroizing<String>>>,
}

/// A meeting that is going on. Dropping it ends it.
pub(super) struct Meeting {
    ticket: [u8; 32],
    shared: Arc<Mutex<Shared>>,
    task: AbortHandle,
}

/// Returns the name of who was connected.
type BoxFuture<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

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
            password: None,
        };
        let answer = tokio::time::timeout(pairing::PATIENCE_FOR_PEOPLE, answered).await;
        let same = answer.context("nobody compared the words in time")??;
        lock(&self.shared).stage = Stage::Finishing;
        Ok(same)
    }

    async fn unlock(&self, name: &str, owner: &Owner) -> Result<Approver> {
        for tries in 0..MAX_TRIES {
            let (password, typed) = oneshot::channel();
            *lock(&self.shared) = Shared {
                stage: Stage::Password {
                    name: name.to_owned(),
                    tries,
                },
                answer: None,
                password: Some(password),
            };
            let typed = tokio::time::timeout(pairing::PATIENCE_FOR_PEOPLE, typed).await;
            let typed = typed.context("nobody typed the password in time")??;
            lock(&self.shared).stage = Stage::Finishing;
            let owner = owner.clone();
            let check = move || owner.unlock(&typed);
            if let Ok(approver) = tokio::task::spawn_blocking(check).await? {
                return Ok(approver);
            }
        }
        bail!("the password was wrong too often; make a new invite")
    }
}

const MAX_TRIES: usize = 5;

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
        let me = me.with_welcome(computers::welcome(&settings, &owner, &approver)?);
        let network = network.with_relay(settings.relay);
        Ok(Self::run(ticket, computer.is_some(), move |page| {
            Box::pin(async move {
                let person = pairing::meet(&network, invite, &me, page).await?;
                let save = move || {
                    store.change(&owner, &approver, |s| {
                        let machine = person.machine;
                        let name = match &computer {
                            Some(computer) => computers::add_own(s, computer, person)?,
                            None => s.connect(person)?,
                        };
                        for project in free.projects {
                            // It may have been removed meanwhile.
                            if s.projects.iter().any(|p| p.name == project) {
                                s.show(&project, machine, Sees::Everything)?;
                                s.tasks.allow(Rule::free(machine, project, free.accept));
                            }
                        }
                        Ok(name)
                    })
                };
                tokio::task::spawn_blocking(save).await?
            })
        }))
    }

    /// Sets this computer up like another one of the same person.
    pub(super) fn start_new(
        store: Store,
        network: Network,
        invite: Invite,
        computer: String,
        ticket: &str,
    ) -> Self {
        Self::run(ticket, true, move |page| {
            Box::pin(async move {
                let machine = SecretKey::generate();
                let joined = pairing::join_as_new(&network, invite, &computer, machine.clone(), page).await?;
                let save = move || computers::set_up(&store, &machine, &computer, joined);
                tokio::task::spawn_blocking(save).await?
            })
        })
    }

    fn run<F>(ticket: &str, own: bool, work: F) -> Self
    where
        F: for<'a> FnOnce(&'a Page) -> BoxFuture<'a> + Send + 'static,
    {
        let shared = Arc::new(Mutex::new(Shared {
            stage: Stage::Starting,
            answer: None,
            password: None,
        }));
        let page = Page {
            shared: shared.clone(),
            own,
        };
        let task = tokio::spawn(async move {
            let stage = match work(&page).await {
                Ok(name) => Stage::Done { name },
                Err(error) => Stage::Failed {
                    error: format!("{error:#}"),
                },
            };
            lock(&page.shared).stage = stage;
        });
        Meeting {
            ticket: Sha256::digest(ticket).into(),
            shared,
            task: task.abort_handle(),
        }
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

    pub(super) fn password(&self, password: Zeroizing<String>) -> Result<()> {
        let waiting = lock(&self.shared).password.take();
        let waiting = waiting.context("no password is needed now")?;
        waiting.send(password).ok().context("it already ended")
    }
}

impl Drop for Meeting {
    fn drop(&mut self) {
        self.task.abort();
    }
}
