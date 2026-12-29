//! Two machines that use each other's models, with a made-up Murmur and without any outside server.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use iroh::EndpointId;
use iroh::address_lookup::memory::MemoryLookup;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use thisbe::models::{self, Lend, borrow, direct};
use thisbe::network::Network;
use thisbe::projects::{ANY, PRIVATE, Sees};
use thisbe::settings::{Person, Settings};
use thisbe::store::Store;
use thisbe::{daemon, inbox, web};

const PASSWORD: &str = "correct horse battery";
/// Nothing listens there, so a test never reaches a real program.
const NOTHING: u16 = 1;
const PARTS: [&str; 3] = ["data: one\n\n", "data: two\n\n", "data: [DONE]\n\n"];

/// Acts like the parts of Murmur that Thisbe uses, and remembers what it was asked.
#[derive(Default)]
struct Murmur {
    port: u16,
    asked: Mutex<Vec<(HeaderMap, Value)>>,
    open: AtomicUsize,
    not_private: AtomicBool,
    /// Whether another company runs the models now.
    moved: AtomicBool,
}

struct Open(Arc<Murmur>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Murmur {
    async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let murmur = Arc::new(Murmur {
            port,
            ..Murmur::default()
        });
        let health = |State(murmur): State<Arc<Murmur>>| async move {
            match murmur.not_private.load(Ordering::SeqCst) {
                true => Json(json!({"status": "ok"})),
                false => Json(json!({"status": "ok", "private_requests": 1})),
            }
        };
        let models = json!({"data": [
            {"id": "gpu/fast", "place": "own"}, {"id": "gpu/slow", "place": "own"},
            {"id": "gpu/busy", "place": "own"}, {"id": "gpu/broken", "place": "own"},
            {"id": "cloud/big", "place": "hosted"}, {"id": "friend/theirs", "place": "peer"}, {"id": "unknown"},
        ]});
        let router = Router::new()
            .route("/health", get(health))
            .route(
                "/v1/models",
                get(|State(murmur): State<Arc<Murmur>>| async move {
                    let mut models = models;
                    if murmur.moved.load(Ordering::SeqCst) {
                        models["data"][0]["place"] = json!("hosted");
                    }
                    Json(models)
                }),
            )
            .route("/v1/chat/completions", post(Self::chat))
            .with_state(murmur.clone());
        tokio::spawn(axum::serve(listener, router).into_future());
        murmur
    }

    async fn chat(
        State(murmur): State<Arc<Murmur>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        murmur.asked.lock().unwrap().push((headers, body.clone()));
        match body["model"].as_str().unwrap() {
            "gpu/busy" => (StatusCode::TOO_MANY_REQUESTS, "/home/owner is busy").into_response(),
            "gpu/broken" => (StatusCode::INTERNAL_SERVER_ERROR, "/home/owner broke").into_response(),
            "gpu/slow" => {
                murmur.open.fetch_add(1, Ordering::SeqCst);
                let parts = futures_util::stream::unfold((0, Open(murmur)), |(n, open)| async move {
                    if n > 0 {
                        std::future::pending::<()>().await;
                    }
                    Some((Ok::<_, std::io::Error>(Bytes::from(PARTS[0])), (n + 1, open)))
                });
                Body::from_stream(parts).into_response()
            }
            _ => {
                let parts = futures_util::stream::unfold(0, |n| async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    PARTS
                        .get(n)
                        .map(|part| (Ok::<_, std::io::Error>(Bytes::from(*part)), n + 1))
                });
                Body::from_stream(parts).into_response()
            }
        }
    }

    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

/// Acts like Ollama, with models that may be shared and some that may not.
#[derive(Default)]
struct Ollama {
    port: u16,
    asked: Mutex<Vec<(HeaderMap, Value)>>,
    open: Arc<AtomicUsize>,
    /// Requests that arrived where an answer pointed.
    redirected: AtomicUsize,
}

