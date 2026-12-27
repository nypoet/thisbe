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
use thisbe::approval::{Approver, Owner};
use thisbe::network::Network;
use thisbe::settings::{Person, Settings};
use thisbe::store::{Store, now};
use thisbe::tasks::{self, Accept, Level, NewTask, Progress, Reason, Received, Rule, Sent};
use thisbe::{daemon, runner};

const PASSWORD: &str = "correct horse battery";

/// Does what the real one could do to its copy, and writes down how it was started.
const AGENT: &str = r#"#!/bin/sh
here=$(dirname "$0")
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
        machine.change(|s| s.projects.add("murmur", &machine.project).map(drop).unwrap());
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
        let person = Person {
            name: name.into(),
            machine: other.id(),
            approval_key: other.owner.public_key().into(),
        };
        self.change(|s| s.people.add(person).map(drop).unwrap());
    }

    fn takes_tasks(&self) {
        let program = self.file("agent");
        fs::write(&program, AGENT).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        self.change(|s| s.tasks.turn_on(program, 1).unwrap());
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

async fn until<T>(what: &str, look: impl Fn() -> Option<T>) -> T {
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
        accept,
        send_per_day,
    };
    alex.change(|s| s.tasks.allow(rule(sam.id(), None, Some(2))));
    let until_later = |until| Some(Accept { until, per_day: 1 });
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
    running.iter().for_each(tokio::task::JoinHandle::abort);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_task_can_be_stopped() {
    let (alex, sam, network) = two();
    sam.takes_tasks();
    let running = [alex.run(&network), sam.run(&network)];
    let id = alex.send("Slow", "SLEEP");
    let declined = alex.send("Not this", "text");
    sam.gets(&id, "the task", |_| true).await;
    sam.gets(&declined, "the other task", |_| true).await;
    tasks::end(&sam.store, &declined).unwrap();
    sam.accept(&id, Level::Full);
    until("the start", || sam.file("folder").exists().then_some(())).await;
    // What the person's own agent may do needs no limits here.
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
