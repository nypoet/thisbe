//! Connecting two people's machines for the first time.
//!
//! One person makes an invite and sends it to the other. Both programs then meet on a connection that
//! exists only for this, swap who they are, and show the same four words. The people compare the
//! words, by phone for example, and nothing is saved unless both say they match.
//!
//! The words protect against someone who reads or replaces the invite on its way. The joining side
//! first sends a hash that fixes its half, then the inviting side shows its half, then the joining
//! side reveals its own. So nobody in the middle can try many keys until the words happen to match:
//! they get one attempt, with a chance of 1 in 4 billion.
//!
//! A new computer of the same person has nothing of its own yet. Once the words match, the other one
//! tells it their name, whom they know, and how their approval password is checked. They type that
//! password at the new computer, and only then is anything saved.

use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::approval::{Approver, Owner, Purpose, Signed, from_hex, open_signed, to_hex};
use crate::computers::clean_name;
use crate::network::{Network, receive, send};
use crate::settings::Person;
use crate::status::clean_line;
use crate::words::WORDS;

pub const PROTOCOL: &[u8] = b"thisbe/pair/1";
pub const INVITE_LIFETIME: Duration = Duration::from_secs(10 * 60);
const INVITE_PREFIX: &str = "thisbe1";
/// For another computer of the same person. Older versions don't take it.
const OWN_PREFIX: &str = "thisbeown1";
const MAX_MESSAGE: usize = 4096;
const MAX_WELCOME: usize = 64 * 1024;
const PATIENCE: Duration = Duration::from_secs(30);
pub(crate) const PATIENCE_FOR_PEOPLE: Duration = Duration::from_secs(5 * 60);

/// Where to connect, and proof of having been invited. Works once, while the inviter waits.
pub struct Invite {
    meeting_point: EndpointId,
    secret: [u8; 16],
    /// Whether both computers belong to one person.
    own: bool,
}

impl Invite {
    pub fn new(meeting_point: EndpointId) -> Result<Self> {
        Ok(Invite {
            meeting_point,
            secret: random()?,
            own: false,
        })
    }

    /// An invite for another computer of the same person.
    #[must_use]
    pub fn own(self) -> Self {
        Invite { own: true, ..self }
    }

    pub fn is_own(&self) -> bool {
        self.own
    }

    pub fn code(&self) -> String {
        let bytes = [&self.meeting_point.as_bytes()[..], &self.secret].concat();
        format!(
            "{}{}",
            if self.own { OWN_PREFIX } else { INVITE_PREFIX },
            data_encoding::BASE32_NOPAD.encode(&bytes).to_lowercase()
        )
    }

    /// Also takes the whole command that the other person was told to run.
    pub fn parse(code: &str) -> Result<Self> {
        let parse = || {
            let code = code.split_whitespace().last()?;
            let (own, text) = match code.strip_prefix(OWN_PREFIX) {
                Some(text) => (true, text),
                None => (false, code.strip_prefix(INVITE_PREFIX)?),
            };
            let text = text.to_uppercase();
            let bytes = data_encoding::BASE32_NOPAD.decode(text.as_bytes()).ok()?;
            let (id, secret) = bytes.split_first_chunk::<32>()?;
            Some(Invite {
                meeting_point: EndpointId::from_bytes(id).ok()?,
                secret: secret.try_into().ok()?,
                own,
            })
        };
        parse().context("that is not a complete Thisbe invite")
    }

    fn check_kind(&self, me: &Me) -> Result<()> {
        ensure!(
            self.own || !me.own,
            "this invite is from someone else, not for another computer of yours"
        );
        ensure!(
            me.own || !self.own,
            "this invite is for another computer of the same person; give this computer a name"
        );
        Ok(())
    }

    fn proof(&self) -> String {
        to_hex(&Sha256::digest([b"thisbe/invite\0", &self.secret[..]].concat()))
    }
}

/// This side of a pairing.
pub struct Me {
    machine: SecretKey,
    card: Card,
    own: bool,
    /// For a new computer of the same person.
    welcome: Option<Welcome>,
    /// The name of this computer, if it is that new one.
    new: Option<String>,
}

/// What a new computer of the same person is told.
#[derive(Clone, Serialize, Deserialize)]
pub struct Welcome {
    /// The person's name.
    pub(crate) person: String,
    pub(crate) owner: Owner,
    /// Everyone they are connected with.
    pub(crate) list: Signed,
}

/// A new computer, once its person typed their approval password.
pub struct Joined {
    pub(crate) other: Person,
    pub(crate) welcome: Welcome,
    pub(crate) approver: Approver,
}

