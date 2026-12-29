//! Connections from before Thisbe: what another of the person's computers is still reached by directly, and
//! an Ollama here that the whole network can use. Thisbe only says so, and changes nothing by itself.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use hyper::Uri;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

use super::*;
use crate::inbox;
use crate::store::now;

/// An entry in this computer's Murmur for a computer that also lends its models through Thisbe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Direct {
    /// What Murmur calls it.
    pub name: String,
    pub url: String,
    /// What Thisbe calls the same computer.
    pub person: String,
    /// Models that only the direct connection has.
    pub missing: Vec<String>,
    /// Whether every project here may use the computer through Thisbe.
    pub everywhere: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct Connections {
    pub direct: Vec<Direct>,
    /// Where this computer's Ollama answers the network, if it does.
    pub open_ollama: Option<SocketAddr>,
}

pub async fn connections(store: &Store) -> Result<Connections> {
    let settings = store.settings()?;
    Ok(Connections {
        // Without Murmur there are none.
        direct: direct(store, &settings).await.unwrap_or_default(),
        open_ollama: match settings.models.lend.is_empty() {
            true => None,
            false => open_ollama(&settings.models).await,
        },
    })
}

async fn murmur_nodes(settings: &Settings) -> Result<Vec<Value>> {
    let port = settings.models.port(Engine::Murmur);
    let answer = timeout(Duration::from_secs(10), get_json(port, "/api/v1/snapshot")).await;
    let mut answer = answer.context("Murmur takes too long to answer")??;
    match answer["remote_nodes"].take() {
        Value::Array(nodes) => Ok(nodes),
        _ => Err(anyhow!("this Murmur doesn't say which connections it has")),
    }
}

async fn direct(store: &Store, settings: &Settings) -> Result<Vec<Direct>> {
    let borrow = &settings.models.borrow;
    let mut own = Vec::new();
    for person in settings.people.iter().filter(|person| person.mine) {
        let latest = inbox::latest(store, &person.machine)?;
        // Only what is certain now. An address can belong to another computer tomorrow.
        if now().saturating_sub(latest.last_seen) < inbox::OFFLINE_SECONDS
            && borrow.iter().any(|one| one.machine == person.machine)
            && latest.models.iter().any(|offer| offer.state == State::Ready)
        {
            own.push((person, latest));
        }
    }
    let mut found = Vec::new();
    if own.is_empty() {
        return Ok(found);
    }
    for node in murmur_nodes(settings).await? {
        let (Some(name), Some(url)) = (node["name"].as_str(), node["url"].as_str()) else {
            continue;
        };
        // Murmur reads these from another program's list, and can't remove them.
        if node["dynamic"] == true {
            continue;
        }
        let addresses = addresses_of(url).await;
        let same = |latest: &inbox::Latest| latest.addresses.iter().any(|one| addresses.contains(one));
        let mut matching = own.iter().filter(|(_, latest)| same(latest));
        // Computers behind the same router can look alike from outside. Then it isn't certain which one it is.
        let (Some((person, latest)), None) = (matching.next(), matching.next()) else {
            continue;
        };
        let offered = |model: &str| {
            let mut all = latest.models.iter();
            // A Murmur there puts the name of its engine first.
            all.any(|offer| offer.model == model || offer.model.ends_with(&format!("/{model}")))
        };
        let names = node["models"].as_array().into_iter().flatten();
        let names = names.filter_map(|model| model.as_str().or_else(|| model["id"].as_str()));
        found.push(Direct {
            name: name.to_owned(),
            url: url.to_owned(),
            person: person.name.clone(),
            missing: names.filter(|name| !offered(name)).map(Into::into).collect(),
            everywhere: (borrow.iter()).any(|one| one.machine == person.machine && one.project == ANY),
        });
    }
    Ok(found)
}

/// Where a connection goes. This computer itself is never another one.
async fn addresses_of(url: &str) -> Vec<IpAddr> {
    let uri = url.parse::<Uri>().ok();
    let Some(host) = uri.as_ref().and_then(Uri::host) else {
        return Vec::new();
    };
    let host = host.trim_matches(['[', ']']);
    let mut all = match host.parse::<IpAddr>() {
        Ok(address) => vec![address],
        Err(_) => {
            let found = timeout(Duration::from_secs(3), tokio::net::lookup_host((host, 0))).await;
            let found = found.ok().and_then(Result::ok).into_iter().flatten();
            found.map(|address| address.ip()).collect()
        }
    };
    all.iter_mut()
        .for_each(|address| *address = address.to_canonical());
    all.retain(|address| !address.is_loopback() && !address.is_unspecified());
    all
}

/// Asks Murmur to remove one of the entries found above. Murmur changes its own settings.
pub async fn remove_direct(store: &Store, name: &str) -> Result<()> {
    let settings = store.settings()?;
    let known = direct(store, &settings).await?;
    ensure!(
        known.iter().any(|one| one.name == name),
        "Murmur has no such connection any more, or that computer is not connected now"
    );
    let port = settings.models.port(Engine::Murmur);
    let path = format!(
        "/api/v1/providers/nodes/{}",
        utf8_percent_encode(name, NON_ALPHANUMERIC)
    );
    let remove = async {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(connection);
        let request = Request::builder().method("DELETE").uri(path);
        let request = request.header("host", format!("127.0.0.1:{port}"));
        let answer = sender
            .send_request(request.body(Full::<Bytes>::default())?)
            .await?;
        anyhow::Ok(answer.status())
    };
    let status = timeout(Duration::from_secs(10), remove).await;
    let status = status.context("Murmur takes too long to answer")??;
    ensure!(
        status.is_success(),
        "Murmur could not remove it. Nothing was changed; try it on its Providers page"
    );
    // It could also come from a list that Murmur only reads.
    let left = murmur_nodes(&settings).await?;
    ensure!(
        left.iter().all(|node| node["name"].as_str() != Some(name)),
        "Murmur still has this connection. Remove it on its Providers page"
    );
    Ok(())
}

/// Whether Ollama answers at this computer's own address in the network, and not only on the computer itself.
async fn open_ollama(settings: &ModelSettings) -> Option<SocketAddr> {
    // Nothing is sent. This only finds out which address would be used.
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    let address = SocketAddr::new(socket.local_addr().ok()?.ip(), settings.port(Engine::Ollama));
    if address.ip().is_loopback() || address.ip().is_unspecified() {
        return None;
    }
    let ask = async {
        let stream = TcpStream::connect(address).await.ok()?;
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await.ok()?;
        tokio::spawn(connection);
        let request = Request::builder().uri("/").header("host", address.to_string());
        let answer = sender
            .send_request(request.body(Full::<Bytes>::default()).ok()?)
            .await;
        let body = Limited::new(answer.ok()?, 1000).collect().await.ok()?;
        // What it says there is all that is needed to know it.
        body.to_bytes()
            .starts_with(b"Ollama is running")
            .then_some(address)
    };
    timeout(Duration::from_secs(3), ask).await.ok().flatten()
}
