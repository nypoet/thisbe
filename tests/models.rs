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
use thisbe::models::{self, Lend, borrow};
use thisbe::network::Network;
use thisbe::projects::PRIVATE;
use thisbe::settings::{Person, Settings};
use thisbe::store::Store;
use thisbe::{daemon, inbox, web};

const PASSWORD: &str = "correct horse battery";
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
        machine.approve(|s| s.projects.add("murmur", &machine.project).map(drop).unwrap());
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

    async fn ask_in(&self, folder: Option<&Path>, model: &str, text: &str) -> reqwest::Response {
        let access = borrow::access(&self.asker.store).unwrap().unwrap();
        let body = json!({"model": model, "stream": true, "user": "alex",
            "messages": [{"role": "user", "content": text}]});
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
        s.projects.add("other", &private).unwrap();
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
        s.projects.add("other", &private).unwrap();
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
    assert!(s.share_project("shared", &folder).is_err());
    assert!(s.share_project(PRIVATE, &folder).is_err());
    assert_eq!(s.projects.iter().count(), 1);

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