/// Who someone is, approved with their password.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Card {
    approval_key: String,
    approved: Signed,
}

#[derive(Debug, Serialize, Deserialize)]
struct CardContent {
    name: String,
    machine: EndpointId,
    /// What the computer is called, only told to the person's other ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    computer: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Hello {
    invite: String,
    /// Hash of the [`Reveal`] that will follow.
    commitment: String,
    /// It is a new computer that wants a [`Welcome`].
    #[serde(default)]
    new: bool,
}

#[derive(Serialize, Deserialize)]
struct Reveal {
    nonce: String,
    card: Card,
}

/// Shows that the sender really holds the key of the machine on their card.
#[derive(Serialize, Deserialize)]
struct Proof {
    signature: String,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    words_match: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    welcome: Option<Welcome>,
    /// A new computer's card, now with the person's real approval key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    card: Option<Card>,
}

impl Answer {
    fn new(words_match: bool) -> Self {
        Answer {
            words_match,
            welcome: None,
            card: None,
        }
    }
}

impl Me {
    /// `computer` is this computer's name, to connect it with another one of the same person.
    pub fn new(
        name: &str,
        computer: Option<&str>,
        owner: &Owner,
        approver: &Approver,
        machine: SecretKey,
    ) -> Result<Self> {
        let content = CardContent {
            name: name.to_owned(),
            machine: machine.public(),
            computer: computer.map(clean_name).transpose()?,
        };
        let approved = approver.sign(Purpose::Machine, &content)?;
        Ok(Me {
            machine,
            card: Card {
                approval_key: owner.public_key().to_owned(),
                approved,
            },
            own: computer.is_some(),
            welcome: None,
            new: None,
        })
    }

    /// Also lets a computer join that isn't set up yet.
    #[must_use]
    pub fn with_welcome(self, welcome: Welcome) -> Self {
        Me {
            welcome: Some(welcome),
            ..self
        }
    }

    /// This computer, if it isn't set up yet and belongs to someone who has another one.
    fn new_computer(computer: &str, machine: SecretKey) -> Result<Self> {
        let computer = clean_name(computer)?;
        let (approval_key, approver) = Approver::temporary()?;
        let content = CardContent {
            name: computer.clone(),
            machine: machine.public(),
            computer: Some(computer.clone()),
        };
        Ok(Me {
            card: Card {
                approval_key,
                approved: approver.sign(Purpose::Machine, &content)?,
            },
            machine,
            own: true,
            welcome: None,
            new: Some(computer),
        })
    }

    /// What the other side gets to see. Not secret, and useless without the machine's key.
    pub fn card(&self) -> &Card {
        &self.card
    }

    fn reveal(&self) -> Result<Reveal> {
        Ok(Reveal {
            nonce: to_hex(&random::<32>()?),
            card: self.card.clone(),
        })
    }
}

/// The person at this machine.
pub trait Meet {
    fn show_invite(&self, code: &str);
    /// Asks whether the other side shows the same words.
    fn confirm(&self, name: &str, words: &str) -> impl Future<Output = Result<bool>> + Send;
    /// Asks for the approval password of the person's other computer, until it is right.
    fn unlock(&self, _name: &str, _owner: &Owner) -> impl Future<Output = Result<Approver>> + Send {
        async { bail!("Thisbe is already set up on this computer") }
    }
}

/// Connects this computer, which isn't set up yet, with another one of the same person.
pub async fn join_as_new(
    network: &Network,
    invite: Invite,
    computer: &str,
    machine: SecretKey,
    person: &impl Meet,
) -> Result<Joined> {
    let me = Me::new_computer(computer, machine)?;
    let endpoint = network.endpoint(SecretKey::generate(), &[PROTOCOL]).await?;
    let result = join_with(&endpoint, &invite, &me, person).await;
    endpoint.close().await;
    let (other, welcomed) = result?;
    let (welcome, approver) = welcomed.context("the other computer sent nothing to set this one up with")?;
    Ok(Joined {
        other,
        welcome,
        approver,
    })
}

