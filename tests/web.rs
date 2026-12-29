//! The web page, used as a browser, another website and an agent would.

use std::net::TcpListener as StdListener;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use iroh::address_lookup::memory::MemoryLookup;
use serde_json::{Value, json};
use thisbe::network::Network;
use thisbe::notes::{self, NewDraft};
use thisbe::projects::Sees;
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
        Self::on(Network::Private(MemoryLookup::new()), "Alex").await
    }

    async fn on(network: Network, name: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("work");
        let made = Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .arg(&project)
            .status();
        assert!(made.unwrap().success());
        let store = Store::new(temp.path().join("home"));
        store.set_up(name, PASSWORD).unwrap();
        let owner = store.owner().unwrap();
        let mut settings = store.settings().unwrap();
        settings.projects.add("murmur", &project).unwrap().others = Sees::Everything;
        store
            .save(&owner, &owner.unlock(PASSWORD).unwrap(), &settings)
            .unwrap();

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

    /// Where Thisbe isn't set up yet.
    async fn empty(network: Network) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::new(temp.path().join("home"));
        let free = StdListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let link = web::turn_on(&store, Some(free.port())).unwrap().link();
        let task = tokio::spawn(daemon::run(store.clone(), network, std::future::pending()));
        let site = Site {
            project: temp.path().join("work"),
            _temp: temp,
            store,
            port: free.port(),
            key: link.split_once('#').unwrap().1.to_owned(),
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

    fn store_file(&self, name: &str) -> PathBuf {
        self.project.parent().unwrap().join("home").join(name)
    }

    /// Waits until connecting with someone has come this far.
    async fn meeting(&self, ticket: &Value, stage: &str) -> Value {
        for _ in 0..200 {
            let (status, now) = self.act("meeting", ticket.clone()).await;
            assert_eq!(status, 200, "{now}");
            if now["stage"] == stage {
                return now;
            }
            assert_ne!(now["stage"], "failed", "{now}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("never got to {stage}");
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
        ..NewDraft::default()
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
    // Nobody else gets it until that is chosen, which needs the password.
    let owner = site.store.owner().unwrap();
    let sam = iroh::SecretKey::generate().public();
    let sam = thisbe::settings::Person::new("Sam".into(), sam, String::new());
    let add = |s: &mut thisbe::settings::Settings| s.connect(sam).map(drop);
    (site.store)
        .change(&owner, &owner.unlock(PASSWORD).unwrap(), add)
        .unwrap();
    let gets = |sees: &str| json!({"name": "again", "sees": {"Sam": sees}, "merge": true});
    assert_eq!(site.act("set-project", gets("tasks")).await.0, 400);
    assert_eq!(site.state().await["projects"][0]["sees"]["Sam"], "nothing");
    for (sees, status) in [("tasks", 200), ("all", 422), ("everything", 200)] {
        let mut input = gets(sees);
        input["password"] = PASSWORD.into();
        assert_eq!(site.act("set-project", input).await.0, status, "{sees}");
    }
    let project = site.state().await["projects"][0].clone();
    assert_eq!(
        (&project["sees"]["Sam"], &project["merge"]),
        (&json!("everything"), &json!(true))
    );
    assert_eq!(site.act("unknown", json!({})).await.0, 400);
    site.task.abort();
}

/// Makes a draft and returns what approving it needs, apart from proof that it is the person.
async fn waiting_draft(site: &Site, title: &str) -> Value {
    let draft = json!({"name": "murmur", "title": title, "text": "text"});
    assert_eq!(site.act("draft", draft).await.0, 200);
    let draft = site.state().await["drafts"][0].clone();
    json!({"id": draft["id"], "seal": draft["seal"]})
}

fn with(input: &Value, more: Value) -> Value {
    let mut input = input.clone();
    input
        .as_object_mut()
        .unwrap()
        .extend(more.as_object().unwrap().clone());
    input
}

#[tokio::test(flavor = "multi_thread")]
async fn a_passkey_approves_only_with_its_secret() {
    let site = Site::new().await;
    let secret = "5a".repeat(32);
    let key = json!({"id": "key_1", "name": "Laptop", "secret": secret});

    // Adding one needs the password itself, even in an unlocked tab.
    let (_, unlocked) = site.act("unlock", json!({"password": PASSWORD})).await;
    for proof in [json!({}), json!({"unlocked": unlocked["token"]})] {
        assert_eq!(site.act("add-passkey", with(&key, proof)).await.0, 400);
    }
    let proof = json!({"password": PASSWORD});
    assert_eq!(site.act("add-passkey", with(&key, proof.clone())).await.0, 200);
    assert_eq!(site.act("add-passkey", with(&key, proof)).await.0, 400);
    assert_eq!(site.state().await["passkeys"][0]["name"], "Laptop");
    let file = site.store_file("passkeys.json");
    assert!(!std::fs::read_to_string(&file).unwrap().contains(&secret));

    let draft = waiting_draft(&site, "First").await;
    for (id, secret) in [
        ("key_1", "5b".repeat(32)),
        ("key_1", String::new()),
        ("key_2", secret.clone()),
    ] {
        let proof = json!({"passkey": id, "secret": secret});
        assert_eq!(site.act("approve", with(&draft, proof)).await.0, 400);
    }
    let proof = json!({"passkey": "key_1", "secret": secret});
    let (status, answer) = site.act("approve", with(&draft, proof.clone())).await;
    assert_eq!(status, 200, "{answer}");

    // An agent puts a passkey there that it made itself, with another approval key inside.
    let other = Site::new().await;
    let theirs = with(&key, json!({"password": PASSWORD}));
    assert_eq!(other.act("add-passkey", theirs).await.0, 200);
    let mine = std::fs::read(&file).unwrap();
    std::fs::copy(other.store_file("passkeys.json"), &file).unwrap();
    let draft = waiting_draft(&site, "Second").await;
    assert_eq!(site.act("approve", with(&draft, proof.clone())).await.0, 400);
    std::fs::write(&file, mine).unwrap();

    // A new password makes old passkeys and unlocked tabs useless.
    let (_, unlocked) = site.act("unlock", json!({"password": PASSWORD})).await;
    let new = "another good password";
    let wrong = json!({"password": "wrong password here", "new_password": new});
    assert_eq!(site.act("change-password", wrong).await.0, 400);
    let old_file = std::fs::read(&file).unwrap();
    let right = json!({"password": PASSWORD, "new_password": new});
    assert_eq!(site.act("change-password", right).await.0, 200);
    assert_eq!(site.state().await["passkeys"], json!([]));
    std::fs::write(&file, old_file).unwrap();
    let unlocked = json!({"unlocked": unlocked["token"]});
    for proof in [proof, unlocked, json!({"password": PASSWORD})] {
        assert_eq!(site.act("approve", with(&draft, proof)).await.0, 400);
    }
    let proof = json!({"password": new});
    assert_eq!(site.act("approve", with(&draft, proof)).await.0, 200);
    site.task.abort();
    other.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unlocked_tab_approves_until_it_is_locked() {
    let site = Site::new().await;
    for proof in [json!({}), json!({"password": "wrong password here"})] {
        assert_eq!(site.act("unlock", proof).await.0, 400);
    }
    let (_, first) = site.act("unlock", json!({"password": PASSWORD})).await;
    let (_, second) = site.act("unlock", json!({"password": PASSWORD})).await;
    let (first, second) = (
        json!({"unlocked": first["token"]}),
        json!({"unlocked": second["token"]}),
    );
    let word = |name: &str, proof: &Value| with(&json!({"name": name}), proof.clone());
    assert_eq!(site.act("add-word", word("zebras", &first)).await.0, 200);
    let (status, answer) = site
        .act("add-word", word("lions", &json!({"unlocked": "ab".repeat(32)})))
        .await;
    assert_eq!((status, &answer["locked"]), (400, &json!(true)));
    // Nothing that others can read tells the token.
    let token = first["unlocked"].as_str().unwrap();
    assert!(!site.state().await.to_string().contains(token));

    assert_eq!(site.act("lock", first.clone()).await.0, 200);
    assert_eq!(site.act("add-word", word("lions", &first)).await.0, 400);
    assert_eq!(site.act("add-word", word("lions", &second)).await.0, 200);
    site.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn two_people_connect_in_the_page() {
    let network = Network::Private(MemoryLookup::new());
    let alex = Site::on(network.clone(), "Alex").await;
    let sam = Site::on(network, "Sam").await;
    assert_eq!(alex.act("meet", json!({})).await.0, 400);
    let proof = json!({"password": PASSWORD});
    let (_, started) = alex.act("meet", proof.clone()).await;
    let waiting = alex.meeting(&started, "waiting").await;
    // The invite is only for the tab that asked for it.
    let invite = waiting["invite"].as_str().unwrap();
    assert!(!alex.state().await.to_string().contains(invite));
    for action in ["meeting", "meeting-answer", "meeting-end"] {
        let guess = json!({"ticket": "ab".repeat(32), "same": true});
        assert_eq!(alex.act(action, guess).await.0, 400);
    }

    let text = json!({"text": format!("thisbe join {invite}"), "free": ["murmur", "gone"], "accept": true});
    let (_, joined) = sam.act("meet", with(&proof, text)).await;
    let (alex_sees, sam_sees) = (
        alex.meeting(&started, "compare").await,
        sam.meeting(&joined, "compare").await,
    );
    assert_eq!(
        (&alex_sees["name"], &sam_sees["name"]),
        (&json!("Sam"), &json!("Alex"))
    );
    assert_eq!(alex_sees["words"], sam_sees["words"]);
    assert_eq!(
        alex.act("meeting-answer", with(&started, json!({"same": true})))
            .await
            .0,
        200
    );
    // Nothing is saved before both have answered.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(alex.state().await["people"], json!([]));
    assert_eq!(
        sam.act("meeting-answer", with(&joined, json!({"same": true})))
            .await
            .0,
        200
    );
    alex.meeting(&started, "done").await;
    sam.meeting(&joined, "done").await;
    assert_eq!(alex.state().await["people"][0]["name"], "Sam");
    assert_eq!(sam.state().await["people"][0]["name"], "Alex");
    // Each person chose for themselves what may happen without asking.
    assert_eq!(alex.state().await["tasks"]["rules"], json!([]));
    let rules = &sam.state().await["tasks"]["rules"];
    assert_eq!(rules.as_array().unwrap().len(), 1);
    assert_eq!(
        (&rules[0]["project"], &rules[0]["share"]),
        (&json!("murmur"), &json!(true))
    );
    // 0 means no limit, so a missing number is refused.
    let mut free =
        json!({"person": "Alex", "name": "murmur", "share": true, "accept": true, "send_per_day": 0});
    assert_eq!(sam.act("allow-tasks", with(&proof, free.clone())).await.0, 400);
    free["accept_per_day"] = json!(0);
    assert_eq!(sam.act("allow-tasks", with(&proof, free)).await.0, 200);
    let rules = &sam.state().await["tasks"]["rules"];
    assert_eq!(rules.as_array().unwrap().len(), 1);
    assert_eq!(rules[0]["send_per_day"], 0);
    assert_eq!(rules[0]["accept"]["per_day"], 0);
    let stop = json!({"person": "Alex", "name": "murmur"});
    assert_eq!(sam.act("allow-tasks", stop.clone()).await.0, 400);
    assert_eq!(sam.act("allow-tasks", with(&proof, stop)).await.0, 200);
    assert_eq!(sam.state().await["tasks"]["rules"], json!([]));
    alex.task.abort();
    sam.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn relay_and_repository_change_only_when_approved() {
    let site = Site::new().await;
    let relay = json!({"name": "https://relay.example.com"});
    assert_eq!(site.act("set-relay", relay.clone()).await.0, 400);
    let proof = json!({"password": PASSWORD});
    assert_eq!(site.act("set-relay", with(&relay, proof.clone())).await.0, 200);
    let shown = site.state().await["relay"].clone();
    assert!(shown.as_str().unwrap().starts_with("https://relay.example.com"));
    let bad = with(&json!({"name": "not an address"}), proof.clone());
    assert_eq!(site.act("set-relay", bad).await.0, 400);
    let public = with(&json!({"name": ""}), proof.clone());
    assert_eq!(site.act("set-relay", public).await.0, 200);
    assert_eq!(site.state().await["relay"], Value::Null);

    let bad = with(&json!({"name": "--upload-pack=evil"}), proof.clone());
    assert_eq!(site.act("set-repo", bad).await.0, 400);
    assert_eq!(site.act("set-repo", json!({"name": ""})).await.0, 400);
    assert_eq!(
        site.act("set-repo", with(&json!({"name": ""}), proof)).await.0,
        200
    );
    site.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_page_sets_everything_up() {
    let site = Site::empty(Network::Private(MemoryLookup::new())).await;
    assert_eq!(site.state().await["new"], true);
    let new = |password: &str| json!({"name": "Alex", "new_password": password});
    assert_eq!(site.act("set-up", new("short")).await.0, 400);
    assert_eq!(site.state().await["new"], true);
    let (code, unlocked) = site.act("set-up", new(PASSWORD)).await;
    assert_eq!(code, 200);
    // Only once, so that nobody can take over.
    assert_eq!(site.act("set-up", new("another password")).await.0, 400);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(site.state().await["person"], "Alex");
    let word = json!({"name": "Secret", "unlocked": unlocked["token"]});
    assert_eq!(site.act("add-word", word).await.0, 200);
    assert!(!site.task.is_finished());
    site.task.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_computer_is_set_up_like_the_other_one() {
    let network = Network::Private(MemoryLookup::new());
    let laptop = Site::on(network.clone(), "Alex").await;
    let sam = Site::on(network.clone(), "Sam").await;
    let proof = json!({"password": PASSWORD});
    let same = json!({"same": true});
    let (_, started) = laptop.act("meet", proof.clone()).await;
    let invite = laptop.meeting(&started, "waiting").await["invite"].clone();
    let (_, joined) = sam.act("meet", with(&proof, json!({"text": invite}))).await;
    for (site, ticket) in [(&laptop, &started), (&sam, &joined)] {
        site.meeting(ticket, "compare").await;
        site.act("meeting-answer", with(ticket, same.clone())).await;
    }
    laptop.meeting(&started, "done").await;

    // Not with an invite from someone else, and not where Thisbe is set up.
    let new = Site::empty(network).await;
    let ask = |invite: &Value| json!({"text": invite, "computer": "desktop"});
    assert_eq!(new.act("set-up-like", ask(&invite)).await.0, 400);
    let (_, started) = laptop
        .act("meet", with(&proof, json!({"computer": "laptop"})))
        .await;
    let invite = laptop.meeting(&started, "waiting").await["invite"].clone();
    assert_eq!(sam.act("set-up-like", ask(&invite)).await.0, 400);
    let (code, joined) = new.act("set-up-like", ask(&invite)).await;
    assert_eq!(code, 200, "{joined}");
    let words = laptop.meeting(&started, "compare").await["words"].clone();
    assert_eq!(new.meeting(&joined, "compare").await["words"], words);
    assert_eq!(
        new.act(
            "meeting-password",
            with(&joined, json!({"new_password": PASSWORD}))
        )
        .await
        .0,
        400
    );
    for (site, ticket) in [(&new, &joined), (&laptop, &started)] {
        site.act("meeting-answer", with(ticket, same.clone())).await;
    }

    // Nothing is saved on either side before the password is right.
    assert_eq!(new.meeting(&joined, "password").await["tries"], 0);
    new.act(
        "meeting-password",
        with(&joined, json!({"new_password": "not the right one"})),
    )
    .await;
    for _ in 0..200 {
        let now = new.act("meeting", joined.clone()).await.1;
        if now["tries"] == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(new.meeting(&joined, "password").await["tries"], 1);
    assert_eq!(new.state().await["new"], true);
    assert_eq!(laptop.state().await["people"].as_array().unwrap().len(), 1);
    new.act(
        "meeting-password",
        with(&joined, json!({"new_password": PASSWORD})),
    )
    .await;
    new.meeting(&joined, "done").await;
    laptop.meeting(&started, "done").await;

    let state = new.state().await;
    let names = |state: &Value| -> Vec<Value> {
        state["people"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].clone())
            .collect()
    };
    assert_eq!(
        (&state["person"], &state["computer"]),
        (&json!("Alex"), &json!("desktop"))
    );
    assert_eq!(names(&state), ["laptop", "Sam"]);
    assert_eq!(state["people"][0]["password"], "same");
    assert_eq!(state["people"][1]["password"], Value::Null);
    // Nothing is shared or allowed by being added.
    assert_eq!(
        (&state["projects"], &state["tasks"]["rules"]),
        (&json!([]), &json!([]))
    );
    assert_eq!(
        (&state["models"]["lend"], &state["models"]["borrow"]),
        (&json!([]), &json!([]))
    );
    let state = laptop.state().await;
    assert_eq!(names(&state), ["Sam", "desktop"]);
    assert_eq!(state["people"][1]["password"], "same");
    assert_eq!(
        new.act("add-word", with(&proof, json!({"name": "Secret"})))
            .await
            .0,
        200
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_own_computer_is_added_and_others_accept_it_in_the_page() {
    let network = Network::Private(MemoryLookup::new());
    let [laptop, desktop] = [
        Site::on(network.clone(), "Alex").await,
        Site::on(network.clone(), "Alex").await,
    ];
    let sam = Site::on(network, "Sam").await;
    let proof = json!({"password": PASSWORD});
    let connect = async |one: &Site, other: &Site, names: [&str; 2]| {
        let (_, started) = one.act("meet", with(&proof, json!({"computer": names[0]}))).await;
        let invite = one.meeting(&started, "waiting").await["invite"].clone();
        // An invite of the other kind is refused before anything happens.
        let wrong = json!({"text": invite, "computer": if names[1].is_empty() { "x" } else { "" }});
        assert_eq!(other.act("meet", with(&proof, wrong)).await.0, 400);
        let right = json!({"text": invite, "computer": names[1]});
        let (_, joined) = other.act("meet", with(&proof, right)).await;
        for (site, ticket) in [(one, &started), (other, &joined)] {
            assert_eq!(site.meeting(ticket, "compare").await["own"], !names[0].is_empty());
            site.act("meeting-answer", with(ticket, json!({"same": true})))
                .await;
        }
        one.meeting(&started, "done").await;
        other.meeting(&joined, "done").await;
    };
    connect(&laptop, &sam, ["", ""]).await;
    connect(&laptop, &desktop, ["laptop", "desktop"]).await;
    let state = desktop.state().await;
    assert_eq!(
        (
            &state["people"][0]["name"],
            &state["people"][0]["mine"],
            &state["computer"]
        ),
        (&json!("laptop"), &json!(true), &json!("desktop"))
    );

    let rename = async |person: &str, name: &str| {
        let input = json!({"person": person, "name": name});
        desktop.act("rename-computer", with(&proof, input)).await.0
    };
    let unapproved = json!({"person": "", "name": "tower"});
    assert_eq!(desktop.act("rename-computer", unapproved).await.0, 400);
    assert_eq!(rename("", "laptop").await, 400);
    assert_eq!(rename("", "tower").await, 200);
    assert_eq!(rename("laptop", "travel").await, 200);
    let state = desktop.state().await;
    assert_eq!(
        (&state["people"][0]["name"], &state["computer"]),
        (&json!("travel"), &json!("tower"))
    );

    let mut suggested = json!([]);
    for _ in 0..200 {
        suggested = sam.state().await["suggested"].clone();
        if suggested != json!([]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        (&suggested[0]["name"], &suggested[0]["via"], &suggested[0]["mine"]),
        (&json!("Alex (desktop)"), &json!("Alex"), &json!(false))
    );
    let accept = json!({"free": [suggested[0]["id"]]});
    assert_eq!(sam.act("accept-computers", accept.clone()).await.0, 400);
    assert_eq!(
        sam.act("accept-computers", with(&proof, json!({"free": []})))
            .await
            .0,
        400
    );
    assert_eq!(sam.state().await["people"].as_array().unwrap().len(), 1);
    assert_eq!(sam.act("accept-computers", with(&proof, accept)).await.0, 200);
    let state = sam.state().await;
    assert_eq!(state["people"][1]["via"], "Alex");
    assert_eq!(state["suggested"], json!([]));
    for site in [laptop, desktop, sam] {
        site.task.abort();
    }
}
