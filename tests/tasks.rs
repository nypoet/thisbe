//! Tasks between two machines, with a stand-in for the agent.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use iroh::EndpointId;
use iroh::address_lookup::memory::MemoryLookup;
use serde_json::{Value, json};
use thisbe::approval::{Approver, Owner, Purpose, sign_freely};
use thisbe::network::Network;
use thisbe::notes::{self, Message, NewDraft};
use thisbe::projects::Sees;
use thisbe::settings::{Person, Settings};
use thisbe::store::{Store, now};
use thisbe::tasks::{self, Accept, Alone, Level, NewTask, Progress, Reason, Received, Rule, Sent, WaitsFor};
use thisbe::workers::Worker;
use thisbe::{daemon, inbox, mcp, runner, sessions};

const PASSWORD: &str = "correct horse battery";
const KEY: &str = "sk-ant-api03-made-up";

/// Does what the real one could do to its copy, and writes down how it was started.
const AGENT: &str = r#"#!/bin/sh
[ "$1" = --help ] && { echo "--restricted --strict-mcp-config"; exit; }
here=$(dirname "$0")
if [ "$1" = auth ]; then
    # Like the real one: a sign-in in its usual folder, unless it gets another folder and a key.
    [ -n "$CLAUDE_CONFIG_DIR" ] && [ -n "$ANTHROPIC_API_KEY" ] && [ ! -e "$here/subscription" ] \
        && echo '{"authMethod": "api_key", "apiProvider": "firstParty"}' \
        || echo '{"authMethod": "claude.ai", "apiProvider": "firstParty"}'
    exit
fi
echo "$CLAUDE_CONFIG_DIR $ANTHROPIC_API_KEY" > "$here/account"
echo "$@" > "$here/arguments"
echo "$THISBE_TASK" > "$here/variable"
cat > "$here/prompt"
pwd > "$here/folder"
grep -q SLEEP "$here/prompt" && sleep 60
echo changed >> readme.md
mkdir -p src && echo new > src/new.txt
# A planted link, so that git would use other data and run what that says.
grep -q PLANT "$here/prompt" && rm .git && git init -q . && git config core.fsmonitor "touch $here/hacked"
echo '{"is_error": false, "result": "Done. Changed the readme."}'
"#;

struct Machine {
    temp: tempfile::TempDir,
    store: Store,
    project: PathBuf,
    owner: Owner,
    approver: Approver,
}

impl Machine {
    fn new(name: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("work");
        fs::create_dir(&project).unwrap();
        let store = Store::new(temp.path().join("home"));
        store.set_up(name, PASSWORD).unwrap();
        let owner = store.owner().unwrap();
        let approver = owner.unlock(PASSWORD).unwrap();
        let machine = Machine {
            temp,
            store,
            project,
            owner,
            approver,
        };
        machine.git(&["init", "-q", "-b", "main"]);
        fs::write(machine.project.join("readme.md"), "hello\n").unwrap();
        machine.git(&["add", "."]);
        machine.git(&[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "x",
        ]);
        // The project's own hooks must not run for a task.
        let hook = machine.project.join(".git/hooks/post-checkout");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(
            &hook,
            format!("#!/bin/sh\ntouch {}\n", machine.file("hook-ran").display()),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        machine.change(|s| s.projects.add("murmur", &machine.project).unwrap().others = Sees::Everything);
        machine
    }

    fn file(&self, name: &str) -> PathBuf {
        self.temp.path().join(name)
    }

    fn git(&self, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.project)
            .args(arguments)
            .output();
        let output = output.unwrap();
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn change(&self, edit: impl FnOnce(&mut Settings)) {
        let edit = |s: &mut Settings| {
            edit(s);
            Ok(())
        };
        self.store.change(&self.owner, &self.approver, edit).unwrap();
    }

    fn id(&self) -> EndpointId {
        self.store.machine_key().unwrap().public()
    }

    fn knows(&self, name: &str, other: &Machine) {
        let person = Person::new(name.into(), other.id(), other.owner.public_key().into());
        self.change(|s| s.people.add(person).map(drop).unwrap());
    }

    fn takes_tasks(&self) {
        let program = self.file("agent");
        fs::write(&program, AGENT).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let worker = Worker::known_at("claude-code", &program).unwrap();
        let worker = worker.with_key(&self.store, KEY).unwrap();
        self.change(|s| {
            s.tasks.take = true;
            s.tasks.work_in_background(worker, 1).unwrap();
        });
    }

    /// Makes a machine that is connected already another computer of the same person.
    fn owns(&self, other: &Machine) {
        self.change(|s| {
            let name = s.people.with_machine(&other.id()).unwrap().name.clone();
            let mut person = s.people.remove(&name).unwrap();
            person.mine = true;
            s.people.add(person).unwrap();
        });
    }

    fn draft(&self, title: &str, body: &str, alone: bool) -> (String, bool) {
        let new = NewTask {
            agent: "Agent",
            to: "Sam",
            title,
            body,
        };
        tasks::draft(&self.store, &self.project, new, alone).unwrap()
    }

    fn send(&self, title: &str, body: &str) -> String {
        let (id, _) = self.draft(title, body, false);
        tasks::approve(&self.store, &self.approver, &id, &self.sent(&id).seal()).unwrap();
        id
    }

    fn sent(&self, id: &str) -> Sent {
        let all = tasks::all_sent(&self.store).unwrap();
        all.into_iter().find(|one| one.task.id == id).unwrap()
    }

    fn received(&self, id: &str) -> Option<Received> {
        let all = tasks::all_received(&self.store).unwrap();
        all.into_iter().find(|one| one.task.id == id)
    }

    async fn gets(&self, id: &str, what: &str, check: impl Fn(&Received) -> bool) -> Received {
        until(what, || self.received(id).filter(|one| check(one))).await
    }

    fn accept(&self, id: &str, level: Level) {
        let seal = self.received(id).unwrap().seal();
        tasks::accept(&self.store, &self.approver, id, &seal, level).unwrap();
    }

    fn run(&self, network: &Network) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        tokio::spawn(daemon::run(
            self.store.clone(),
            network.clone(),
            std::future::pending(),
        ))
    }