/// Uses the invite, or makes one and waits, on a connection only for this.
pub async fn meet(
    network: &Network,
    their_invite: Option<Invite>,
    me: &Me,
    person: &impl Meet,
) -> Result<Person> {
    // A key used only for this meeting, so the invite does not reveal the machine's own.
    let endpoint = network.endpoint(SecretKey::generate(), &[PROTOCOL]).await?;
    let result = async {
        if let Some(theirs) = their_invite {
            return join(&endpoint, &theirs, me, person).await;
        }
        if let Network::Public { .. } = network {
            // Without this the invite could be used before anyone can find us.
            let online = tokio::time::timeout(Duration::from_secs(20), endpoint.online());
            online.await.context("could not reach the internet")?;
        }
        let mut mine = Invite::new(endpoint.id())?;
        mine.own = me.own;
        person.show_invite(&mine.code());
        invite(&endpoint, &mine, me, person).await
    };
    let result = result.await;
    endpoint.close().await;
    result
}

/// Waits for the invited person. Connections without the right invite are ignored.
pub async fn invite(endpoint: &Endpoint, invite: &Invite, me: &Me, person: &impl Meet) -> Result<Person> {
    invite.check_kind(me)?;
    let guest = async {
        loop {
            let incoming = endpoint.accept().await.context("the connection was closed")?;
            let greeting = async {
                let connection = incoming.await?;
                let (send, mut recv) = connection.accept_bi().await?;
                let hello: Hello = receive(&mut recv, MAX_MESSAGE, PATIENCE).await?;
                ensure!(same(&hello.invite, &invite.proof()), "wrong invite");
                Ok((connection, send, recv, hello))
            };
            if let Ok(Ok(guest)) = tokio::time::timeout(PATIENCE, greeting).await {
                return anyhow::Ok(guest);
            }
        }
    };
    let (connection, mut tx, mut rx, hello) = tokio::time::timeout(INVITE_LIFETIME, guest)
        .await
        .context("the invite expired")??;

    let mine = me.reveal()?;
    send(&mut tx, &mine).await?;
    let theirs: Reveal = receive(&mut rx, MAX_MESSAGE, PATIENCE).await?;
    ensure!(
        same(&commitment(&theirs)?, &hello.commitment),
        "the other side changed its half; do not trust it"
    );
    let session = session_hash(invite, connection.remote_id(), &mine, &theirs)?;
    let link = Link {
        connection,
        tx,
        rx,
        session,
        roles: ("inviting", "joining"),
        guest_is_new: hello.new,
    };
    Ok(finish(link, me, &theirs.card, person).await?.0)
}

/// Uses an invite from someone else.
pub async fn join(endpoint: &Endpoint, invite: &Invite, me: &Me, person: &impl Meet) -> Result<Person> {
    Ok(join_with(endpoint, invite, me, person).await?.0)
}

async fn join_with(
    endpoint: &Endpoint,
    invite: &Invite,
    me: &Me,
    person: &impl Meet,
) -> Result<(Person, Welcomed)> {
    invite.check_kind(me)?;
    let connecting = endpoint.connect(invite.meeting_point, PROTOCOL);
    let connection = tokio::time::timeout(PATIENCE, connecting)
        .await
        .ok()
        .and_then(Result::ok)
        .context("could not reach the other person; is their invite still waiting?")?;
    let (mut tx, mut rx) = connection.open_bi().await?;
    let mine = me.reveal()?;
    send(
        &mut tx,
        &Hello {
            invite: invite.proof(),
            commitment: commitment(&mine)?,
            new: me.new.is_some(),
        },
    )
    .await?;
    let theirs: Reveal = receive(&mut rx, MAX_MESSAGE, PATIENCE)
        .await
        .context("the invite was not accepted")?;
    send(&mut tx, &mine).await?;
    let session = session_hash(invite, endpoint.id(), &theirs, &mine)?;
    let link = Link {
        connection,
        tx,
        rx,
        session,
        roles: ("joining", "inviting"),
        guest_is_new: me.new.is_some(),
    };
    finish(link, me, &theirs.card, person).await
}

struct Link {
    connection: Connection,
    tx: SendStream,
    rx: RecvStream,
    session: [u8; 32],
    /// Ours and theirs.
    roles: (&'static str, &'static str),
    guest_is_new: bool,
}

/// What a new computer got.
type Welcomed = Option<(Welcome, Approver)>;

