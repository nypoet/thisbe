//! The web page, used as a browser, another website and an agent would.

use std::net::TcpListener as StdListener;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use iroh::address_lookup::memory::MemoryLookup;
use serde_json::{Value, json};
use thisbe::network::Network;
use thisbe::notes::{self, NewDraft};
use thisbe::store::Store;
use thisbe::{daemon, web};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const PASSWORD: &str = "correct horse battery";

struct Site {
    _temp: tempfile::TempDir,
    store: Store,
    project: PathBuf,
    port: u16,
    key: String,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Site {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("work");
        let made = Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&project)
            .status();
        assert!(made.unwrap().success());
        let store = Store::new(temp.path().join("home"));
        store.set_up("Alex", PASSWORD).unwrap();
        let owner = store.owner().unwrap();
        let mut settings = store.settings().unwrap();
        settings.projects.add("murmur", &project).unwrap();
        store
            .save(&owner, &owner.unlock(PASSWORD).unwrap(), &settings)
            .unwrap();

        let network = Network::Private(MemoryLookup::new());
        let task = tokio::spawn(daemon::run(store.clone(), network, std::future::pending()));
        let port = StdListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            TcpStream::connect(("127.0.0.1", port)).await.is_err(),
            "on before it was turned on"
        );
        let link = web::turn_on(&store, Some(port)).unwrap().link();
        let key = link.split_once('#').unwrap().1.to_owned();
        let site = Site {
            _temp: temp,
            store,
            project,
            port,
            key,
            task,
        };
        site.wait(true).await;
        site
    }

    async fn wait(&self, on: bool) {
        for _ in 0..100 {
            if TcpStream::connect(("127.0.0.1", self.port)).await.is_ok() == on {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the page did not turn {}", if on { "on" } else { "off" });
    }

    /// Sends a request with exactly these headers. Returns the status and the whole answer.
    async fn raw(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        let headers: String = headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect();
        let length = body.len();
        let request = format!(
            "{method} {path} HTTP/1.1\r\n{headers}Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer).await;
        (
            answer.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0),
            answer,
        )
    }

    async fn ask(&self, path: &str, body: Option<Value>) -> (u16, Value) {
        let (host, key) = (format!("127.0.0.1:{}", self.port), format!("Bearer {}", self.key));
        let headers = [
            ("Host", host.as_str()),
            ("Authorization", &key),
            ("Content-Type", "application/json"),
        ];
        let method = if body.is_some() { "POST" } else { "GET" };
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let (status, answer) = self.raw(method, path, &headers, &body).await;
        let body = answer.split_once("\r\n\r\n").unwrap().1;
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    async fn act(&self, action: &str, input: Value) -> (u16, Value) {
        self.ask(&format!("/api/do/{action}"), Some(input)).await
    }

    async fn state(&self) -> Value {
        let (status, state) = self.ask("/api/state", None).await;
        assert_eq!(status, 200);
        state
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_page_itself_with_the_key_gets_data() {
    let site = Site::new().await;
    let host = format!("127.0.0.1:{}", site.port);
    let (origin, key) = (format!("http://{host}"), format!("Bearer {}", site.key));
    let good = [
        ("Host", host.as_str()),
        ("Origin", &origin),
        ("Authorization", &key),
    ];
    assert_eq!(site.raw("GET", "/api/state", &good, "").await.0, 200);

    let local = format!("localhost:{}", site.port);
    let wrong_key = format!("Bearer {}", "0".repeat(64));
    let other_port = format!("http://127.0.0.1:{}", site.port ^ 1);
    let refused: [&[(&str, &str)]; 9] = [
        &[("Host", &host)],
        &[("Host", &host), ("Authorization", &wrong_key)],
        &[("Host", &host), ("Authorization", &site.key)],
        &[("Host", &host), ("Cookie", &key)],
        // Another website, which may have pointed its own name at this computer.
        &[("Host", "evil.example"), ("Authorization", &key)],
        &[
            ("Host", &host),
            ("Origin", "https://evil.example"),
            ("Authorization", &key),
        ],
        &[("Host", &host), ("Origin", "null"), ("Authorization", &key)],
        &[("Host", &host), ("Origin", &other_port), ("Authorization", &key)],
        &[("Host", &local), ("Origin", &origin), ("Authorization", &key)],
    ];
    for headers in refused {
        for (method, path) in [
            ("GET", "/api/state"),
            ("POST", "/api/do/discard"),
            ("OPTIONS", "/api/state"),
        ] {
            let (status, answer) = site.raw(method, path, headers, "{}").await;
            assert!([401, 403].contains(&status), "{method} {headers:?}: {answer}");
            assert!(!answer.to_lowercase().contains("access-control"));
        }
    }
    // The page itself has no private data, and may not be shown inside another one.
    let (status, page) = site.raw("GET", "/", &[("Host", &host)], "").await;
    assert_eq!(status, 200);
    assert!(page.contains("frame-ancestors 'none'") && !page.contains("Alex") && !page.contains(&site.key));
    assert_eq!(site.raw("GET", "/", &[("Host", "evil.example")], "").await.0, 403);
    let folder = [("Host", host.as_str()), ("Authorization", key.as_str())];
    assert_eq!(
        site.raw("GET", "/../home/settings.json", &folder, "").await.0,
        404
    );

    // Turning it off stops it, and the old link does not work afterwards.
    web::turn_off(&site.store).unwrap();
    site.wait(false).await;
    assert!(
        !web::turn_on(&site.store, Some(site.port))
            .unwrap()
            .link()
            .contains(&site.key)
    );
    site.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn approving_needs_the_password_and_the_text_that_was_shown() {
    let site = Site::new().await;
    let draft = json!({"name": "murmur", "title": "First", "text": "Some <b>text</b>"});
    let (status, answer) = site.act("draft", draft).await;
    assert_eq!(status, 200, "{answer}");
    let shown = site.state().await["drafts"][0].clone();
    assert_eq!(shown["draft"]["content"]["body"], "Some <b>text</b>");
    let approve =
        |password: Option<&str>, seal: &Value| json!({"id": shown["id"], "seal": seal, "password": password});

    for password in [None, Some(""), Some("wrong password here")] {
        assert_eq!(
            site.act("approve", approve(password, &shown["seal"])).await.0,
            400
        );
    }
    assert_eq!(
        site.act("approve", approve(Some(PASSWORD), &json!("ab".repeat(32))))
            .await
            .0,
        400
    );

    // An agent swaps the text after the person opened it.
    let file = site.project.parent().unwrap().join("home/notes/drafts");
    let file = file.join(format!("{}.json", shown["id"].as_str().unwrap()));
    let original = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, original.replace("First", "Other")).unwrap();
    let (_, answer) = site.act("approve", approve(Some(PASSWORD), &shown["seal"])).await;
    assert!(answer["error"].as_str().unwrap().contains("has changed"));
    std::fs::write(&file, original).unwrap();
    assert!(site.state().await["notes"].as_array().unwrap().is_empty());

    assert_eq!(
        site.act("approve", approve(Some(PASSWORD), &shown["seal"]))
            .await
            .0,
        200
    );
    let state = site.state().await;
    assert_eq!(state["notes"][0]["content"]["title"], "First");
    let id = state["notes"][0]["id"].clone();
    let (_, history) = site.act("history", json!({"id": id})).await;
    assert_eq!(history["versions"][0]["version"], 1);
    assert_eq!(site.act("remove-note", json!({"id": id})).await.0, 400);
    assert_eq!(
        site.act("remove-note", json!({"id": id, "password": PASSWORD}))
            .await
            .0,
        200
    );
    assert!(site.state().await["notes"].as_array().unwrap().is_empty());
    site.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_change_only_with_the_password() {
    let site = Site::new().await;
    let new = NewDraft {
        agent: "Agent",
        title: "About zebras",
        body: "text",
        reply_to: None,
        replaces: None,
    };
    notes::draft(&site.store, &site.project, new).unwrap();
    for (action, name) in [("add-word", "zebras"), ("remove-project", "murmur")] {
        let input = json!({"name": name});
        assert_eq!(site.act(action, input).await.0, 400);
        assert_eq!(
            site.act(action, json!({"name": name, "password": "wrong password here"}))
                .await
                .0,
            400
        );
    }
    let before = site.state().await;
    assert_eq!(
        (before["words"].clone(), before["projects"][0]["name"].clone()),
        (json!([]), json!("murmur"))
    );
    assert_eq!(before["drafts"][0]["blocked"], json!([]));

    assert_eq!(
        site.act("add-word", json!({"name": "zebras", "password": PASSWORD}))
            .await
            .0,
        200
    );
    assert!(
        !site.state().await["drafts"][0]["blocked"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        site.act("remove-project", json!({"name": "murmur", "password": PASSWORD}))
            .await
            .0,
        200
    );
    let folder = site.project.to_str().unwrap();
    let again = json!({"name": "again", "folder": folder, "password": PASSWORD});
    assert_eq!(site.act("add-project", again).await.0, 200);
    assert_eq!(site.state().await["projects"][0]["name"], "again");
    assert_eq!(site.act("unknown", json!({})).await.0, 400);
    site.task.abort();
}