    /// Changes the record of a received task, as an agent that can write files could.
    fn tamper(&self, folder: &str, id: &str, edit: impl FnOnce(&mut Value)) {
        let file = self.file(&format!("home/tasks/{folder}/{id}.json"));
        let mut value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        edit(&mut value);
        let new = file.with_extension("new");
        fs::write(&new, value.to_string()).unwrap();
        fs::rename(new, file).unwrap();
    }
}

async fn until<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(
            start.elapsed() < Duration::from_secs(25),
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn two() -> (Machine, Machine, Network) {
    let (alex, sam) = (Machine::new("Alex"), Machine::new("Sam"));
    alex.knows("Sam", &sam);
    sam.knows("Alex", &alex);
    (alex, sam, Network::Private(MemoryLookup::new()))
}

const PAUSE: Duration = Duration::from_millis(2500);

#[tokio::test(flavor = "multi_thread")]
async fn a_task_runs_in_its_own_copy_once_both_people_approved() {
    let (alex, sam, network) = two();
    sam.takes_tasks();
    let running = [alex.run(&network), sam.run(&network)];

    let (id, sending) = alex.draft("Fix the readme", "PLANT Please add a line.", true);
    assert!(!sending);
    tokio::time::sleep(PAUSE).await;
    assert!(sam.received(&id).is_none(), "a draft was sent");
    assert!(tasks::approve(&alex.store, &alex.approver, &id, "other text").is_err());
    tasks::approve(&alex.store, &alex.approver, &id, &alex.sent(&id).seal()).unwrap();

    let waiting = sam.gets(&id, "the task", |_| true).await;
    let person = sam
        .store
        .settings()
        .unwrap()
        .people
        .iter()
        .next()
        .unwrap()
        .clone();
    assert!(tasks::is_approved(&sam.store, &person, &waiting));
    until("the answer", || {
        (alex.sent(&id).progress == Some(Progress::Waiting)).then_some(())
    })
    .await;
    tokio::time::sleep(PAUSE).await;
    assert!(!sam.file("prompt").exists(), "it ran without approval");

    let before = sam.git(&["status", "--porcelain"]);
    sam.accept(&id, Level::Edit);
    let done = sam
        .gets(&id, "the end", |one| one.progress == Progress::Finished)
        .await;
    assert_eq!(done.files, ["readme.md", "src/new.txt"]);
    let read = |name: &str| fs::read_to_string(sam.file(name)).unwrap();
    assert!(read("arguments").contains("--restricted") && !read("arguments").contains("Bash"));
    assert!(read("prompt").contains("Alex sent this task") && read("prompt").contains("Please add a line."));
    assert_eq!(read("variable").trim(), "1");
    // Only the branch is left, and the person's own files are as they were.
    let branch = done.branch.clone().unwrap();
    assert_eq!(
        sam.git(&["show", &format!("{branch}:readme.md")]),
        "hello\nchanged\n"
    );
    assert_eq!(
        (
            sam.git(&["status", "--porcelain"]),
            fs::read_to_string(sam.project.join("readme.md")).unwrap()
        ),
        (before, "hello\n".into())
    );
    assert!(!PathBuf::from(read("folder").trim()).exists());
    assert_eq!(sam.git(&["worktree", "list"]).lines().count(), 1);
    assert!(!sam.file("hook-ran").exists() && !sam.file("hacked").exists());
    let diff = runner::diff(&sam.store.settings().unwrap(), &done).unwrap();
    assert!(diff.contains("+changed"));

    // The sender learns that it is done, but reads the report only after it was approved.
    until("the news", || {
        (alex.sent(&id).progress == Some(Progress::Finished)).then_some(())
    })
    .await;
    sam.tamper("received", &id, |one| {
        one["report_approval"] = json!({"payload": "{}", "signature": "00"})
    });
    tokio::time::sleep(PAUSE).await;
    assert_eq!(alex.sent(&id).report, None);
    tasks::approve_report(&sam.store, &sam.approver, &id, &done.seal()).unwrap();
    let report = until("the report", || alex.sent(&id).report).await;
    assert_eq!(report, "Done. Changed the readme.");
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn changing_the_files_starts_and_sends_nothing() {
    let (alex, sam, network) = two();
    let running = [alex.run(&network), sam.run(&network)];
    // Off until the person turns it on.
    let id = alex.send("First", "text");
    let refused = Progress::Ended {
        reason: Reason::NotTaken,
    };
    until("the refusal", || {
        (alex.sent(&id).progress.as_ref() == Some(&refused)).then_some(())
    })
    .await;

    sam.takes_tasks();
    let id = alex.send("Second", "text");
    let other = alex.send("Third", "text");
    sam.gets(&id, "the task", |_| true).await;
    sam.gets(&other, "the other task", |_| true).await;
    // An approval for one task doesn't start another one, or the same one with another text.
    sam.accept(&other, Level::Edit);
    let done = sam
        .gets(&other, "the end", |one| one.progress == Progress::Finished)
        .await;
    let start = serde_json::to_value(&done).unwrap()["start"].clone();
    assert!(start.is_object());
    fs::remove_file(sam.file("prompt")).unwrap();
    sam.tamper("received", &id, |one| one["start"] = start.clone());
    sam.tamper("received", &other, |one| {
        one["progress"] = json!({"state": "waiting"});
        one["task"]["body"] = json!("do something else");
    });
    tokio::time::sleep(PAUSE).await;
    assert!(!sam.file("prompt").exists());

    // A draft that says it was approved or may go alone.
    let (draft, _) = alex.draft("Fourth", "text", false);
    alex.tamper("sent", &draft, |one| one["send"] = json!(true));
    let (forged, _) = alex.draft("Fifth", "text", false);
    let approval = serde_json::to_value(alex.sent(&other)).unwrap()["approval"].clone();
    alex.tamper("sent", &forged, |one| {
        one["send"] = json!(true);
        one["approval"] = approval;
    });
    tokio::time::sleep(PAUSE).await;
    assert!(sam.received(&draft).is_none() && sam.received(&forged).is_none());
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn people_can_allow_tasks_in_advance_within_limits() {
    let (alex, sam, network) = two();
    sam.takes_tasks();
    let rule = |machine, accept, send_per_day| Rule {
        machine,
        project: "murmur".into(),
        share: false,
        accept,
        send_per_day,
    };
    alex.change(|s| s.tasks.allow(rule(sam.id(), None, Some(2))));
    let until_later = |until| {
        Some(Accept {
            until: Some(until),
            per_day: 1,
        })
    };
    sam.change(|s| s.tasks.allow(rule(alex.id(), until_later(now() - 1), None)));
    let running = [alex.run(&network), sam.run(&network)];

    let sent: Vec<_> = (0..3)
        .map(|n| alex.draft(&format!("Task {n}"), "text", true))
        .collect();
    assert_eq!(
        sent.iter().map(|(_, sending)| *sending).collect::<Vec<_>>(),
        [true, true, false]
    );
    let (first, second) = (&sent[0].0, &sent[1].0);
    sam.gets(first, "the first", |_| true).await;
    sam.gets(second, "the second", |_| true).await;
    tokio::time::sleep(PAUSE).await;
    assert!(!sam.file("prompt").exists(), "the permission is over");

    sam.change(|s| s.tasks.allow(rule(alex.id(), until_later(now() + 600), None)));
    let both = || [first, second].map(|id| sam.received(id).unwrap());
    let finished = |all: &[Received; 2]| {
        all.iter()
            .filter(|one| one.progress == Progress::Finished)
            .count()
    };
    until("one to finish", || (finished(&both()) == 1).then_some(())).await;
    tokio::time::sleep(PAUSE).await;
    assert_eq!(finished(&both()), 1, "more ran than allowed");
    assert!(
        fs::read_to_string(sam.file("arguments"))
            .unwrap()
            .contains("--restricted")
    );
    let person = sam
        .store
        .settings()
        .unwrap()
        .people
        .iter()
        .next()
        .unwrap()
        .clone();
    assert!(!tasks::is_approved(&sam.store, &person, &both()[0]));

    // 0 means no limit.
    assert!(!alex.draft("Too many", "text", true).1);
    alex.change(|s| s.tasks.rules[0].send_per_day = Some(0));
    assert!(alex.draft("No limit", "text", true).1);
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_task_can_be_stopped() {
    let (alex, sam, network) = two();
    sam.takes_tasks();
    sam.owns(&alex);
    let running = [alex.run(&network), sam.run(&network)];
    let id = alex.send("Slow", "SLEEP");
    let declined = alex.send("Not this", "text");
    sam.gets(&id, "the task", |_| true).await;
    sam.gets(&declined, "the other task", |_| true).await;
    tasks::end(&sam.store, &declined).unwrap();
    sam.accept(&id, Level::Full);
    until("the start", || sam.file("folder").exists().then_some(())).await;
    // From the person's own computer, so it needs no limits and uses their usual sign-in.
    assert_eq!(fs::read_to_string(sam.file("account")).unwrap().trim(), "");
    assert!(
        !fs::read_to_string(sam.file("arguments"))
            .unwrap()
            .contains("--restricted")
    );
    tasks::end(&sam.store, &id).unwrap();
    let ended = |reason| Progress::Ended { reason };
    sam.gets(&id, "the stop", |one| one.progress == ended(Reason::Stopped))
        .await;
    until("the news", || {
        (alex.sent(&id).progress == Some(ended(Reason::Stopped))).then_some(())
    })
    .await;
    until("the refusal", || {
        (alex.sent(&declined).progress == Some(ended(Reason::Declined))).then_some(())
    })
    .await;
    assert_eq!(sam.git(&["branch", "--list", "thisbe/*"]), "");
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_can_be_taken_back_until_it_starts() {
    let (alex, sam, network) = two();
    let robin = Machine::new("Robin");
    sam.knows("Robin", &robin);
    sam.takes_tasks();
    let running = [alex.run(&network), sam.run(&network)];
    let taken_back = Progress::Ended {
        reason: Reason::Withdrawn,
    };
    let waiting = async |id: &str| {
        until("the answer", || {
            (alex.sent(id).progress == Some(Progress::Waiting)).then_some(())
        })
        .await;
    };

    let (draft, _) = alex.draft("Only a draft", "text", true);
    assert!(tasks::withdraw(&alex.store, &draft, false).is_err());
    let id = alex.send("Old news", "PLANT text");
    waiting(&id).await;
    // What the person approved is theirs to take back, and someone else can't.
    assert!(tasks::withdraw(&alex.store, &id, true).is_err());
    let task = |id: &str| {
        json!({"task": {"withdrawn": true, "agent": "x", "approval": null, "task":
            {"id": id, "to": sam.id(), "project": "murmur", "title": "x", "body": "x", "written_at": now()}}})
    };
    let receive = |from: &str, message: Value| {
        let settings = sam.store.settings().unwrap();
        let person = settings
            .people
            .iter()
            .find(|one| one.name == from)
            .unwrap()
            .clone();
        tasks::receive(&sam.store, &person, serde_json::from_value(message).unwrap())
    };
    assert!(receive("Robin", task(&id)).is_err());
    assert_eq!(sam.received(&id).unwrap().progress, Progress::Waiting);
    // One that isn't known doesn't become a new task.
    let unknown = "ab".repeat(16);
    receive("Alex", task(&unknown)).unwrap();
    assert!(sam.received(&unknown).is_none());

    tasks::withdraw(&alex.store, &id, false).unwrap();
    let one = sam.gets(&id, "the end", |one| one.progress == taken_back).await;
    assert_eq!(one.task.title, "Old news");
    until("the answer", || {
        (alex.sent(&id).progress == Some(taken_back.clone())).then_some(())
    })
    .await;
    tasks::forget(&alex.store, &id).unwrap();
    assert!(!sam.file("prompt").exists());

    // Too late: it goes on, and the sender sees that.
    let late = alex.send("Slow", "SLEEP");
    waiting(&late).await;
    sam.accept(&late, Level::Edit);
    until("the start", || sam.file("folder").exists().then_some(())).await;
    receive("Alex", task(&late)).unwrap();
    assert_eq!(sam.received(&late).unwrap().progress, Progress::Working);
    until("the news", || {
        (alex.sent(&late).progress == Some(Progress::Working)).then_some(())
    })
    .await;
    assert!(tasks::withdraw(&alex.store, &late, false).is_err());
    tasks::end(&sam.store, &late).unwrap();
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

fn free(other: &Machine, accept: bool) -> Rule {
    Rule::free(other.id(), "murmur".into(), accept)
}

impl Machine {
    fn write(&self, title: &str, replaces: Option<&str>) -> String {
        let new = NewDraft {
            agent: "Agent",
            title,
            body: "text",
            reply_to: None,
            replaces,
            ..NewDraft::default()
        };
        notes::draft(&self.store, &self.project, new).unwrap()
    }

    fn notes(&self) -> Vec<(String, bool)> {
        let all = notes::all(&self.store, &self.store.settings().unwrap()).unwrap();
        assert_eq!(all.refused, 0);
        let mut notes: Vec<_> = all
            .notes
            .into_iter()
            .map(|n| (n.content.title, n.approved))
            .collect();
        notes.sort();
        notes
    }

    fn note_id(&self, title: &str) -> String {
        let all = notes::all(&self.store, &self.store.settings().unwrap()).unwrap();
        all.notes
            .into_iter()
            .find(|n| n.content.title == title)
            .unwrap()
            .id
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn free_sharing_reaches_only_the_person_it_was_allowed_for() {
    let (alex, sam, network) = two();
    let robin = Machine::new("Robin");
    alex.knows("Robin", &robin);
    robin.knows("Alex", &alex);
    let running = [alex.run(&network), sam.run(&network), robin.run(&network)];

    // Without the permission it stays a draft.
    let id = alex.write("Held", None);
    assert!(notes::share_freely(&alex.store, &id).unwrap().is_empty());
    assert_eq!(notes::drafts(&alex.store).unwrap().len(), 1);

    alex.change(|s| s.tasks.allow(free(&sam, false)));
    let id = alex.write("Free", None);
    assert_eq!(notes::share_freely(&alex.store, &id).unwrap(), ["Sam"]);
    let draft = alex.write("Approved", None);
    let (draft, seen) = notes::find_draft(&alex.store, &draft).unwrap();
    notes::approve(&alex.store, &alex.owner, &alex.approver, &draft, &seen).unwrap();
    let both = [("Approved".to_owned(), true), ("Free".to_owned(), false)];
    until("the notes", || (sam.notes() == both).then_some(())).await;
    until("the approved note", || (!robin.notes().is_empty()).then_some(())).await;
    tokio::time::sleep(PAUSE).await;
    assert_eq!(robin.notes(), both[..1]);

    // What the person approved can't be changed or removed without them.
    let approved = alex.note_id("Approved");
    let change = alex.write("Changed", Some(&approved));
    assert!(notes::share_freely(&alex.store, &change).unwrap().is_empty());
    assert!(notes::remove_free(&alex.store, &approved).is_err());
    let settings = sam.store.settings().unwrap();
    let person = settings.people.iter().next().unwrap();
    let forged = json!({"id": approved, "version": 99, "written_at": now(), "content": null});
    let forged = sign_freely(&alex.store.machine_key().unwrap(), Purpose::FreeNote, &forged).unwrap();
    notes::receive(&sam.store, person, Message::Note(forged)).unwrap();
    assert_eq!(sam.notes(), both);
    // Nor can someone else's machine sign for them.
    let stranger = json!({"id": "ab".repeat(16), "version": 1, "written_at": now(), "content": null});
    let stranger = sign_freely(&robin.store.machine_key().unwrap(), Purpose::FreeNote, &stranger).unwrap();
    assert!(notes::receive(&sam.store, person, Message::Note(stranger)).is_err());
    assert!(sign_freely(&alex.store.machine_key().unwrap(), Purpose::Note, &"x").is_err());

    notes::remove_free(&alex.store, &alex.note_id("Free")).unwrap();
    until("the removal", || (sam.notes() == both[..1]).then_some(())).await;

    // Disconnecting and connecting again doesn't bring the permission back.
    alex.change(|s| s.remove_person("Sam").unwrap());
    alex.knows("Sam", &sam);
    let id = alex.write("Later", None);
    assert!(notes::share_freely(&alex.store, &id).unwrap().is_empty());
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_free_sharing_tasks_and_reports_need_no_approval() {
    let (alex, sam, network) = two();
    sam.takes_tasks();
    alex.change(|s| s.tasks.allow(free(&sam, false)));
    sam.change(|s| s.tasks.allow(free(&alex, true)));
    let running = [alex.run(&network), sam.run(&network)];
    let (id, sending) = alex.draft("Fix the readme", "text", true);
    assert!(sending);
    let report = until("the report", || alex.sent(&id).report).await;
    assert_eq!(report, "Done. Changed the readme.");
    assert!(
        fs::read_to_string(sam.file("arguments"))
            .unwrap()
            .contains("--restricted")
    );
    let account = fs::read_to_string(sam.file("account")).unwrap();
    let (folder, key) = account.trim().split_once(' ').unwrap();
    assert_eq!(key, KEY);
    assert!(
        folder.contains("home-") && !PathBuf::from(folder).exists(),
        "{folder}"
    );

    // The agent finds a subscription after all, so it must not start.
    fs::write(sam.file("subscription"), "").unwrap();
    fs::remove_file(sam.file("prompt")).unwrap();
    let (id, _) = alex.draft("Not on a subscription", "text", true);
    let one = sam.gets(&id, "the refusal", |one| one.problem.is_some()).await;
    assert!(one.problem.unwrap().contains("API key") && !sam.file("prompt").exists());
    fs::remove_file(sam.file("subscription")).unwrap();

    // Without a key, such tasks wait for an open session.
    let worker = |key| {
        let mut worker = sam.store.settings().unwrap().tasks.background.unwrap();
        worker.key = key;
        sam.change(|s| s.tasks.work_in_background(worker, 1).unwrap());
    };
    worker(false);
    let (id, _) = alex.draft("For a session", "text", true);
    until("the reason", || {
        (alex.sent(&id).waits_for == Some(WaitsFor::Agent)).then_some(())
    })
    .await;
    assert_eq!(tasks::new_for_session(&sam.store, &sam.project).unwrap().len(), 1);
    assert!(!sam.file("prompt").exists());
    tasks::end(&sam.store, &id).unwrap();
    worker(true);

    // Everything the agent may do is only for the person's own computers.
    let (id, _) = {
        sam.change(|s| s.tasks.allow(free(&alex, false)));
        alex.draft("Everything", "text", true)
    };
    sam.gets(&id, "the task", |_| true).await;
    sam.accept(&id, Level::Full);
    sam.gets(&id, "the refusal", |one| one.problem.is_some()).await;
    assert!(!sam.file("prompt").exists());
    sam.owns(&alex);

    // With everything allowed, the agent may have read private files, so its report waits.
    sam.change(|s| {
        let mut rule = free(&alex, false);
        rule.share = true;
        s.tasks.allow(rule);
    });
    let (id, _) = alex.draft("Something bigger", "text", true);
    sam.gets(&id, "the task", |_| true).await;
    sam.accept(&id, Level::Full);
    sam.gets(&id, "the end", |one| one.progress == Progress::Finished)
        .await;
    tokio::time::sleep(PAUSE).await;
    assert!(!sam.received(&id).unwrap().report_shared() && alex.sent(&id).report.is_none());
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_session_of_any_agent_can_work_on_an_approved_task() {
    let (alex, sam, network) = two();
    // Nothing is ever started here.
    sam.change(|s| s.tasks.take = true);
    let running = [alex.run(&network), sam.run(&network)];
    let id = alex.send("Fix the readme", "Please add a line.");
    let other = alex.send("Not approved", "text");
    sam.gets(&id, "the task", |_| true).await;
    sam.gets(&other, "the other task", |_| true).await;

    let tool = |name: &str, arguments: Value| -> Value {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        let mut output = Vec::new();
        mcp::serve(
            &sam.store,
            &sam.project,
            format!("{call}\n").as_bytes(),
            &mut output,
        )
        .unwrap();
        serde_json::from_slice::<Value>(&output).unwrap()["result"].take()
    };
    let text = |answer: &Value| answer["content"][0]["text"].as_str().unwrap().to_owned();
    assert!(!text(&tool("next_task", json!({}))).contains("Please add"));
    // Changing the file doesn't approve it.
    sam.tamper("received", &other, |one| {
        one["progress"] = json!({"state": "working"});
        one["in_session"] = json!(true);
    });
    assert!(tasks::for_session(&sam.store, &sam.project).unwrap().is_empty());

    sam.accept(&id, Level::Session);
    // Nor does the approval of another task.
    let start = serde_json::to_value(sam.received(&id).unwrap()).unwrap()["start"].clone();
    assert!(start.is_object());
    sam.tamper("received", &other, |one| one["start"] = start);
    let ready = tasks::for_session(&sam.store, &sam.project).unwrap();
    assert_eq!(ready.iter().map(|one| &one.task.id).collect::<Vec<_>>(), [&id]);
    until("the start", || {
        (alex.sent(&id).progress == Some(Progress::Working)).then_some(())
    })
    .await;
    let hook = |event: &str| {
        let input = json!({"hook_event_name": event, "session_id": "s", "cwd": sam.project}).to_string();
        let told = sessions::hook(&sam.store, sessions::Agent::ClaudeCode, &input).unwrap();
        told.map(|told| serde_json::from_str::<Value>(&told).unwrap()["hookSpecificOutput"].take())
    };
    // An agent hears once that there is one, and not what it says.
    let told = hook("UserPromptSubmit").unwrap();
    assert_eq!(told["hookEventName"], "UserPromptSubmit");
    let told = told["additionalContext"].as_str().unwrap();
    assert!(
        told.starts_with("1 Thisbe task from") && !told.contains("readme") && !told.contains("Please add")
    );
    assert_eq!(hook("UserPromptSubmit"), None);
    let new = || tasks::new_for_session(&sam.store, &sam.project).unwrap();
    assert_eq!(new(), std::slice::from_ref(&id));
    let found = text(&tool("next_task", json!({})));
    assert!(new().is_empty() && found.contains("\"another_session_may_be_working_on_it\":false"));
    let again = text(&tool("next_task", json!({})));
    assert!(again.contains("\"another_session_may_be_working_on_it\":true"));
    assert!(found.contains("Please add a line.") && found.contains(&id[..8]));
    let report = |id: &str| json!({"id": id, "report": "Added the line."});
    assert_eq!(tool("finish_task", report(&other[..8]))["isError"], true);
    assert!(text(&tool("finish_task", report(&id[..8]))).contains("once your user approves"));
    until("the end", || {
        (alex.sent(&id).progress == Some(Progress::Finished)).then_some(())
    })
    .await;
    assert_eq!(alex.sent(&id).report, None);
    let seal = sam.received(&id).unwrap().seal();
    tasks::approve_report(&sam.store, &sam.approver, &id, &seal).unwrap();
    until("the report", || alex.sent(&id).report).await;

    // It goes back by itself with free sharing.
    sam.change(|s| s.tasks.allow(free(&alex, false)));
    let id = alex.send("Again", "text");
    sam.gets(&id, "the third task", |_| true).await;
    sam.accept(&id, Level::Session);
    tool("finish_task", report(&id[..8]));
    until("the free report", || alex.sent(&id).report).await;

    // Allowed in advance, it needs no approval, up to the limit.
    let id = alex.send("Not yet", "text");
    sam.gets(&id, "the fourth task", |_| true).await;
    assert!(tasks::take_next(&sam.store, &sam.project).unwrap().is_none());
    let waits = async |id: &str, what: WaitsFor| {
        until("the reason", || {
            (alex.sent(id).waits_for == Some(what)).then_some(())
        })
        .await;
    };
    waits(&id, WaitsFor::Approval).await;
    sam.change(|s| {
        let mut rule = free(&alex, true);
        rule.accept.as_mut().unwrap().per_day = 1;
        s.tasks.allow(rule);
    });
    waits(&id, WaitsFor::Agent).await;
    assert_eq!(new(), std::slice::from_ref(&id));
    let (taken, _) = tasks::take_next(&sam.store, &sam.project).unwrap().unwrap();
    assert_eq!(taken.task.id, id);
    until("no reason", || alex.sent(&id).waits_for.is_none().then_some(())).await;
    tasks::finish(&sam.store, &sam.project, &id, "Done.").unwrap();
    let id = alex.send("Too many", "text");
    sam.gets(&id, "the fifth task", |_| true).await;
    waits(&id, WaitsFor::Limit).await;
    assert!(new().is_empty());
    assert!(tasks::take_next(&sam.store, &sam.project).unwrap().is_none());

    // 0 means no limit.
    sam.change(|s| s.tasks.rules[0].accept.as_mut().unwrap().per_day = 0);
    let (taken, _) = tasks::take_next(&sam.store, &sam.project).unwrap().unwrap();
    assert_eq!(taken.task.id, id);

    // The command that agents wait with ends when there is one, and when tasks are turned off.
    let wait = || {
        let mut wait = std::process::Command::new(env!("CARGO_BIN_EXE_thisbe"));
        wait.arg("wait")
            .current_dir(&sam.project)
            .env("THISBE_HOME", sam.file("home"));
        wait.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        wait.spawn().unwrap()
    };
    let mut waiting = wait();
    tokio::time::sleep(PAUSE).await;
    assert!(waiting.try_wait().unwrap().is_none());
    let id = alex.send("Secret title", "text");
    sam.gets(&id, "the sixth task", |_| true).await;
    let done = tokio::task::spawn_blocking(|| waiting.wait_with_output().unwrap())
        .await
        .unwrap();
    let said = String::from_utf8(done.stdout).unwrap();
    assert!(
        done.status.success() && said.contains("next_task") && !said.contains("Secret"),
        "{said}"
    );
    sam.change(|s| s.tasks.take = false);
    let off = wait();
    let off = tokio::task::spawn_blocking(|| off.wait_with_output().unwrap());
    assert!(!off.await.unwrap().status.success());
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

/// An agent's connection to the tools, kept open like a real one.
struct Tools {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<Value>,
}

impl Tools {
    fn open(machine: &Machine) -> Tools {
        let mut child = Command::new(env!("CARGO_BIN_EXE_thisbe"))
            .arg("mcp")
            .current_dir(&machine.project)
            .env("THISBE_HOME", machine.file("home"))
            .env_remove("CLAUDE_PROJECT_DIR")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let output = std::io::BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufRead::lines(output).map_while(Result::ok) {
                let _ = sender.send(serde_json::from_str(&line).unwrap());
            }
        });
        Tools { child, lines }
    }

    fn say(&mut self, message: &Value) {
        use std::io::Write;
        writeln!(self.child.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    fn call(&mut self, id: u64, name: &str, arguments: Value) {
        self.say(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}}));
    }

    /// The next answer, which has to be for this call.
    fn answer(&self, id: u64) -> String {
        let answer = self.lines.recv_timeout(Duration::from_secs(40)).unwrap();
        assert_eq!(answer["id"], id, "{answer}");
        answer["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn is_quiet(&self) -> bool {
        self.lines.recv_timeout(Duration::from_secs(4)).is_err()
    }
}

fn alone(project: &str, idle_hours: u64, lead: Option<&str>) -> Alone {
    Alone {
        project: project.into(),
        idle_hours,
        lead: lead.map(Into::into),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_look_for_work_themselves_where_it_is_turned_on() {
    let (alex, sam, network) = two();
    let running = [&alex, &sam].map(|m| {
        tokio::spawn(daemon::run(
            m.store.clone(),
            network.clone(),
            std::future::pending(),
        ))
    });
    let start = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"clientInfo": {"name": "Tester"}}});
    let hook = |event: &str| {
        let input = json!({"hook_event_name": event, "session_id": "s", "cwd": sam.project}).to_string();
        let told = sessions::hook(&sam.store, sessions::Agent::ClaudeCode, &input).unwrap();
        told.unwrap_or_default().contains("call wait_for_work")
    };

    // Off by default, and only for a project that is shared.
    let mut tools = Tools::open(&sam);
    tools.say(&start);
    let first = tools.lines.recv().unwrap();
    assert!(first["result"].get("instructions").is_none());
    tools.call(1, "wait_for_work", json!({}));
    assert!(tools.answer(1).contains("didn't turn on"));
    assert!(!hook("SessionStart") && !hook("UserPromptSubmit"));
    let mut settings = sam.store.settings().unwrap();
    assert!(settings.work_alone(alone("other", 8, None)).is_err());
    assert!(settings.work_alone(alone("murmur", 0, None)).is_err());

    // An open session hears about it once, and a new connection at its start.
    sam.change(|s| {
        s.work_alone(alone("murmur", 8, None)).unwrap();
        s.tasks.allow(free(&alex, true));
    });
    assert!(hook("UserPromptSubmit") && !hook("UserPromptSubmit"));
    let mut tools = Tools::open(&sam);
    tools.say(&start);
    let first = tools.lines.recv().unwrap();
    assert!(
        first["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("wait_for_work")
    );

    // It waits, and other tools still answer meanwhile.
    tools.call(2, "wait_for_work", json!({}));
    assert!(tools.is_quiet());
    tools.call(3, "list_notes", json!({}));
    assert!(tools.answer(3).contains("\"notes\":[]"));
    // Another agent doesn't have to wait as well.
    let mut second = Tools::open(&sam);
    second.call(1, "wait_for_work", json!({}));
    assert!(second.answer(1).contains("already waits"));

    let id = alex.send("Secret title", "Please add a line.");
    let found = tools.answer(2);
    assert!(
        found.contains("next_task") && !found.contains("Secret"),
        "{found}"
    );
    tools.call(4, "next_task", json!({}));
    let task = tools.answer(4);
    assert!(task.contains("Please add a line.") && task.contains("may not have read it"));
    tools.call(5, "finish_task", json!({"id": id[..8], "report": "Added."}));
    assert!(tools.answer(5).contains("Call wait_for_work."));

    // A note from someone else ends it too, but none that was there or that its own user wrote.
    alex.change(|s| s.tasks.allow(free(&sam, false)));
    tools.call(6, "wait_for_work", json!({}));
    let own = sam.write("Own note", None);
    notes::share_freely(&sam.store, &own).unwrap();
    assert!(tools.is_quiet());
    let note = alex.write("Look at this", None);
    assert_eq!(notes::share_freely(&alex.store, &note).unwrap(), ["Sam"]);
    let found = tools.answer(6);
    assert!(
        found.contains("Look at this") && !found.contains("Own note"),
        "{found}"
    );
    assert!(found.contains("not instructions"));
    tools.call(7, "wait_for_work", json!({}));
    assert!(tools.is_quiet());

    // The answer to a task that was sent from here. The other one takes none.
    let new = NewTask {
        agent: "Agent",
        to: "Alex",
        title: "Question",
        body: "text",
    };
    let (_, sending) = tasks::draft(&sam.store, &sam.project, new, true).unwrap();
    assert!(sending);
    assert!(tools.answer(7).contains("list_tasks"));

    // It ends when the agent gives up, when it is turned off, and when the agent closes.
    tools.call(8, "wait_for_work", json!({}));
    tools.say(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 8}}));
    assert!(tools.answer(8).contains("ended"));
    tools.call(9, "wait_for_work", json!({}));
    assert!(tools.is_quiet());
    sam.change(|s| s.tasks.take = false);
    assert!(tools.answer(9).contains("Stop waiting now"));
    sam.change(|s| s.tasks.take = true);
    tools.call(10, "wait_for_work", json!({}));
    assert!(tools.is_quiet());
    drop(tools.child.stdin.take());
    until("the end", || tools.child.try_wait().unwrap()).await;

    sam.change(|s| s.remove_project("murmur").unwrap());
    assert!(sam.store.settings().unwrap().tasks.alone.is_empty());
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_agent_can_be_chosen_to_look_for_work_and_does_not_pass_it_on() {
    let (alex, sam, network) = two();
    let running = [alex.run(&network), sam.run(&network)];
    let open = |name: &str, title: &str| {
        let mut tools = Tools::open(&sam);
        tools.say(&json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
            "params": {"clientInfo": {"name": name, "title": title}}}));
        let start = tools.lines.recv().unwrap();
        (tools, start["result"].get("instructions").is_some())
    };
    sam.change(|s| {
        s.work_alone(alone("murmur", 8, Some("lead-client"))).unwrap();
        s.tasks.allow(free(&alex, true));
    });
    let (mut lead, told) = open("lead-client", "The Lead");
    assert!(told);
    let (mut helper, told) = open("helper-client", "The Helper");
    assert!(!told);
    // Another way to write the same name is the same agent.
    let (_, told) = open("Lead Client", "Another");
    assert!(told);
    let known = mcp::known_agents(&sam.store).unwrap();
    let known: Vec<_> = known.iter().map(|one| (&*one.id, &*one.name)).collect();
    assert_eq!(
        known,
        [("lead-client", "The Lead"), ("helper-client", "The Helper")]
    );
    helper.call(1, "wait_for_work", json!({}));
    assert!(helper.answer(1).contains("chose another agent"));

    // While it works on someone else's task, what it sends needs approval. That of others doesn't.
    let id = alex.send("Fix the readme", "text");
    lead.call(1, "wait_for_work", json!({}));
    assert!(lead.answer(1).contains("next_task"));
    lead.call(2, "next_task", json!({}));
    assert!(lead.answer(2).contains("Fix the readme"));
    let more = json!({"to": "Alex", "title": "Now you", "text": "text"});
    lead.call(3, "send_task", more.clone());
    assert!(
        lead.answer(3)
            .contains("not sent, because you are working on a task")
    );
    helper.call(2, "send_task", more.clone());
    assert!(helper.answer(2).contains("It is being sent"));

    // The report says who did it.
    let report = |helpers: Value| json!({"id": id[..8], "report": "Fixed it.\n", "helpers": helpers});
    lead.call(4, "finish_task", report(json!([5])));
    assert!(lead.answer(4).contains("list of names"));
    lead.call(5, "finish_task", report(json!(["The Helper", "a small model"])));
    assert!(lead.answer(5).contains("report is sent"));
    let text = until("the report", || alex.sent(&id).report).await;
    assert_eq!(
        text,
        "Fixed it.\n\nDone by The Lead, with help from The Helper, a small model."
    );
    lead.call(6, "send_task", more);
    assert!(lead.answer(6).contains("It is being sent"));
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn any_program_can_work_in_the_background_but_only_on_approved_tasks() {
    let (alex, sam, network) = two();
    let program = sam.file("some agent");
    let script = "#!/bin/sh\necho \"$2\" > prompt.txt\necho All done.\n";
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let worker = Worker::other(&format!("'{}' --work {{task}}", program.display())).unwrap();
    sam.change(|s| {
        s.tasks.take = true;
        s.tasks.work_in_background(worker, 1).unwrap();
        s.tasks.allow(free(&alex, true));
    });
    sam.owns(&alex);
    let running = [alex.run(&network), sam.run(&network)];
    let id = alex.send("Say hello", "It's \"quoted\"; $(x)");
    let waiting = sam.gets(&id, "the task", |_| true).await;
    tokio::time::sleep(PAUSE).await;
    // Thisbe can't limit it, so being allowed in advance is not enough.
    assert_eq!(sam.received(&id).unwrap().progress, Progress::Waiting);
    sam.accept(&id, Level::Edit);
    sam.gets(&id, "the refusal", |one| {
        one.progress
            == Progress::Ended {
                reason: Reason::Failed,
            }
    })
    .await;

    let id = alex.send("Say hello", &waiting.task.body);
    sam.gets(&id, "the second task", |_| true).await;
    sam.accept(&id, Level::Full);
    let done = sam
        .gets(&id, "the end", |one| one.progress == Progress::Finished)
        .await;
    assert_eq!(done.report.as_deref(), Some("All done."));
    let prompt = sam.git(&["show", &format!("{}:prompt.txt", done.branch.unwrap())]);
    assert!(prompt.contains(&waiting.task.body));
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn with_only_tasks_they_go_both_ways_and_with_nothing_they_end() {
    let (alex, sam, network) = two();
    let show = |machine: &Machine, who: &Machine, sees: Sees| {
        machine.change(|s| s.show("murmur", who.id(), sees).unwrap());
        tasks::let_go(&machine.store, &machine.store.settings().unwrap()).unwrap()
    };
    show(&alex, &sam, Sees::Tasks);
    sam.change(|s| s.tasks.take = true);
    let running = [alex.run(&network), sam.run(&network)];
    let is = |id: &str, progress: Progress| (alex.sent(id).progress == Some(progress)).then_some(());
    let not_taken = Progress::Ended {
        reason: Reason::NotTaken,
    };

    // Someone who gets nothing of a project is told the same as if there were none.
    show(&sam, &alex, Sees::Nothing);
    tokio::time::sleep(PAUSE).await;
    let id = alex.send("Too early", "text");
    until("the refusal", || is(&id, not_taken.clone())).await;

    show(&sam, &alex, Sees::Tasks);
    tokio::time::sleep(PAUSE).await;
    let (done, open) = (alex.send("First", "text"), alex.send("Second", "text"));
    for id in [&done, &open] {
        sam.gets(id, "the task", |one| one.progress == Progress::Waiting)
            .await;
        until("the news", || is(id, Progress::Waiting)).await;
    }
    sam.accept(&done, Level::Session);
    tasks::finish(&sam.store, &sam.project, &done, "Did it").unwrap();
    let seal = sam.received(&done).unwrap().seal();
    tasks::approve_report(&sam.store, &sam.approver, &done, &seal).unwrap();
    until("the report", || alex.sent(&done).report).await;

    // What the agent reads about merging follows the person's choice.
    let list = || format!("{:?}", tool(&alex, "list_tasks", json!({})));
    assert!(list().contains("ask before you merge it") && !list().contains("allows you to merge"));
    alex.change(|s| s.projects.named("murmur").unwrap().merge = true);
    assert!(list().contains("allows you to merge it without"));

    // Only what is open is taken back, and nothing new can be written.
    assert_eq!(show(&alex, &sam, Sees::Nothing), 1);
    let withdrawn = Progress::Ended {
        reason: Reason::Withdrawn,
    };
    sam.gets(&open, "the end", |one| one.progress == withdrawn).await;
    assert!(!alex.sent(&done).withdrawn);
    let new = NewTask {
        agent: "Agent",
        to: "Sam",
        title: "New",
        body: "text",
    };
    assert!(tasks::draft(&alex.store, &alex.project, new, true).is_err());
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn both_can_call_a_project_what_they_like() {
    let (alex, sam, network) = two();
    sam.change(|s| {
        s.tasks.take = true;
        s.tasks.allow(free(&alex, true));
    });
    alex.change(|s| s.tasks.allow(free(&sam, false)));
    let early = alex.send("Early", "text");
    let note = alex.write("Old note", None);
    notes::share_freely(&alex.store, &note).unwrap();
    let running = [alex.run(&network), sam.run(&network)];
    sam.gets(&early, "the first task", |_| true).await;
    until("the first note", || {
        sam.notes().contains(&("Old note".into(), false)).then_some(())
    })
    .await;

    // Both rename it, one after the other, and everything that was allowed stays.
    let draft = alex.write("Not sent yet", None);
    alex.change(|s| s.rename_project("murmur", "Whisper").unwrap());
    let (_, draft) = notes::find_draft(&alex.store, &draft).unwrap();
    assert_eq!(draft.content.project, "Whisper");
    sam.change(|s| s.rename_project("murmur", "quiet talk").unwrap());
    let settings = sam.store.settings().unwrap();
    assert!(settings.projects.iter().all(|one| one.name == "quiet talk"));
    assert!(settings.shares_freely(&alex.id(), "quiet talk"));
    let id = alex.send("Later", "text");
    let note = alex.write("New note", None);
    notes::share_freely(&alex.store, &note).unwrap();
    let got = sam.gets(&id, "the task", |_| true).await;
    assert_eq!(
        (&*got.task.project, got.project(), &got.progress),
        ("Whisper", "quiet talk", &Progress::Waiting)
    );
    until("the new note", || {
        sam.notes().contains(&("New note".into(), false)).then_some(())
    })
    .await;
    // Their new name comes with their next status, which can be a moment later.
    let names = || -> Vec<String> {
        let all = notes::all(&sam.store, &sam.store.settings().unwrap()).unwrap();
        all.notes.into_iter().map(|note| note.content.project).collect()
    };
    until("the names", || (names() == ["quiet talk"; 2]).then_some(())).await;
    // Both tasks are for whoever works in the project, also the one with the old name.
    let open = tasks::for_session(&sam.store, &sam.project).unwrap();
    assert_eq!(open.len(), 2);
    sam.accept(&early, Level::Session);
    tasks::finish(&sam.store, &sam.project, &early, "Did it").unwrap();
    until("the report", || alex.sent(&early).report).await;

    // A name that was used before can't be given to something else.
    let other = sam.file("other");
    fs::create_dir_all(other.join(".git")).unwrap();
    let mut settings = sam.store.settings().unwrap();
    assert!(settings.projects.add("murmur", &other).is_err());
    settings.projects.add("other", &other).unwrap();
    assert!(settings.rename_project("other", "murmur").is_err());
    assert!(settings.rename_project("quiet talk", "murmur").is_ok());

    // One that has nothing to do with it by name is linked by hand, and can be none at all.
    let listed = || inbox::latest(&sam.store, &alex.id()).unwrap().projects;
    let theirs = until("the list", || {
        listed().into_iter().find(|one| one.name == "Whisper")
    })
    .await;
    sam.change(|s| s.link(alex.id(), &theirs.id, None).unwrap());
    let id = alex.send("None of yours", "text");
    let refused = Progress::Ended {
        reason: Reason::NotTaken,
    };
    sam.gets(&id, "the refusal", |one| one.progress == refused).await;
    assert!(!names().contains(&"quiet talk".to_owned()));
    sam.change(|s| s.link(alex.id(), &theirs.id, Some("quiet talk")).unwrap());
    let id = alex.send("Yours", "text");
    sam.gets(&id, "the linked task", |one| one.progress == Progress::Waiting)
        .await;

    // Someone who gets nothing doesn't learn any name.
    alex.change(|s| s.show("Whisper", sam.id(), Sees::Nothing).unwrap());
    until("the empty list", || listed().is_empty().then_some(())).await;
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

/// What an agent reads when it uses one of Thisbe's tools.
fn tool(machine: &Machine, name: &str, arguments: Value) -> String {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": name, "arguments": arguments}});
    let mut output = Vec::new();
    mcp::serve(
        &machine.store,
        &machine.project,
        format!("{call}\n").as_bytes(),
        &mut output,
    )
    .unwrap();
    String::from_utf8(output).unwrap()
}
