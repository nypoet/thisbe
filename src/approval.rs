//! Proof that a person, and not one of their agents, approved something.
//!
//! An agent runs as the same user and can write any file the person can, so a saved "approved" flag
//! would prove nothing. Instead the approval password is turned into a signing key. Approved
//! content is signed, and only the public half of the key is stored.
//!
//! Software running as the user could still replace every file, including the public key, or record
//! the password while it is typed. This protects against agents, not against malware.

use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use anyhow::{Context, Result, bail, ensure};
use argon2::{Algorithm, Argon2, Params, Version};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub const MIN_PASSWORD_CHARS: usize = 12;
const FORMAT: u32 = 1;

/// What this machine stores to check approvals. The password itself is never stored.
///
/// Other people only get [`Owner::public_key`]: together with the salt it would let someone guess at the
/// password on their own computer. The person's own computers get all of it, to use the same password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owner {
    format: u32,
    salt: String,
    public_key: String,
}

/// Content together with the signature that approves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
    payload: String,
    signature: String,
}

/// What a signature is for, so that approving one kind of thing never approves another.
#[derive(Debug, Clone, Copy)]
pub enum Purpose {
    /// This machine's settings.
    Settings,
    /// Saying that a machine belongs to this person.
    Machine,
    /// Which other computers belong to this person.
    Computers,
    /// Replacing this approval key with a new one.
    KeyChange,
    /// A note to share, or its removal.
    Note,
    /// A task for someone else's agent.
    Task,
    /// Letting this machine's agent work on one task.
    TaskStart,
    /// What the agent wrote when it was done.
    TaskReport,
    /// Like [`Purpose::Note`], but signed by the machine under a permission and not by the person.
    FreeNote,
    /// Like [`Purpose::TaskReport`], but signed by the machine.
    FreeReport,
}

impl Purpose {
    fn label(self) -> &'static str {
        match self {
            Purpose::Settings => "thisbe/v1/settings",
            Purpose::Machine => "thisbe/v1/machine",
            Purpose::Computers => "thisbe/v1/computers",
            Purpose::KeyChange => "thisbe/v1/key-change",
            Purpose::Note => "thisbe/v1/note",
            Purpose::Task => "thisbe/v1/task",
            Purpose::TaskStart => "thisbe/v1/task-start",
            Purpose::TaskReport => "thisbe/v1/task-report",
            Purpose::FreeNote => "thisbe/v1/free-note",
            Purpose::FreeReport => "thisbe/v1/free-report",
        }
    }
}

/// Exists only while the person's password has been entered correctly.
pub struct Approver(SigningKey);

impl Owner {
    pub fn create(password: &str) -> Result<(Self, Approver)> {
        ensure!(
            password.chars().count() >= MIN_PASSWORD_CHARS,
            "the approval password needs at least {MIN_PASSWORD_CHARS} characters"
        );
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).context("could not get random data from the system")?;
        let key = derive_key(password, &salt)?;
        let owner = Owner {
            format: FORMAT,
            salt: to_hex(&salt),
            public_key: to_hex(key.verifying_key().as_bytes()),
        };
        Ok((owner, Approver(key)))
    }

    pub fn unlock(&self, password: &str) -> Result<Approver> {
        self.check_format()?;
        let key = derive_key(password, &from_hex(&self.salt)?)?;
        ensure!(
            key.verifying_key() == self.verifying_key()?,
            "wrong approval password"
        );
        Ok(Approver(key))
    }

    /// Returns the content only if this owner approved exactly these bytes for this purpose.
    pub fn open<T: DeserializeOwned>(&self, purpose: Purpose, signed: &Signed) -> Result<T> {
        self.check_format()?;
        open_signed(&self.public_key, purpose, signed)
    }

    /// Opens what [`Approver::seal`] made. Only this owner's own key is accepted.
    pub(crate) fn unseal(&self, secret: &[u8; 32], sealed: &str) -> Result<Approver> {
        self.check_format()?;
        let sealed = from_hex(sealed)?;
        let (nonce, sealed) = sealed.split_first_chunk::<12>().context("it is damaged")?;
        let seed = sealing_cipher(secret)?.decrypt(&Nonce::from(*nonce), sealed);
        let seed = Zeroizing::new(seed.map_err(|_| anyhow::anyhow!("that passkey does not fit"))?);
        let key = SigningKey::from_bytes(seed.as_slice().try_into().context("it is damaged")?);
        ensure!(
            key.verifying_key() == self.verifying_key()?,
            "that passkey is for an older approval password"
        );
        Ok(Approver(key))
    }

    pub fn public_key(&self) -> &str {
        &self.public_key
    }

    fn check_format(&self) -> Result<()> {
        ensure!(
            self.format == FORMAT,
            "unsupported owner file version {}",
            self.format
        );
        Ok(())
    }

    fn verifying_key(&self) -> Result<VerifyingKey> {
        parse_public_key(&self.public_key)
    }
}

