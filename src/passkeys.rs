//! Approving with a fingerprint or security key instead of typing the password.
//!
//! A passkey can work out a secret that it only gives to the web page after the person touched it. The
//! approval key is stored encrypted with that secret, so a copy of the file is of no use to an agent.
//! Whatever is in the file, only the real approval key is accepted once it is decrypted.

use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::approval::{Approver, Owner, from_hex};
use crate::status::clean_line;
use crate::store::{Store, now};

const FILE: &str = "passkeys.json";
const MAX: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Passkey {
    /// Chosen by the browser or the security key. Not secret.
    pub id: String,
    pub name: String,
    pub added_at: u64,
    sealed: String,
}

pub fn all(store: &Store) -> Result<Vec<Passkey>> {
    Ok(store.read(Path::new(FILE))?.unwrap_or_default())
}

pub(crate) fn add(store: &Store, approver: &Approver, id: &str, name: &str, secret: &str) -> Result<()> {
    let suitable = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    ensure!(
        (1..=1400).contains(&id.len()) && id.chars().all(suitable),
        "unsuitable passkey"
    );
    let new = Passkey {
        id: id.to_owned(),
        name: clean_line("the name", name, 40)?,
        added_at: now(),
        sealed: approver.seal(&*parse(secret)?)?,
    };
    let _lock = store.lock("passkeys")?;
    let mut passkeys = all(store)?;
    ensure!(passkeys.len() < MAX, "there are too many already");
    ensure!(passkeys.iter().all(|p| p.id != id), "that one is already added");
    passkeys.push(new);
    store.write(Path::new(FILE), &passkeys)
}

pub(crate) fn unlock(store: &Store, owner: &Owner, id: &str, secret: &str) -> Result<Approver> {
    let passkeys = all(store)?;
    let passkey = passkeys.iter().find(|p| p.id == id);
    owner.unseal(
        &*parse(secret)?,
        &passkey.context("that passkey was not added here")?.sealed,
    )
}

pub(crate) fn remove(store: &Store, id: &str) -> Result<()> {
    let _lock = store.lock("passkeys")?;
    let mut passkeys = all(store)?;
    passkeys.retain(|p| p.id != id);
    store.write(Path::new(FILE), &passkeys)
}

/// After a new password, because they hold the old key.
pub(crate) fn remove_all(store: &Store) -> Result<()> {
    let _lock = store.lock("passkeys")?;
    store.write(Path::new(FILE), &Vec::<Passkey>::new())
}

fn parse(secret: &str) -> Result<Zeroizing<[u8; 32]>> {
    let bytes = Zeroizing::new(from_hex(secret)?);
    let bytes: [u8; 32] = bytes
        .as_slice()
        .try_into()
        .context("the passkey gave no usable secret")?;
    Ok(Zeroizing::new(bytes))
}