struct Running(Arc<AtomicUsize>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Ollama {
    async fn start() -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ollama = Arc::new(Ollama {
            port: listener.local_addr().unwrap().port(),
            ..Ollama::default()
        });
        let chats = json!(["completion", "tools"]);
        let models = json!({"models": [
            {"name": "fast:7b", "capabilities": chats}, {"name": "slow:7b", "capabilities": chats},
            {"name": "old-version:7b"}, {"name": "broken:7b"}, {"name": "elsewhere:7b"},
            {"name": "embeds:1b", "capabilities": ["embedding"]},
            {"name": "big:cloud"}, {"name": "big:120b-cloud"},
            {"name": "renamed:7b", "remote_host": "https://ollama.example", "capabilities": chats},
            {"name": "renamed:8b", "remote_model": "big"},
        ]});
        let elsewhere = |State(ollama): State<Arc<Ollama>>| async move {
            ollama.redirected.fetch_add(1, Ordering::SeqCst);
            "data: from elsewhere"
        };
        let router = Router::new()
            .route("/api/tags", get(|| async { Json(models) }))
            .route("/v1/chat/completions", post(Self::chat))
            .route("/elsewhere", get(elsewhere).post(elsewhere))
            .with_state(ollama.clone());
        tokio::spawn(axum::serve(listener, router).into_future());
        ollama
    }

    async fn chat(
        State(ollama): State<Arc<Ollama>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> Response {
        ollama.asked.lock().unwrap().push((headers, body.clone()));
        match body["model"].as_str().unwrap() {
            "broken:7b" => (StatusCode::INTERNAL_SERVER_ERROR, "/home/owner broke").into_response(),
            "elsewhere:7b" => (StatusCode::TEMPORARY_REDIRECT, [("location", "/elsewhere")]).into_response(),
            "slow:7b" => {
                ollama.open.fetch_add(1, Ordering::SeqCst);
                let running = Running(ollama.open.clone());
                let parts = futures_util::stream::unfold((0, running), |(n, running)| async move {
                    if n > 0 {
                        std::future::pending::<()>().await;
                    }
                    Some((Ok::<_, std::io::Error>(Bytes::from(PARTS[0])), (n + 1, running)))
                });
                Body::from_stream(parts).into_response()
            }
            _ => PARTS.concat().into_response(),
        }
    }

    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

struct Machine {
    _temp: tempfile::TempDir,
    store: Store,
    project: PathBuf,
}

impl Machine {
    fn new(name: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("the work");
        for folder in ["the work", "private"] {
            let made = Command::new("git")
                .args(["init", "-q"])
                .arg(temp.path().join(folder))
                .status();
            assert!(made.unwrap().success());
        }
        let store = Store::new(temp.path().join("home"));
        store.set_up(name, PASSWORD).unwrap();
        let machine = Machine {
            _temp: temp,
            store,
            project,
        };
        machine.approve(|s| s.projects.add("murmur", &machine.project).unwrap().others = Sees::Everything);
        machine
    }

    fn approve(&self, edit: impl Fn(&mut Settings)) {
        let owner = self.store.owner().unwrap();
        let approver = owner.unlock(PASSWORD).unwrap();
        let edit = |settings: &mut Settings| {
            edit(settings);
            Ok(())
        };
        self.store.change(&owner, &approver, edit).unwrap();
    }

    fn id(&self) -> EndpointId {
        self.store.machine_key().unwrap().public()
    }

    fn lend(&self, to: &Machine, models: &[&str], per_day: usize) {
        self.approve(|s| {
            let new = Lend {
                machine: to.id(),
                project: "murmur".into(),
                models: models.iter().map(ToString::to_string).collect(),
                per_day,
                hours: None,
            };
            s.models.lend(new).unwrap();
        });
    }

    fn borrow(&self, from: &Machine, on: bool) {
        let auto = BTreeSet::from(["gpu/fast".to_owned()]);
        self.approve(|s| s.models.borrow(from.id(), "murmur", on.then(|| auto.clone())));
    }
}

struct Pair {
    asker: Machine,
    owner: Machine,
    murmur: Arc<Murmur>,
    network: Network,
    client: reqwest::Client,
}

impl Pair {
    /// Both machines run and may use everything that is needed, unless a test takes something away.
    async fn new() -> Self {
        let murmur = Murmur::start().await;
        let (asker, owner) = (Machine::new("Alex"), Machine::new("Sam O’Neil"));
        for (one, other, name) in [(&asker, &owner, "Sam O’Neil"), (&owner, &asker, "Alex")] {
            one.approve(|s| {
                let person = Person::new(name.into(), other.id(), String::new());
                s.people.add(person).unwrap();
                s.models.murmur_port = Some(murmur.port);
                s.models.ollama_port = Some(NOTHING);
            });
        }
        let network = Network::Private(MemoryLookup::new());
        for machine in [&asker, &owner] {
            tokio::spawn(daemon::run(
                machine.store.clone(),
                network.clone(),
                std::future::pending(),
            ));
        }
        Pair {
            asker,
            owner,
            murmur,
            network,
            client: {
                // Not used, because nothing here is encrypted, but it wants one.
                #[allow(deprecated)]
                let _ = rustls::crypto::ring::default_provider().install_default();
                reqwest::Client::new()
            },
        }
    }

    async fn ready() -> Self {
        let pair = Self::new().await;
        let all = ["gpu/fast", "gpu/slow", "gpu/busy", "gpu/broken"];
        pair.owner.lend(&pair.asker, &all, 0);
        pair.asker.borrow(&pair.owner, true);
        pair.wait("all models", async || {
            let models = pair.models().await;
            models.len() == 4 && models.iter().all(|model| model["available"] == true)
        })
        .await;
        pair
    }

    async fn wait(&self, what: &str, check: impl AsyncFn() -> bool) {
        let start = Instant::now();
        while !check().await {
            assert!(
                start.elapsed() < Duration::from_secs(25),
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn models(&self) -> Vec<Value> {
        let Ok(Some(access)) = borrow::access(&self.asker.store) else {
            return Vec::new();
        };
        let request = self.client.get(format!("{}/v1/peers", access.url));
        let request = request
            .bearer_auth(access.key)
            .header("x-thisbe-folder", encode(&self.asker.project));
        let Ok(answer) = request.send().await else {
            return Vec::new();
        };
        assert_eq!(answer.status(), 200);
        assert_eq!(answer.headers()["x-thisbe-project"], "murmur");
        let answer: Value = serde_json::from_slice(&answer.bytes().await.unwrap()).unwrap();
        let first = &answer["peers"][0];
        if !first.is_null() {
            assert_eq!(first["id"], "sam-o-neil");
            assert_eq!(first["person"], "Sam O’Neil");
            assert_eq!(first["owner"], "Sam O’Neil");
        }
        first["models"].as_array().cloned().unwrap_or_default()
    }

    async fn lending(&self) -> Option<Value> {
        let access = borrow::access(&self.owner.store).unwrap()?;
        let response = self
            .client
            .get(format!("{}/v1/lending", access.url))
            .bearer_auth(access.key)
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .ok()?;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        Some(serde_json::from_slice(&response.bytes().await.unwrap()).unwrap())
    }

    /// The owner has only Ollama, and lends these models to the asker.
    async fn with_ollama(models: &[&str]) -> (Self, Arc<Ollama>) {
        let (pair, ollama) = (Self::new().await, Ollama::start().await);
        pair.owner.approve(|s| {
            s.models.murmur_port = Some(NOTHING);
            s.models.ollama_port = Some(ollama.port);
        });
        pair.owner.lend(&pair.asker, models, 0);
        pair.asker.borrow(&pair.owner, true);
        pair.wait("Ollama's models", async || {
            pair.models().await.iter().any(|model| model["available"] == true)
        })
        .await;
        (pair, ollama)
    }

    async fn ask_in(&self, folder: Option<&Path>, model: &str, text: &str) -> reqwest::Response {
        let extra = json!({"messages": [{"role": "user", "content": text}]});
        self.ask_from(&self.asker, folder, model, extra).await
    }

    async fn ask_from(
        &self,
        asker: &Machine,
        folder: Option<&Path>,
        model: &str,
        extra: Value,
    ) -> reqwest::Response {
        let access = borrow::access(&asker.store).unwrap().unwrap();
        let mut body = json!({"model": model, "stream": true, "user": "alex"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let mut request = self
            .client
            .post(format!("{}/v1/peers/sam-o-neil/chat/completions", access.url))
            .bearer_auth(access.key)
            .body(body.to_string());
        if let Some(folder) = folder {
            request = request.header("x-thisbe-folder", encode(folder));
        }
        request.send().await.unwrap()
    }

    async fn ask(&self, model: &str, text: &str) -> reqwest::Response {
        self.ask_in(Some(&self.asker.project), model, text).await
    }

    /// The status and code of a refusal.
    async fn refused(&self, model: &str) -> (u16, String) {
        refusal(self.ask(model, "hi").await).await
    }
}

fn encode(folder: &Path) -> String {
    utf8_percent_encode(folder.to_str().unwrap(), NON_ALPHANUMERIC).to_string()
}

async fn refusal(answer: reqwest::Response) -> (u16, String) {
    let status = answer.status().as_u16();
    let text = answer.text().await.unwrap();
    assert!(!text.contains("/home"), "{text}");
    let body: Value = serde_json::from_str(&text).unwrap_or_default();
    (status, body["error"]["code"].as_str().unwrap_or(&text).to_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lent_model_answers_and_only_what_is_needed_is_sent() {
    let pair = Pair::ready().await;
    let models = pair.models().await;
    let fast = models.iter().find(|model| model["id"] == "gpu/fast").unwrap();
    assert_eq!(
        *fast,
        json!({"id": "gpu/fast", "project": "murmur", "auto": true, "available": true, "reason": null})
    );
    assert!(models.iter().filter(|model| model["auto"] == true).count() == 1);

    // From a folder inside the project too.
    let inside = pair.asker.project.join("src");
    std::fs::create_dir(&inside).unwrap();
    let answer = pair.ask_in(Some(&inside), "gpu/fast", "a question").await;
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.headers()["content-type"], "text/event-stream");
    assert_eq!(answer.headers()["x-thisbe-person"], "Sam%20O%E2%80%99Neil");
    assert_eq!(answer.headers()["x-thisbe-model"], "gpu%2Ffast");
    assert_eq!(answer.text().await.unwrap(), PARTS.concat());

    let (headers, body) = pair.murmur.asked.lock().unwrap().pop().unwrap();
    assert_eq!(headers["x-murmur-private"], "1");
    assert_eq!(headers["x-murmur-peer"], "Alex");
    assert_eq!(headers["x-murmur-peer-nodes"], "1");
    assert_eq!(headers["x-murmur-peer-models"], "4");
    let expected = json!({"model": "gpu/fast", "stream": true,
        "messages": [{"role": "user", "content": "a question"}]});
    assert_eq!(body, expected);
    assert!(!format!("{headers:?}").contains("work"), "{headers:?}");

    // Counted on both sides, and the text is nowhere.
    for (machine, lent) in [(&pair.asker, false), (&pair.owner, true)] {
        let used = models::used_today(&machine.store).unwrap();
        assert_eq!(used.len(), 1);
        assert_eq!((used[0].lent, used[0].requests), (lent, 1));
        let found = Command::new("grep")
            .args(["-rl", "a question"])
            .arg(machine._temp.path())
            .output();
        if let Ok(found) = found {
            assert!(found.stdout.is_empty(), "{found:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn swarm_counts_only_working_models_lent_to_this_machine_for_this_project() {
    let pair = Pair::new().await;
    let alex = pair.asker.id();
    let other = iroh::SecretKey::from_bytes(&[7; 32]).public();
    pair.owner.approve(|s| {
        let private = pair.owner.project.with_file_name("private");
        s.projects.add("other", &private).unwrap().others = Sees::Everything;
        s.people
            .add(Person::new("Alex".into(), other, String::new()))
            .unwrap();
        for (machine, project, model) in [(other, "murmur", "gpu/busy"), (alex, "other", "gpu/broken")] {
            s.models
                .lend(Lend {
                    machine,
                    project: project.into(),
                    models: BTreeSet::from([model.into()]),
                    per_day: 0,
                    hours: None,
                })
                .unwrap();
        }
    });
    pair.owner
        .lend(&pair.asker, &["gpu/fast", "gpu/slow", "gpu/gone"], 0);
    pair.asker.borrow(&pair.owner, true);
    pair.wait("two working models", async || {
        pair.models()
            .await
            .iter()
            .filter(|m| m["available"] == true)
            .count()
            == 2
    })
    .await;
    let check = async |count: &str| {
        let answer = pair.ask("gpu/fast", "hi").await;
        assert_eq!(answer.status(), 200);
        assert!(!answer.headers().contains_key("x-murmur-peer-models"));
        assert_eq!(answer.text().await.unwrap(), PARTS.concat());
        let (headers, _) = pair.murmur.asked.lock().unwrap().pop().unwrap();
        assert_eq!(headers["x-murmur-peer-nodes"], "1");
        assert_eq!(headers["x-murmur-peer-models"], count);
    };
    check("2").await;
    pair.owner.lend(&pair.asker, &["gpu/fast"], 0);
    pair.wait("a smaller grant", async || pair.models().await.len() == 1)
        .await;
    check("1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lender_sees_the_connected_peer_between_requests_and_until_revocation() {
    let pair = Pair::new().await;
    pair.owner.lend(&pair.asker, &["gpu/fast", "gpu/gone"], 0);
    pair.asker.borrow(&pair.owner, true);
    // Only lending on the owner's side. No inference request is needed to establish presence.
    pair.wait("the owner's view of the idle peer", async || {
        pair.lending()
            .await
            .is_some_and(|body| body["peers"][0]["grants"][0]["state"] == "ready")
    })
    .await;
    let body = pair.lending().await.unwrap();
    let peer = &body["peers"][0];
    let since = peer["connected_at"].as_u64().unwrap();
    let seen = peer["last_seen"].as_u64().unwrap();
    assert!(since > 0 && since <= seen && seen <= thisbe::store::now());
    assert_eq!(
        body,
        json!({"peers": [{
            "person": "Alex", "connected_at": since, "last_seen": seen,
            "grants": [
                {"project": "murmur", "model": "gpu/fast", "state": "ready"},
                {"project": "murmur", "model": "gpu/gone", "state": "unavailable"}
            ]
        }]})
    );

    let access = borrow::access(&pair.owner.store).unwrap().unwrap();
    let url = format!("{}/v1/lending", access.url);
    let get = || pair.client.get(&url).timeout(Duration::from_secs(2));
    let status = async |request: reqwest::RequestBuilder| request.send().await.unwrap().status();
    assert_eq!(status(get()).await, 401);
    assert_eq!(status(get().bearer_auth("wrong")).await, 401);
    let signed = || get().bearer_auth(&access.key);
    assert_eq!(status(signed().header("origin", "http://example.com")).await, 403);
    assert_eq!(status(signed().header("host", "example.com")).await, 403);

    pair.owner.lend(&pair.asker, &["gpu/fast"], 0);
    for (paused, state) in [(true, "paused"), (false, "ready")] {
        models::pause(&pair.owner.store, paused).unwrap();
        pair.wait(state, async || {
            let Some(body) = pair.lending().await else {
                return false;
            };
            let peer = &body["peers"][0];
            peer["connected_at"] == since
                && peer["grants"] == json!([{"project": "murmur", "model": "gpu/fast", "state": state}])
        })
        .await;
    }

    // Keep the listener running in the opposite direction so removal must yield an empty list.
    pair.owner.borrow(&pair.asker, true);
    pair.owner.lend(&pair.asker, &[], 0);
    pair.wait("the peer's removal", async || {
        pair.lending().await == Some(json!({"peers": []}))
    })
    .await;
    pair.owner.borrow(&pair.asker, false);
    pair.wait("the listener to stop", async || {
        borrow::access(&pair.owner.store).unwrap().is_none()
    })
    .await;
    assert_eq!(pair.murmur.asked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_leaves_without_permission_on_both_sides() {
    let pair = Pair::new().await;
    pair.owner.lend(&pair.asker, &["gpu/fast"], 0);
    // The owner's side is not enough: there isn't even anything to ask.
    let latest = || inbox::latest(&pair.asker.store, &pair.owner.id()).unwrap();
    pair.wait("the offer", async || !latest().models.is_empty()).await;
    assert_eq!(borrow::access(&pair.asker.store).unwrap(), None);

    pair.asker.borrow(&pair.owner, true);
    pair.wait("a model", async || {
        pair.models().await.iter().any(|model| model["available"] == true)
    })
    .await;
    let private = pair.asker.project.with_file_name("private");
    for folder in [
        None,
        Some(private.as_path()),
        Some(Path::new("relative")),
        Some(Path::new("/")),
    ] {
        let answer = pair.ask_in(folder, "gpu/fast", "hi").await;
        assert_eq!(
            refusal(answer).await,
            (403, "project_unknown".into()),
            "{folder:?}"
        );
    }
    let access = borrow::access(&pair.asker.store).unwrap().unwrap();
    for folder in [None, Some(&private)] {
        let request = pair.client.get(format!("{}/v1/peers", access.url));
        let mut request = request.bearer_auth(&access.key);
        if let Some(folder) = folder {
            request = request.header("x-thisbe-folder", encode(folder));
        }
        let answer = request.send().await.unwrap();
        assert_eq!(refusal(answer).await, (403, "project_unknown".into()));
    }
    assert_eq!(pair.refused("gpu/slow").await, (403, "model_off".into()));
    assert_eq!(pair.refused("cloud/big").await, (403, "model_off".into()));
    let key = format!("the key is AKIA{}", "ABCDEFGHIJKLMNOP");
    let answer = pair.ask("gpu/fast", &key).await;
    assert_eq!(refusal(answer).await, (403, "secret_found".into()));
    assert_eq!(pair.murmur.asked(), 0);

    // The asker's settings are read again for every request.
    pair.asker.approve(|s| {
        s.projects.add("other", &private).unwrap().others = Sees::Everything;
        s.models.borrow(pair.owner.id(), "murmur", None);
        s.models
            .borrow(pair.owner.id(), "other", Some(BTreeSet::default()));
    });
    assert_eq!(pair.refused("gpu/fast").await, (403, "project_off".into()));

    pair.asker.borrow(&pair.owner, true);
    pair.owner.lend(&pair.asker, &[], 0);
    pair.wait("the end of the offer", async || latest().models.is_empty())
        .await;
    assert_eq!(pair.refused("gpu/fast").await, (403, "model_off".into()));
    assert_eq!(pair.murmur.asked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn models_keep_working_when_a_project_gets_another_name() {
    let pair = Pair::ready().await;
    pair.owner.lend(&pair.asker, &["gpu/fast"], 2);
    pair.wait("the limit", async || {
        pair.owner.store.settings().unwrap().models.lend[0].per_day == 2
    })
    .await;
    assert_eq!(pair.ask("gpu/fast", "hi").await.status(), 200);

    pair.owner
        .approve(|s| s.rename_project("murmur", "whisper").unwrap());
    thisbe::models::rename_used(&pair.owner.store, "murmur", "whisper").unwrap();
    let theirs = || inbox::latest(&pair.asker.store, &pair.owner.id()).unwrap();
    pair.wait("the new name", async || {
        theirs().models.iter().any(|offer| offer.project == "whisper")
            && theirs().projects.iter().any(|one| one.name == "whisper")
    })
    .await;
    assert!(pair.models().await.iter().any(|model| model["available"] == true));
    assert_eq!(pair.ask("gpu/fast", "hi").await.status(), 200);
    // The limit counts on under the new name.
    assert_eq!(pair.refused("gpu/fast").await, (429, "limit_reached".into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owner_checks_everything_again() {
    let pair = Pair::ready().await;
    // The asker's machine still believes in the old offer, as a changed one would.
    let machine = pair.owner.id();
    let old = inbox::latest(&pair.asker.store, &machine).unwrap();
    let pretend = || {
        let all = old.models.clone();
        inbox::save(&pair.asker.store, &machine, None, Vec::new(), all).unwrap();
    };
    pair.owner.lend(&pair.asker, &["gpu/slow"], 0);
    tokio::time::sleep(Duration::from_secs(4)).await;
    pretend();
    assert_eq!(pair.refused("gpu/fast").await, (403, "model_off".into()));

    pair.owner.lend(&pair.asker, &["gpu/fast", "gpu/slow"], 0);
    models::pause(&pair.owner.store, true).unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    pretend();
    assert_eq!(pair.refused("gpu/fast").await, (503, "paused".into()));
    models::pause(&pair.owner.store, false).unwrap();

    // An older Murmur that would save the text gets nothing, even if it was only just started.
    pair.wait("the end of the pause", async || {
        pretend();
        pair.ask("gpu/fast", "hi").await.status() == 200
    })
    .await;
    let before = pair.murmur.asked();
    pair.murmur.moved.store(true, Ordering::SeqCst);
    assert_eq!(pair.refused("gpu/fast").await, (503, "unavailable".into()));
    pair.murmur.moved.store(false, Ordering::SeqCst);
    pair.murmur.not_private.store(true, Ordering::SeqCst);
    pretend();
    assert_eq!(pair.refused("gpu/fast").await, (503, "unavailable".into()));
    assert_eq!(pair.murmur.asked(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_and_problems_are_told_without_details() {
    let pair = Pair::ready().await;
    assert_eq!(pair.refused("gpu/busy").await, (429, "owner_busy".into()));
    assert_eq!(pair.refused("gpu/broken").await, (503, "unavailable".into()));
    // Neither counts, because the model did nothing.
    pair.owner.lend(
        &pair.asker,
        &["gpu/fast", "gpu/slow", "gpu/busy", "gpu/broken"],
        2,
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    for _ in 0..2 {
        let answer = pair.ask("gpu/fast", "hi").await;
        assert_eq!(answer.status(), 200);
        answer.bytes().await.unwrap();
    }
    assert_eq!(pair.refused("gpu/fast").await, (429, "limit_reached".into()));

    let access = borrow::access(&pair.asker.store).unwrap().unwrap();
    let url = format!("{}/v1/peers", access.url);
    let get = |key: &str| pair.client.get(&url).bearer_auth(key);
    let status = async |request: reqwest::RequestBuilder| request.send().await.unwrap().status();
    let folder = encode(&pair.asker.project);
    assert_eq!(
        status(get(&access.key).header("x-thisbe-folder", &folder)).await,
        200
    );
    // Without anyone naming the model, only the ticked one is used.
    let automatic = async |model: &str| {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
        let request = pair
            .client
            .post(format!("{url}/sam-o-neil/chat/completions"))
            .bearer_auth(&access.key)
            .header("x-thisbe-folder", &folder)
            .header("x-thisbe-auto", "1")
            .body(body.to_string());
        refusal(request.send().await.unwrap()).await
    };
    assert_eq!(automatic("gpu/slow").await, (403, "model_off".into()));
    assert_eq!(automatic("gpu/fast").await, (429, "limit_reached".into()));
    assert_eq!(status(get("wrong")).await, 401);
    assert_eq!(status(pair.client.get(&url)).await, 401);
    assert_eq!(
        status(get(&access.key).header("origin", "http://example.com")).await,
        403
    );
    assert_eq!(status(get(&access.key).header("host", "example.com")).await, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_and_taking_back_end_a_running_answer() {
    let pair = Pair::ready().await;
    let running = async |expected: usize| {
        pair.wait("the model to start or stop", async || {
            pair.murmur.open.load(Ordering::SeqCst) == expected
        })
        .await;
    };
    // The program that asked goes away.
    let mut answer = pair.ask("gpu/slow", "hi").await;
    assert_eq!(answer.chunk().await.unwrap().unwrap(), PARTS[0]);
    running(1).await;
    drop(answer);
    running(0).await;

    // Either side takes it back. A part must not look like the whole answer.
    let owner_pauses = || models::pause(&pair.owner.store, true).unwrap();
    let asker_stops = || pair.asker.borrow(&pair.owner, false);
    let ways: [&dyn Fn(); 2] = [&owner_pauses, &asker_stops];
    for way in ways {
        let mut answer = pair.ask("gpu/slow", "hi").await;
        // The news that the pause is over can take a moment.
        while answer.status() != 200 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            answer = pair.ask("gpu/slow", "hi").await;
        }
        assert_eq!(answer.chunk().await.unwrap().unwrap(), PARTS[0]);
        running(1).await;
        let start = Instant::now();
        way();
        let end = tokio::time::timeout(Duration::from_secs(10), answer.chunk()).await;
        assert!(end.expect("it goes on").is_err(), "it looks complete");
        assert!(start.elapsed() < Duration::from_secs(5));
        running(0).await;
        models::pause(&pair.owner.store, false).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_project_that_is_not_shared_can_use_models_without_being_named() {
    let pair = Pair::ready().await;
    let folder = pair.asker.project.parent().unwrap().join("private");
    let inside = folder.join("src");
    std::fs::create_dir(&inside).unwrap();
    let ask = async |model: &str| pair.ask_in(Some(&inside), model, "a question").await;
    let unknown = (403, "project_unknown".to_owned());
    assert_eq!(refusal(ask("gpu/fast").await).await, unknown);

    // The asker's choice alone is not enough, and neither is what the owner allowed for shared projects.
    let use_it = |s: &mut Settings| {
        let auto = BTreeSet::from(["gpu/fast".to_owned()]);
        s.borrow_private(pair.owner.id(), "secret plan", Some(&folder), auto)
            .unwrap();
    };
    pair.asker.approve(use_it);
    let model_off = (403, "model_off".to_owned());
    pair.wait("the folder to be known", async || {
        refusal(ask("gpu/fast").await).await == model_off
    })
    .await;
    assert_eq!(pair.murmur.asked(), 0);

    let lend = |models: &[&str]| {
        pair.owner.approve(|s| {
            let new = Lend {
                machine: pair.asker.id(),
                project: PRIVATE.into(),
                models: models.iter().map(ToString::to_string).collect(),
                per_day: 1,
                hours: None,
            };
            s.models.lend(new).unwrap();
        });
    };
    lend(&["gpu/fast"]);
    pair.wait("the answer", async || ask("gpu/fast").await.status() == 200)
        .await;
    // It has its own limit and its own models.
    assert_eq!(refusal(ask("gpu/fast").await).await.1, "limit_reached");
    assert_eq!(refusal(ask("gpu/slow").await).await, model_off);
    assert_eq!(pair.ask("gpu/fast", "a question").await.status(), 200);

    // Programs here get the name, but the owner's side has it nowhere.
    let access = borrow::access(&pair.asker.store).unwrap().unwrap();
    let listed = pair.client.get(format!("{}/v1/peers", access.url));
    let listed = listed
        .bearer_auth(access.key)
        .header("x-thisbe-folder", encode(&inside));
    let listed = listed.send().await.unwrap();
    assert_eq!(listed.headers()["x-thisbe-project"], "secret%20plan");
    let listed: Value = serde_json::from_slice(&listed.bytes().await.unwrap()).unwrap();
    let models = listed["peers"][0]["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["project"], "secret plan");
    let used = |machine: &Machine, lent: bool| {
        let all = models::used_today(&machine.store).unwrap();
        let mut names: Vec<_> = (all.into_iter().filter(|one| one.lent == lent))
            .map(|one| (one.project, one.requests))
            .collect();
        names.sort();
        names
    };
    assert_eq!(
        used(&pair.asker, false),
        [("murmur".into(), 1), ("secret plan".into(), 1)]
    );
    assert_eq!(
        used(&pair.owner, true),
        [(PRIVATE.to_owned(), 1), ("murmur".into(), 1)]
    );
    assert_nowhere(&pair.owner.project.parent().unwrap().join("home"), "secret plan");
    let asked = format!("{:?}", pair.murmur.asked.lock().unwrap());
    assert!(!asked.contains("secret"), "{asked}");

    // Shared between the asker's own computers it goes on like that, because the owner gets nothing of it.
    pair.asker
        .approve(|s| s.share_project("secret plan", &folder).unwrap());
    lend(&["gpu/slow"]);
    pair.wait("the other model", async || {
        // Today's limit still counts, which is another answer than for a model that isn't allowed.
        refusal(ask("gpu/slow").await).await.1 == "limit_reached"
    })
    .await;
    assert_nowhere(&pair.owner.project.parent().unwrap().join("home"), "secret plan");
    // Once they may know the project, it needs a permission of its own.
    pair.asker
        .approve(|s| s.show("secret plan", pair.owner.id(), Sees::Tasks).unwrap());
    assert_eq!(refusal(ask("gpu/slow").await).await, model_off);
    pair.asker.approve(|s| {
        s.remove_project("secret plan").unwrap();
        use_it(s);
    });
    lend(&["gpu/fast"]);

    // Either side can end it.
    pair.asker
        .approve(|s| s.models.borrow(pair.owner.id(), "secret plan", None));
    assert_eq!(
        pair.asker.store.settings().unwrap().models.private.iter().count(),
        0
    );
    assert_eq!(refusal(ask("gpu/fast").await).await, unknown);
    pair.asker.approve(use_it);
    lend(&[]);
    pair.wait("the owner's no", async || {
        refusal(ask("gpu/fast").await).await == model_off
    })
    .await;
    assert_eq!(pair.murmur.asked(), 2);
}

fn assert_nowhere(folder: &Path, text: &str) {
    let mut files = 0;
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if let Ok(content) = std::fs::read(&path) {
                files += 1;
                assert!(
                    !String::from_utf8_lossy(&content).contains(text),
                    "{}",
                    path.display()
                );
            }
        }
    }
    assert!(files > 3);
}

#[test]
fn a_project_is_either_shared_or_private() {
    let (alex, sam) = (Machine::new("Alex"), Machine::new("Sam"));
    let kim = Machine::new("Kim");
    for (other, name) in [(&sam, "Sam"), (&kim, "Kim")] {
        alex.approve(|s| {
            let person = Person::new(name.into(), other.id(), String::new());
            s.people.add(person).map(drop).unwrap();
        });
    }
    let folder = alex.project.parent().unwrap().join("private");
    let mut s = alex.store.settings().unwrap();
    let private = |s: &mut Settings, name: &str, folder: Option<&Path>, who: &Machine| {
        s.borrow_private(who.id(), name, folder, BTreeSet::new())
    };
    for (name, folder) in [
        ("murmur", Some(&*folder)),
        ("other", Some(&*alex.project)),
        (PRIVATE, Some(&*folder)),
        ("plan", None),
    ] {
        assert!(private(&mut s, name, folder, &sam).is_err(), "{name}");
    }
    assert_eq!(s.models, models::ModelSettings::default());

    private(&mut s, "plan", Some(&folder), &sam).unwrap();
    // The same folder stays one project, whoever's models it uses.
    private(&mut s, "again", Some(&folder), &kim).unwrap();
    let names = |s: &Settings| {
        s.models
            .private
            .iter()
            .map(|p| p.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&s), ["plan"]);
    assert!(s.share_project("plan", &alex.project).is_err());
    assert!(s.share_project(PRIVATE, &folder).is_err());
    assert_eq!(s.projects.iter().count(), 1);

    // Shared, it keeps using their models, and they still don't learn that it exists.
    let mut shared = s.clone();
    shared.share_project("shared", &folder).unwrap();
    assert!(names(&shared).is_empty());
    let uses = shared.models.borrow.iter().map(|one| &*one.project);
    assert_eq!(uses.collect::<Vec<_>>(), ["shared", "shared"]);
    for person in shared.people.iter() {
        assert_eq!(shared.projects.sees(person, "shared"), Sees::Nothing);
    }

    s.remove_person("Sam").unwrap();
    assert_eq!(names(&s), ["plan"]);
    s.remove_person("Kim").unwrap();
    assert_eq!(s.models, models::ModelSettings::default());
    s.share_project("shared", &folder).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_a_person_or_project_forgets_the_permissions() {
    let (alex, sam) = (Machine::new("Alex"), Machine::new("Sam"));
    let allow = || {
        alex.lend(&sam, &["gpu/fast"], 0);
        alex.borrow(&sam, true);
    };
    let add = |s: &mut Settings| {
        let person = Person::new("Sam".into(), sam.id(), String::new());
        s.people.add(person).unwrap();
    };
    alex.approve(add);
    allow();
    alex.approve(|s| s.remove_project("murmur").unwrap());
    let nothing = models::ModelSettings::default();
    assert_eq!(alex.store.settings().unwrap().models, nothing);
    allow();
    alex.approve(|s| s.remove_person("Sam").unwrap());
    assert_eq!(alex.store.settings().unwrap().models, nothing);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_page_only_lends_own_models_and_needs_the_password() {
    let pair = Pair::new().await;
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let link = web::turn_on(&pair.owner.store, Some(port)).unwrap().link();
    let key = link.split_once('#').unwrap().1;
    let send = |path: &str, body: Option<Value>| {
        let url = format!("http://127.0.0.1:{port}/api/{path}");
        let request = match body {
            Some(body) => pair
                .client
                .post(url)
                .header("content-type", "application/json")
                .body(body.to_string()),
            None => pair.client.get(url),
        };
        let request = request.bearer_auth(key);
        async move {
            let answer = request.send().await.ok()?;
            let status = answer.status().as_u16();
            Some((
                status,
                serde_json::from_slice::<Value>(&answer.bytes().await.ok()?).ok()?,
            ))
        }
    };
    pair.wait("the page", async || send("state", None).await.is_some())
        .await;

    // Removing something in Murmur needs the password too.
    let remove = json!({"name": "old", "password": "wrong password"});
    let (status, answer) = send("do/remove-direct", Some(remove)).await.unwrap();
    assert!(
        status != 200 && !answer.to_string().contains("Murmur"),
        "{answer}"
    );

    let (_, found) = send("do/find-models", Some(json!({}))).await.unwrap();
    assert_eq!(
        found["models"],
        json!(["gpu/broken", "gpu/busy", "gpu/fast", "gpu/slow"])
    );
    pair.murmur.moved.store(true, Ordering::SeqCst);
    let (_, changed) = send("do/find-models", Some(json!({}))).await.unwrap();
    assert_eq!(changed["models"], json!(["gpu/broken", "gpu/busy", "gpu/slow"]));
    pair.murmur.moved.store(false, Ordering::SeqCst);
    let (_, restored) = send("do/find-models", Some(json!({}))).await.unwrap();
    assert_eq!(restored["models"], found["models"]);

    let lend = |models: Value, password: &str| {
        send(
            "do/lend-models",
            Some(
                json!({"person": "Alex", "name": "murmur", "models": models, "per_day": 5,
                "hours": [22, 7], "password": password}),
            ),
        )
    };
    let rules = || pair.owner.store.settings().unwrap().models.lend;
    for (models, password) in [
        (json!(["cloud/big"]), PASSWORD),
        (json!(["gpu/fast", "friend/theirs"]), PASSWORD),
        (json!(["unknown"]), PASSWORD),
        (json!(["gpu/fast"]), "wrong password"),
    ] {
        assert_eq!(lend(models, password).await.unwrap().0, 400);
        assert_eq!(rules(), []);
    }
    let (status, answer) = lend(json!(["gpu/fast"]), PASSWORD).await.unwrap();
    assert_eq!(status, 200, "{answer}");
    assert_eq!((rules()[0].per_day, rules()[0].hours), (5, Some((22, 7))));

    let pause = |on: bool| send("do/pause-models", Some(json!({"on": on})));
    pause(true).await.unwrap();
    let (_, state) = send("state", None).await.unwrap();
    assert_eq!(state["models"]["paused"], true);
    assert_eq!(state["models"]["lend"][0]["models"], json!(["gpu/fast"]));
    pause(false).await.unwrap();
    assert!(!models::is_paused(&pair.owner.store));

    // Taking it back works without Murmur too.
    pair.murmur.not_private.store(true, Ordering::SeqCst);
    assert_eq!(lend(json!(["gpu/slow"]), PASSWORD).await.unwrap().0, 400);
    assert_eq!(lend(json!([]), PASSWORD).await.unwrap().0, 200);
    assert_eq!(rules(), []);

    let borrow = |on: bool, password: &str| {
        send(
            "do/borrow-models",
            Some(
                json!({"person": "Alex", "name": "murmur", "on": on, "models": ["x"], "password": password}),
            ),
        )
    };
    // A private project is chosen by its folder.
    let folder = pair.owner.project.parent().unwrap().join("private");
    let hide = |on: bool| {
        send(
            "do/borrow-models",
            Some(
                json!({"person": "Alex", "name": "plan", "folder": if on { json!(folder) } else { json!("") },
                "on": on, "models": [], "password": PASSWORD}),
            ),
        )
    };
    assert_eq!(hide(true).await.unwrap().0, 200);
    let (_, state) = send("state", None).await.unwrap();
    assert_eq!(state["models"]["private"][0]["name"], "plan");
    assert_eq!(state["projects"].as_array().unwrap().len(), 1);
    // It can be ticked for someone else, together with others, and all of it counts or nothing.
    let sam = Machine::new("Sam").id();
    pair.owner.approve(|s| {
        s.people
            .add(Person::new("Sam".into(), sam, String::new()))
            .unwrap();
    });
    let tick = |projects: Value| {
        let body = json!({"person": "Sam", "projects": projects, "name": "", "folder": "",
            "on": true, "models": ["x"], "password": PASSWORD});
        send("do/borrow-models", Some(body))
    };
    let sams = || {
        let settings = pair.owner.store.settings().unwrap();
        let person = settings.people.with_machine(&sam).unwrap();
        settings.models.borrowed(person, "plan").map(|one| one.auto.len())
    };
    // Permission for all projects is only for the person's own computers.
    let any = |action: &str| {
        let body = json!({"person": "Sam", "name": ANY, "on": true, "models": [], "per_day": 0, "password": PASSWORD});
        send(action, Some(body))
    };
    for action in ["do/lend-models", "do/borrow-models"] {
        let (status, answer) = any(action).await.unwrap();
        assert!(
            status == 400 && answer.to_string().contains("own computers"),
            "{answer}"
        );
    }
    for wrong in [json!(["plan", "unknown"]), json!(["murmur"]), json!([])] {
        assert_eq!(tick(wrong).await.unwrap().0, 400);
        assert_eq!(sams(), None);
    }
    assert_eq!(tick(json!(["plan"])).await.unwrap().0, 200);
    assert_eq!(sams(), Some(1));
    pair.owner.approve(|s| s.models.borrow(sam, "plan", None));
    assert_eq!(hide(false).await.unwrap().0, 200);
    let (_, state) = send("state", None).await.unwrap();
    assert_eq!(state["models"]["private"], json!([]));

    let borrows = || pair.owner.store.settings().unwrap().models.borrow.len();
    assert_eq!(borrow(true, "wrong password").await.unwrap().0, 400);
    assert_eq!(borrows(), 0);
    assert_eq!(borrow(true, PASSWORD).await.unwrap().0, 200);
    assert_eq!(borrows(), 1);
    assert_eq!(borrow(false, PASSWORD).await.unwrap().0, 200);
    assert_eq!(borrows(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn ollama_alone_is_enough_and_gets_only_what_is_needed() {
    let all = [
        "fast:7b",
        "old-version:7b",
        "broken:7b",
        "elsewhere:7b",
        "embeds:1b",
        "big:cloud",
        "big:120b-cloud",
        "renamed:7b",
        "renamed:8b",
        "fast",
    ];
    let (pair, ollama) = Pair::with_ollama(&all).await;
    // Even when it was allowed by name, nothing that runs elsewhere or can't chat is offered.
    let models = pair.models().await;
    let ready = models.iter().filter(|model| model["available"] == true);
    let ready: BTreeSet<_> = ready.map(|model| model["id"].as_str().unwrap()).collect();
    assert_eq!(
        ready,
        BTreeSet::from(["broken:7b", "elsewhere:7b", "fast:7b", "old-version:7b"])
    );
    for model in [
        "embeds:1b",
        "big:cloud",
        "big:120b-cloud",
        "renamed:7b",
        "renamed:8b",
        "fast",
    ] {
        assert_eq!(pair.refused(model).await, (503, "unavailable".into()), "{model}");
    }
    assert_eq!(pair.refused("slow:7b").await, (403, "model_off".into()));
    assert_eq!(ollama.asked(), 0);

    let folder = pair.asker.project.clone();
    let extra = json!({"no_think": true, "keep_alive": -1, "options": {"num_gpu": 0}, "api_key": "x",
        "messages": [{"role": "user", "content": "a wombat question", "images": ["x"]}]});
    let answer = pair.ask_from(&pair.asker, Some(&folder), "fast:7b", extra).await;
    assert_eq!(answer.status(), 200);
    assert_eq!(answer.text().await.unwrap(), PARTS.concat());
    let (headers, body) = ollama.asked.lock().unwrap()[0].clone();
    let expected = json!({"model": "fast:7b", "stream": true, "reasoning_effort": "none",
        "messages": [{"role": "user", "content": "a wombat question"}]});
    assert_eq!(body, expected);
    // Neither who asks nor from where.
    let names: BTreeSet<_> = headers.keys().map(|name| name.as_str()).collect();
    assert_eq!(names, BTreeSet::from(["content-length", "content-type", "host"]));
    assert_nowhere(&pair.owner.project.parent().unwrap().join("home"), "wombat");

    // Problems are told without details, nothing is tried twice, and no redirect is followed.
    let before = ollama.asked();
    assert_eq!(pair.refused("broken:7b").await, (503, "unavailable".into()));
    assert_eq!(pair.refused("elsewhere:7b").await, (503, "unavailable".into()));
    assert_eq!(ollama.asked(), before + 2);
    assert_eq!(ollama.redirected.load(Ordering::SeqCst), 0);
    assert_eq!(models::used_today(&pair.owner.store).unwrap()[0].requests, 1);
    assert_eq!(pair.murmur.asked(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_both_programs_only_murmur_is_used() {
    let (pair, ollama) = Pair::with_ollama(&["fast:7b", "gpu/fast"]).await;
    let ready = async |id: &str| {
        let models = pair.models().await;
        let mut found = models.iter().filter(|model| model["available"] == true);
        found.next().is_some_and(|model| model["id"] == id) && found.next().is_none()
    };
    assert!(ready("fast:7b").await);
    pair.owner
        .approve(|s| s.models.murmur_port = Some(pair.murmur.port));
    pair.wait("Murmur's models", async || ready("gpu/fast").await)
        .await;
    assert_eq!(pair.refused("fast:7b").await, (503, "unavailable".into()));
    assert_eq!(pair.ask("gpu/fast", "hi").await.status(), 200);
    assert_eq!((pair.murmur.asked(), ollama.asked()), (1, 0));

    // One that might save requests is not worked around.
    pair.murmur.not_private.store(true, Ordering::SeqCst);
    assert_eq!(pair.refused("fast:7b").await, (503, "unavailable".into()));
    assert_eq!((pair.murmur.asked(), ollama.asked()), (1, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_permission_for_all_projects_is_only_for_own_computers() {
    let (pair, _ollama) = Pair::with_ollama(&["fast:7b", "slow:7b"]).await;
    let laptop = Machine::new("Sam O’Neil");
    laptop.approve(|s| {
        s.models.ollama_port = Some(NOTHING);
        s.models.murmur_port = Some(NOTHING);
        let owner = Person::new("Sam O’Neil".into(), pair.owner.id(), String::new());
        s.people.add(Person { mine: true, ..owner }).unwrap();
        // The owner's computer doesn't know this one.
        s.projects.remove("murmur").unwrap();
        s.projects.add("only here", &laptop.project).unwrap().others = Sees::Everything;
    });
    pair.owner.approve(|s| {
        let new = Person::new("laptop".into(), laptop.id(), String::new());
        s.people.add(Person { mine: true, ..new }).unwrap();
    });
    let plan = laptop.project.parent().unwrap().join("private");
    let lend = |to: &Machine, project: &str, models: &[&str]| {
        pair.owner.approve(|s| {
            let new = Lend {
                machine: to.id(),
                project: project.into(),
                models: models.iter().map(ToString::to_string).collect(),
                per_day: 3,
                hours: None,
            };
            s.models.lend(new).unwrap();
        });
    };
    let auto = || Some(BTreeSet::from(["fast:7b".to_owned()]));
    lend(&laptop, PRIVATE, &["slow:7b"]);
    lend(&laptop, ANY, &["fast:7b"]);
    laptop.approve(|s| s.models.borrow(pair.owner.id(), ANY, auto()));
    tokio::spawn(daemon::run(
        laptop.store.clone(),
        pair.network.clone(),
        std::future::pending(),
    ));
    let hi = json!({"messages": [{"role": "user", "content": "hi"}]});
    let ask =
        async |folder: &Path, model: &str| pair.ask_from(&laptop, Some(folder), model, hi.clone()).await;
    pair.wait("the shared project", async || {
        borrow::access(&laptop.store).unwrap().is_some()
            && ask(&laptop.project, "fast:7b").await.status() == 200
    })
    .await;
    // Where the person's own computers are is remembered, and only that.
    let address = |of: &Machine, who: &Machine| inbox::latest(&of.store, &who.id()).unwrap().addresses;
    assert!(!address(&laptop, &pair.owner).is_empty());
    assert!(address(&pair.asker, &pair.owner).is_empty());
    // It took the place of the narrower one, and a folder still has to be known.
    assert_eq!(
        refusal(ask(&laptop.project, "slow:7b").await).await.1,
        "model_off"
    );
    assert_eq!(refusal(ask(&plan, "fast:7b").await).await.1, "project_unknown");
    laptop.approve(|s| {
        s.borrow_private(pair.owner.id(), "plan", Some(&plan), BTreeSet::new())
            .unwrap();
    });
    assert_eq!(laptop.store.settings().unwrap().models.borrow.len(), 1);
    pair.wait("the private project", async || {
        ask(&plan, "fast:7b").await.status() == 200
    })
    .await;
    // The daily limit is for everything together.
    assert_eq!(ask(&laptop.project, "fast:7b").await.status(), 200);
    assert_eq!(refusal(ask(&plan, "fast:7b").await).await.1, "limit_reached");

    // Someone else gets nothing from it, whatever the settings on either side say.
    lend(&pair.asker, "murmur", &[]);
    lend(&pair.asker, ANY, &["fast:7b"]);
    pair.asker
        .approve(|s| s.models.borrow(pair.owner.id(), ANY, auto()));
    pair.wait("the refusal", async || {
        pair.refused("fast:7b").await.1 == "project_off"
    })
    .await;
    let latest = inbox::latest(&pair.asker.store, &pair.owner.id()).unwrap();
    assert!(
        latest.models.iter().all(|offer| offer.project != ANY),
        "{latest:?}"
    );

    // Stopping it leaves nothing behind.
    laptop.approve(|s| s.models.borrow(pair.owner.id(), ANY, None));
    let models = laptop.store.settings().unwrap().models;
    assert!(models.borrow.is_empty() && models.private.iter().next().is_none());
    lend(&laptop, ANY, &[]);
    let rules = pair.owner.store.settings().unwrap().models.lend;
    assert!(rules.iter().all(|one| one.machine != laptop.id()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_owners_other_computers_go_first() {
    let (pair, ollama) = Pair::with_ollama(&["fast:7b", "slow:7b"]).await;
    let laptop = Machine::new("Sam O’Neil");
    laptop.approve(|s| {
        s.models.ollama_port = Some(NOTHING);
        s.models.murmur_port = Some(NOTHING);
        let owner = Person::new("Sam O’Neil".into(), pair.owner.id(), String::new());
        s.people.add(Person { mine: true, ..owner }).unwrap();
    });
    pair.owner.approve(|s| {
        let new = Person::new("laptop".into(), laptop.id(), String::new());
        s.people.add(Person { mine: true, ..new }).unwrap();
    });
    pair.owner.lend(&laptop, &["fast:7b", "slow:7b"], 0);
    laptop.borrow(&pair.owner, true);
    tokio::spawn(daemon::run(
        laptop.store.clone(),
        pair.network.clone(),
        std::future::pending(),
    ));
    let hi = json!({"messages": [{"role": "user", "content": "hi"}]});
    let mine = async |model: &str| {
        pair.ask_from(&laptop, Some(&laptop.project), model, hi.clone())
            .await
    };
    pair.wait("the laptop", async || {
        borrow::access(&laptop.store).unwrap().is_some() && mine("fast:7b").await.status() == 200
    })
    .await;

    // Two people can't share it, and the owner's own request ends the other one.
    let running = || ollama.open.load(Ordering::SeqCst);
    let mut other = pair.ask("slow:7b", "hi").await;
    assert_eq!(other.chunk().await.unwrap().unwrap(), PARTS[0]);
    assert_eq!(pair.refused("fast:7b").await, (429, "owner_busy".into()));
    assert_eq!(running(), 1);
    let mut own = mine("slow:7b").await;
    assert_eq!(own.chunk().await.unwrap().unwrap(), PARTS[0]);
    // It is cut off, and doesn't look complete.
    let cut = tokio::time::timeout(Duration::from_secs(10), other.chunk())
        .await
        .unwrap();
    assert!(cut.is_err(), "{cut:?}");
    pair.wait("the end of the other one", async || running() == 1)
        .await;

    // While the owner works, others wait and the owner's own requests go on side by side.
    assert_eq!(pair.refused("fast:7b").await, (429, "owner_busy".into()));
    assert_eq!(mine("fast:7b").await.status(), 200);
    assert_eq!(running(), 1);
    drop(own);
    pair.wait("the free model", async || {
        pair.ask("fast:7b", "hi").await.status() == 200
    })
    .await;
}

/// A Murmur that knows some computers directly, and does or doesn't remove them when asked.
async fn murmur_with(nodes: Value, works: bool) -> (u16, Arc<Mutex<Value>>) {
    let nodes = Arc::new(Mutex::new(nodes));
    let (listed, removed) = (nodes.clone(), nodes.clone());
    let snapshot = move || async move { Json(json!({"remote_nodes": *listed.lock().unwrap()})) };
    let remove = move |axum::extract::Path(name): axum::extract::Path<String>| async move {
        if !works {
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        let mut nodes = removed.lock().unwrap();
        nodes.as_array_mut().unwrap().retain(|node| node["name"] != name);
        StatusCode::OK
    };
    let router = Router::new()
        .route("/api/v1/snapshot", get(snapshot))
        .route("/api/v1/providers/nodes/{name}", axum::routing::delete(remove));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(axum::serve(listener, router).into_future());
    (port, nodes)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_direct_connection_is_only_removed_for_the_same_computer() {
    let machine = Machine::new("Alex");
    let all = json!([
        {"name": "old mac/1", "url": "http://10.1.2.3:11434", "models": ["fast:7b", "old:7b"]},
        {"name": "listed", "url": "http://10.1.2.3:11434", "models": [], "dynamic": true},
        {"name": "other", "url": "http://10.1.2.4:11434", "models": ["else:7b"]},
        {"name": "sams", "url": "http://10.1.2.5:11434", "models": ["fast:7b"]},
        {"name": "here", "url": "http://127.0.0.1:11434", "models": []},
        {"name": "hosted", "url": "https://example.invalid/v1", "models": []},
        {"name": "odd", "url": "not an address", "models": []},
    ]);
    let (port, nodes) = murmur_with(all.clone(), true).await;
    let (own, sam) = (Machine::new("Alex").id(), Machine::new("Sam").id());
    machine.approve(|s| {
        s.models.murmur_port = Some(port);
        let person = Person::new("mac".into(), own, String::new());
        s.people.add(Person { mine: true, ..person }).unwrap();
        s.people
            .add(Person::new("Sam".into(), sam, String::new()))
            .unwrap();
        for one in [own, sam] {
            s.models.borrow(one, "murmur", Some(BTreeSet::new()));
        }
    });
    let seen = |id: &EndpointId, address: &str, state: &str| {
        let offers = json!([{"project": "murmur", "model": "ollama/fast:7b", "state": state}]);
        let offers = serde_json::from_value(offers).unwrap();
        inbox::save(&machine.store, id, None, Vec::new(), offers).unwrap();
        inbox::save_addresses(&machine.store, id, vec![address.parse().unwrap()]).unwrap();
    };
    let found = async || direct::connections(&machine.store).await.unwrap().direct;

    // Not while it doesn't lend anything, or is somewhere else.
    assert!(found().await.is_empty());
    seen(&own, "10.1.2.3", "unavailable");
    assert!(found().await.is_empty());
    seen(&own, "10.9.9.9", "ready");
    assert!(found().await.is_empty());
    // The address alone is not enough, because another network can have the same one.
    seen(&own, "10.1.2.4", "ready");
    assert!(found().await.is_empty());

    // Someone else's computer is never suggested, and neither is one that isn't certain.
    seen(&own, "10.1.2.3", "ready");
    seen(&sam, "10.1.2.5", "ready");
    let all_found = found().await;
    let [one] = &all_found[..] else {
        panic!("{all_found:?}");
    };
    assert_eq!((&*one.name, &*one.person), ("old mac/1", "mac"));
    assert_eq!(one.missing, ["old:7b"]);
    assert!(!one.everywhere);
    for name in ["other", "sams", "listed", "hosted", "unknown"] {
        assert!(direct::remove_direct(&machine.store, name).await.is_err());
    }
    assert_eq!(*nodes.lock().unwrap(), all);

    machine.approve(|s| s.models.borrow(own, ANY, Some(BTreeSet::new())));
    assert!(found().await[0].everywhere);
    direct::remove_direct(&machine.store, "old mac/1").await.unwrap();
    assert!(found().await.is_empty());
    assert_eq!(nodes.lock().unwrap().as_array().unwrap().len(), 6);

    // A Murmur that can't do it is not reported as done.
    let (port, nodes) = murmur_with(all.clone(), false).await;
    machine.approve(|s| s.models.murmur_port = Some(port));
    assert!(direct::remove_direct(&machine.store, "old mac/1").await.is_err());
    assert_eq!(*nodes.lock().unwrap(), all);
}