/// Like [`Owner::open`], for something approved by the person with this public key.
pub fn open_signed<T: DeserializeOwned>(public_key: &str, purpose: Purpose, signed: &Signed) -> Result<T> {
    let bytes: [u8; 64] = from_hex(&signed.signature)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("the approval signature has the wrong length"))?;
    parse_public_key(public_key)?
        .verify_strict(&message(purpose, &signed.payload), &Signature::from_bytes(&bytes))
        .map_err(|_| anyhow::anyhow!("this was changed without the approval password"))?;
    serde_json::from_str(&signed.payload).context("approved content could not be read")
}

fn parse_public_key(text: &str) -> Result<VerifyingKey> {
    let bytes: [u8; 32] = from_hex(text)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("the approval key has the wrong length"))?;
    VerifyingKey::from_bytes(&bytes).context("the approval key is not valid")
}

fn sealing_cipher(secret: &[u8; 32]) -> Result<Aes256Gcm> {
    let key = Sha256::digest([b"thisbe/v1/passkey\0", &secret[..]].concat());
    Aes256Gcm::new_from_slice(&key).map_err(|_| anyhow::anyhow!("wrong key length"))
}

impl Approver {
    /// A key that no password leads to, for a computer that has none yet. Returns its public half too.
    pub(crate) fn temporary() -> Result<(String, Self)> {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *seed).context("could not get random data from the system")?;
        let key = SigningKey::from_bytes(&seed);
        Ok((to_hex(key.verifying_key().as_bytes()), Approver(key)))
    }

    /// Encrypts the approval key, so that only someone with the secret can approve.
    pub(crate) fn seal(&self, secret: &[u8; 32]) -> Result<String> {
        let mut nonce = [0u8; 12];
        getrandom::fill(&mut nonce).context("could not get random data from the system")?;
        let seed = Zeroizing::new(self.0.to_bytes());
        let sealed = sealing_cipher(secret)?.encrypt(&Nonce::from(nonce), &seed[..]);
        let sealed = sealed.map_err(|_| anyhow::anyhow!("could not encrypt the approval key"))?;
        Ok(to_hex(&[&nonce[..], &sealed].concat()))
    }

    pub fn sign<T: Serialize>(&self, purpose: Purpose, content: &T) -> Result<Signed> {
        let payload = serde_json::to_string(content)?;
        let signature = to_hex(&self.0.sign(&message(purpose, &payload)).to_bytes());
        Ok(Signed { payload, signature })
    }
}

/// Signs with the machine's own key, which its agents could use too. This only shows which machine
/// something is from, so it is never accepted where the person's approval is needed.
pub fn sign_freely<T: Serialize>(machine: &SecretKey, purpose: Purpose, content: &T) -> Result<Signed> {
    ensure!(
        matches!(purpose, Purpose::FreeNote | Purpose::FreeReport),
        "that needs the person's approval"
    );
    Approver(SigningKey::from_bytes(&machine.to_bytes())).sign(purpose, content)
}

/// Opens what [`sign_freely`] made on this machine.
pub fn open_free<T: DeserializeOwned>(machine: &EndpointId, purpose: Purpose, signed: &Signed) -> Result<T> {
    open_signed(&to_hex(machine.as_bytes()), purpose, signed)
}

fn message(purpose: Purpose, payload: &str) -> Vec<u8> {
    [purpose.label().as_bytes(), b"\0", payload.as_bytes()].concat()
}

/// The cost is fixed here, not read from disk, so an edited file cannot weaken it.
fn derive_key(password: &str, salt: &[u8]) -> Result<SigningKey> {
    let params = Params::new(64 * 1024, 3, 1, Some(32))
        .map_err(|e| anyhow::anyhow!("password hashing settings: {e}"))?;
    let mut seed = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, seed.as_mut())
        .map_err(|e| anyhow::anyhow!("password hashing failed: {e}"))?;
    Ok(SigningKey::from_bytes(&seed))
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn from_hex(text: &str) -> Result<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("expected hexadecimal text");
    }
    (0..text.len())
        .step_by(2)
        .map(|i| Ok(u8::from_str_radix(&text[i..i + 2], 16)?))
        .collect()
}