/// The part that is the same for both sides.
async fn finish(link: Link, me: &Me, card: &Card, person: &impl Meet) -> Result<(Person, Welcomed)> {
    let Link {
        connection,
        mut tx,
        mut rx,
        session,
        roles,
        guest_is_new,
    } = link;
    let session = &session;
    let them: CardContent = open_signed(&card.approval_key, Purpose::Machine, &card.approved)?;
    let name = match me.own {
        true => clean_name(&them.computer.context("the other computer has no name")?)?,
        false => clean_line("the other person's name", &them.name, 40)?,
    };
    ensure!(
        them.machine != me.machine.public(),
        "you can't connect a machine to itself"
    );

    let signature = to_hex(&me.machine.sign(&proof_message(roles.0, session)).to_bytes());
    send(&mut tx, &Proof { signature }).await?;
    let proof: Proof = receive(&mut rx, MAX_MESSAGE, PATIENCE).await?;
    let signature: [u8; 64] = from_hex(&proof.signature)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("damaged signature"))?;
    them.machine
        .verify(
            &proof_message(roles.1, session),
            &Signature::from_bytes(&signature),
        )
        .map_err(|_| anyhow::anyhow!("the other side does not hold the key it claims; do not trust it"))?;

    let words_match = person.confirm(&name, &words(session)).await?;
    let mut answer = Answer::new(words_match);
    let mut welcomed = None;
    let mut approval_key = card.approval_key.clone();
    if words_match && let Some(computer) = &me.new {
        // They answer first, and we once the person typed their password here.
        let theirs = their_answer(&mut rx).await?;
        let welcome = (theirs.welcome).context("update Thisbe on your other computer first")?;
        ensure!(
            welcome.owner.public_key() == card.approval_key,
            "the other computer sent someone else's approval key"
        );
        let approver = person.unlock(&name, &welcome.owner).await?;
        let machine = me.machine.clone();
        let real = Me::new(
            &welcome.person,
            Some(computer),
            &welcome.owner,
            &approver,
            machine,
        )?;
        answer.card = Some(real.card);
        welcomed = Some((welcome, approver));
    } else if words_match && guest_is_new {
        let welcome = me.welcome.clone();
        answer.welcome = Some(welcome.context("this invite is not for a new computer")?);
    }
    send(&mut tx, &answer).await?;
    let _ = tx.finish();
    if !words_match {
        let _ = tokio::time::timeout(Duration::from_secs(3), tx.stopped()).await;
        connection.close(1u32.into(), b"words differ");
        bail!("the words did not match, so nothing was saved");
    }
    if me.new.is_none() {
        let theirs = their_answer(&mut rx).await?;
        if guest_is_new {
            // It shows that the person's own password was typed there.
            let card = theirs
                .card
                .context("the new computer did not get your password")?;
            let real: CardContent = open_signed(&me.card.approval_key, Purpose::Machine, &card.approved)?;
            ensure!(
                real.machine == them.machine,
                "the new computer answered for another one"
            );
            approval_key = me.card.approval_key.clone();
        }
    }
    // Make sure our answer arrived before the connection goes away.
    let _ = tokio::time::timeout(Duration::from_secs(5), tx.stopped()).await;
    let other = Person {
        mine: me.own,
        ..Person::new(name, them.machine, approval_key)
    };
    Ok((other, welcomed))
}

async fn their_answer(rx: &mut RecvStream) -> Result<Answer> {
    let answer: Answer = receive(rx, MAX_WELCOME, PATIENCE_FOR_PEOPLE)
        .await
        .context("the other person did not confirm, so nothing was saved")?;
    ensure!(
        answer.words_match,
        "the other person said the words did not match, so nothing was saved"
    );
    Ok(answer)
}

fn commitment(reveal: &Reveal) -> Result<String> {
    Ok(to_hex(&hash(
        "thisbe/commitment",
        &[&serde_json::to_vec(reveal)?],
    )))
}

fn session_hash(invite: &Invite, joining: EndpointId, inviter: &Reveal, joiner: &Reveal) -> Result<[u8; 32]> {
    Ok(hash(
        "thisbe/session",
        &[
            invite.meeting_point.as_bytes(),
            &invite.secret,
            joining.as_bytes(),
            &serde_json::to_vec(inviter)?,
            &serde_json::to_vec(joiner)?,
        ],
    ))
}

fn proof_message(role: &str, session: &[u8; 32]) -> Vec<u8> {
    [b"thisbe/v1/pairing-proof\0", role.as_bytes(), b"\0", session].concat()
}

fn words(session: &[u8; 32]) -> String {
    let picked = hash("thisbe/words", &[session]);
    picked[..4]
        .iter()
        .map(|b| WORDS[usize::from(*b)])
        .collect::<Vec<_>>()
        .join(" ")
}

/// Hashes the parts with their lengths, so moving text from one part to the next changes the result.
fn hash(label: &str, parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in [label.as_bytes()].iter().chain(parts) {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// Compares without revealing, through timing, how much was right.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).context("could not get random data from the system")?;
    Ok(bytes)
}
