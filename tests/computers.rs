//! Several computers of one person, and who gets to know about them.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use iroh::address_lookup::memory::MemoryLookup;
use iroh::{EndpointId, SecretKey};
use serde_json::{Value, json};
use thisbe::approval::{Purpose, Signed};
use thisbe::network::Network;
use thisbe::notes::{self, NewDraft};
use thisbe::pairing::{self, Invite, Me, Meet};
use thisbe::projects::Sees;
use thisbe::settings::{Person, Settings};
use thisbe::store::Store;
use thisbe::tasks::{self, NewTask, Progress, Rule};
use thisbe::{computers, daemon, inbox, sessions};

const PASSWORD: &str = "correct horse battery";

struct Machine {
    _temp: tempfile::TempDir,
    store: Store,
    project: PathBuf,
}

impl Machine {
    fn new(person: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("work");
        let made = Command::new("git").args(["init", "-q"]).arg(&project).status();
        assert!(made.unwrap().success());
        let store = Store::new(temp.path().join("home"));
        store.set_up(person, PASSWORD).unwrap();
        let machine = Machine {
            _temp: temp,
            store,
            project,
        };
        machine.approve(|s| s.projects.add("murmur", &machine.project).unwrap().others = Sees::Everything);
        machine
    }

    fn try_approve<T>(&self, edit: impl FnOnce(&mut Settings) -> Result<T>) -> Result<T> {
        let owner = self.store.owner().unwrap();
        let approver = owner.unlock(PASSWORD).unwrap();
        self.store.change(&owner, &approver, edit)
    }

    fn approve(&self, edit: impl FnOnce(&mut Settings)) {
        self.try_approve(|s| {
            edit(s);
            Ok(())
        })
        .unwrap();
    }

    fn id(&self) -> EndpointId {
        self.store.machine_key().unwrap().public()
    }

    fn settings(&self) -> Settings {
        self.store.settings().unwrap()
    }

    fn person(&self, name: &str) -> Person {
        let key = self.store.owner().unwrap().public_key().to_owned();
        Person::new(name.into(), self.id(), key)
    }

    fn names(&self) -> Vec<String> {
        self.settings().people.iter().map(|p| p.name.clone()).collect()
    }

    fn suggested(&self) -> Vec<String> {
        let all = computers::suggestions(&self.store, &self.settings()).unwrap();
        all.into_iter().map(|one| one.person.name).collect()
    }

    fn accept(&self, other: &Machine) -> Result<()> {
        let id = other.id().to_string();
        self.try_approve(|s| computers::accept(&self.store, s, &[id]))
    }

    /// The list for others, or for the person's own computers.
    fn list(&self, own: bool) -> Signed {
        let lists = serde_json::to_value(self.settings().lists.unwrap()).unwrap();
        serde_json::from_value(lists[if own { "own" } else { "others" }].clone()).unwrap()
    }

    /// Gets the other's list, as if it had just been sent.
    fn hear(&self, from: &Machine) -> Result<()> {
        let settings = self.settings();
        let person = settings.people.with_machine(&from.id()).unwrap();
        computers::receive(&self.store, person, &from.list(person.mine))
    }

    fn me(&self, computer: Option<&str>) -> Me {
        let owner = self.store.owner().unwrap();
        let approver = owner.unlock(PASSWORD).unwrap();
        let key = self.store.machine_key().unwrap();
        Me::new(&self.settings().person, computer, &owner, &approver, key).unwrap()
    }
}

/// Connects two people.
fn meet(a: &Machine, a_name: &str, b: &Machine, b_name: &str) {
    a.approve(|s| s.people.add(b.person(b_name)).map(drop).unwrap());
    b.approve(|s| s.people.add(a.person(a_name)).map(drop).unwrap());
}

/// Connects two computers of one person.
fn join_own(a: &Machine, a_name: &str, b: &Machine, b_name: &str) {
    for (one, one_name, other, other_name) in [(a, a_name, b, b_name), (b, b_name, a, a_name)] {
        let person = Person {
            mine: true,
            ..other.person(other_name)
        };
        one.approve(|s| computers::add_own(s, one_name, person).map(drop).unwrap());
    }
}

async fn wait(what: &str, check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn hears(machine: &Machine, from: &Machine, summary: &str) -> bool {
    let latest = inbox::latest(&machine.store, &from.id()).unwrap();
    let mut summaries = latest.sessions.iter().filter_map(|s| s.summary.as_deref());
    summaries.any(|text| text == summary)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_computer_is_connected_after_one_approval_on_each_side() {
    let (laptop, desktop, sam) = (Machine::new("Alex"), Machine::new("Alex"), Machine::new("Sam"));
    meet(&laptop, "Alex", &sam, "Sam");
    sam.approve(|s| s.tasks.allow(Rule::free(laptop.id(), "murmur".into(), true)));
    let network = Network::Private(MemoryLookup::new());
    let run = |machine: &Machine| {
        let (store, network) = (machine.store.clone(), network.clone());
        tokio::spawn(daemon::run(store, network, std::future::pending()))
    };
    let first = run(&laptop);
    run(&desktop);
    run(&sam);
    for (machine, text) in [(&desktop, "On the desktop"), (&sam, "By Sam")] {
        sessions::set_summary(&machine.store, None, "Claude Code", &machine.project, text).unwrap();
    }

    join_own(&laptop, "laptop", &desktop, "desktop");
    wait("the suggestions", || {
        sam.suggested() == ["Alex (desktop)"] && desktop.suggested() == ["Sam"]
    })
    .await;
    wait("own status", || hears(&laptop, &desktop, "On the desktop")).await;

    // Nothing goes between them until both people approved it.
    sam.accept(&desktop).unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!hears(&sam, &desktop, "On the desktop") && !hears(&desktop, &sam, "By Sam"));
    desktop.accept(&sam).unwrap();
    // Sam had already given the laptop everything, but the desktop only knows Sam from the laptop.
    wait("Sam's status", || hears(&desktop, &sam, "By Sam")).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!hears(&sam, &desktop, "On the desktop"));
    desktop.approve(|s| s.show("murmur", sam.id(), Sees::Everything).unwrap());
    wait("both statuses", || {
        hears(&sam, &desktop, "On the desktop") && hears(&desktop, &sam, "By Sam")
    })
    .await;
    assert_eq!((sam.suggested().len(), desktop.suggested().len()), (0, 0));

    // Permissions are for one computer.
    let settings = sam.settings();
    assert!(settings.tasks.shares_freely(&laptop.id(), "murmur"));
    assert!(!settings.tasks.shares_freely(&desktop.id(), "murmur"));

    // Taking it away on the laptop is enough, and what was allowed for it is forgotten.
    sam.approve(|s| s.tasks.allow(Rule::free(desktop.id(), "murmur".into(), false)));
    laptop.approve(|s| s.remove_person("desktop").unwrap());
    wait("the removal", || sam.names() == ["Alex"]).await;
    assert!(!sam.settings().tasks.shares_freely(&desktop.id(), "murmur"));
    assert!(sam.suggested().is_empty() && sam.accept(&desktop).is_err());
    wait("the deleted status", || {
        let _ = daemon::tidy_all(&sam.store, &sam.settings());
        !hears(&sam, &desktop, "On the desktop")
    })
    .await;
    sessions::set_summary(&sam.store, None, "Claude Code", &sam.project, "Not for it").unwrap();
    wait("Sam's news", || hears(&laptop, &sam, "Not for it")).await;
    assert!(!hears(&desktop, &sam, "Not for it"));
    first.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn own_computers_show_the_same_notes_and_tasks_and_others_do_not() {
    let [laptop, desktop] = [(); 2].map(|()| Machine::new("Alex"));
    let (sam, robin) = (Machine::new("Sam"), Machine::new("Robin"));
    meet(&laptop, "Alex", &sam, "Sam");
    meet(&laptop, "Alex", &robin, "Robin");
    join_own(&laptop, "laptop", &desktop, "desktop");
    laptop.approve(|s| s.tasks.allow(Rule::free(sam.id(), "murmur".into(), false)));
    sam.approve(|s| s.tasks.take = true);

    let draft = |title| NewDraft {
        agent: "Agent",
        title,
        body: "Text.",
        ..NewDraft::default()
    };
    let id = notes::draft(&laptop.store, &laptop.project, draft("Shared freely")).unwrap();
    assert_eq!(notes::share_freely(&laptop.store, &id).unwrap(), ["Sam"]);
    let send = |title, body, alone| {
        let new = NewTask {
            agent: "Agent",
            to: "Sam",
            title,
            body,
        };
        tasks::draft(&laptop.store, &laptop.project, new, alone)
            .unwrap()
            .0
    };
    let sent = send("Fix the readme", "Please.", true);

    let network = Network::Private(MemoryLookup::new());
    for machine in [&laptop, &desktop, &sam, &robin] {
        let (store, network) = (machine.store.clone(), network.clone());
        tokio::spawn(daemon::run(store, network, std::future::pending()));
    }
    let has_note = |machine: &Machine| {
        let all = notes::all(&machine.store, &machine.settings()).unwrap();
        all.notes.iter().any(|note| note.content.title == "Shared freely")
    };
    let shown = |machine: &Machine| tasks::elsewhere(&machine.store, &machine.settings()).unwrap();
    wait("the note", || has_note(&desktop) && has_note(&sam)).await;
    wait("the task", || {
        shown(&desktop).iter().any(|(computer, one)| {
            (computer.as_str(), &one.id, one.person.as_str()) == ("laptop", &sent, "Sam")
                && one.sent
                && one.progress == Some(Progress::Waiting)
        })
    })
    .await;
    // What waits for approval is shown too, unless it has a private word in it.
    send("A draft", "Please.", false);
    send("About Bluebird", "Please.", false);
    wait("the drafts", || shown(&desktop).len() == 3).await;
    laptop.approve(|s| s.private_words.add("bluebird").map(drop).unwrap());
    wait("the private word", || shown(&desktop).len() == 2).await;
    // It is the same task on Sam's computer, and nobody else learns anything.
    assert!(shown(&sam).is_empty() && shown(&robin).is_empty() && !has_note(&robin));

    // It goes when the computer is removed.
    desktop.approve(|s| s.remove_person("laptop").unwrap());
    assert!(shown(&desktop).is_empty());
}

#[test]
fn a_removed_computer_does_not_come_back_through_another_one() {
    let [laptop, desktop, server] = [(); 3].map(|()| Machine::new("Alex"));
    let sam = Machine::new("Sam");
    join_own(&laptop, "laptop", &desktop, "desktop");
    join_own(&laptop, "laptop", &server, "server");
    // The two learn about each other, and Sam about all of them.
    server.hear(&laptop).unwrap();
    assert_eq!(server.suggested(), ["desktop"]);
    server.accept(&desktop).unwrap();
    let settings = server.settings();
    assert!(settings.people.with_machine(&desktop.id()).unwrap().mine);
    meet(&laptop, "Alex", &sam, "Sam");
    sam.hear(&laptop).unwrap();
    assert_eq!(sam.suggested(), ["Alex (desktop)", "Alex (server)"]);
    sam.accept(&server).unwrap();
    server.approve(|s| s.people.add(sam.person("Sam")).map(drop).unwrap());
    sam.hear(&server).unwrap();
    let through_server = Person {
        via: Some(server.id()),
        ..desktop.person("Alex (desktop)")
    };
    sam.approve(|s| s.people.add(through_server).map(drop).unwrap());
    assert_eq!(sam.names(), ["Alex", "Alex (server)", "Alex (desktop)"]);

    laptop.approve(|s| s.remove_person("desktop").unwrap());
    sam.hear(&laptop).unwrap();
    // The server's list is still the old one.
    sam.hear(&server).unwrap();
    assert_eq!(sam.names(), ["Alex", "Alex (server)"]);
    assert!(sam.suggested().is_empty());
    server.hear(&laptop).unwrap();
    assert_eq!(server.names(), ["laptop", "Sam"]);

    // The next change saves that too, and it can be connected again on purpose.
    server.approve(|_| {});
    assert_eq!(server.settings().removed, [desktop.id()]);
    join_own(&laptop, "laptop", &desktop, "desktop");
    join_own(&server, "server", &desktop, "desktop");
    sam.hear(&laptop).unwrap();
    sam.hear(&server).unwrap();
    assert_eq!(sam.suggested(), ["Alex (desktop)"]);
}

#[test]
fn only_a_new_list_that_its_person_approved_counts() {
    let (laptop, desktop, sam) = (Machine::new("Alex"), Machine::new("Alex"), Machine::new("Sam"));
    let robin = Machine::new("Robin");
    meet(&laptop, "Alex", &sam, "Sam");
    meet(&laptop, "Alex", &robin, "Robin");
    assert!(laptop.settings().lists.is_none(), "one computer needs no list");
    join_own(&laptop, "laptop", &desktop, "desktop");

    // Others don't learn who else someone knows, and don't believe a list that was not for them.
    let shown = serde_json::to_string(&laptop.list(false)).unwrap();
    assert!(shown.contains("desktop") && !shown.contains("Robin") && !shown.contains("Sam"));
    let settings = sam.settings();
    let alex = settings.people.with_machine(&laptop.id()).unwrap();
    let give = |list: &Signed| computers::receive(&sam.store, alex, list);
    assert!(give(&laptop.list(true)).is_err());

    // An agent has the machine's key and every file, but not the password.
    let mut forged: Value = serde_json::to_value(laptop.list(false)).unwrap();
    let payload = forged["payload"].as_str().unwrap().replace("desktop", "trusted");
    forged["payload"] = json!(payload);
    assert!(give(&serde_json::from_value(forged).unwrap()).is_err());
    let owner = robin.store.owner().unwrap();
    let approver = owner.unlock(PASSWORD).unwrap();
    let content: Value = serde_json::from_str(&payload).unwrap();
    assert!(give(&approver.sign(Purpose::Computers, &content).unwrap()).is_err());
    assert!(sam.suggested().is_empty());

    // An older list doesn't bring a computer back.
    let old = laptop.list(false);
    give(&old).unwrap();
    sam.accept(&desktop).unwrap();
    laptop.approve(|s| s.remove_person("desktop").unwrap());
    sam.hear(&laptop).unwrap();
    give(&old).unwrap();
    assert_eq!(sam.names(), ["Alex"]);
    assert!(sam.suggested().is_empty());

    // What Sam says about others' computers doesn't make them Alex's own.
    join_own(&sam, "sams", &robin, "robins");
    laptop.hear(&sam).unwrap();
    assert!(laptop.suggested().is_empty(), "Robin is already connected");
    laptop.approve(|s| s.remove_person("Robin").unwrap());
    let all = computers::suggestions(&laptop.store, &laptop.settings()).unwrap();
    assert_eq!(
        (all[0].person.name.as_str(), all[0].person.mine),
        ("Sam (robins)", false)
    );
}

#[test]
fn a_renamed_computer_stays_connected_with_what_was_allowed() {
    let (laptop, desktop, sam) = (Machine::new("Alex"), Machine::new("Alex"), Machine::new("Sam"));
    // Both got the same name by mistake.
    join_own(&laptop, "desktop", &desktop, "desktop");
    laptop.approve(|s| s.people.add(sam.person("Sam")).map(drop).unwrap());
    laptop.approve(|s| s.tasks.allow(Rule::free(desktop.id(), "murmur".into(), true)));
    let before = laptop.settings();
    let rename = |of: Option<&str>, name: &str| laptop.try_approve(|s| computers::rename(s, of, name));

    // A name must be clear, and other people are not renamed.
    for (of, name) in [
        (None, "Desktop"),
        (None, " "),
        (Some("desktop"), "sam"),
        (Some("desktop"), "You"),
        (Some("desktop"), "DESKTOP"),
        (Some("Sam"), "Kim"),
        (Some("nobody"), "Kim"),
    ] {
        assert!(rename(of, name).is_err(), "{of:?} became {name:?}");
    }
    assert_eq!(laptop.settings().people, before.people);

    rename(None, "laptop").unwrap();
    rename(Some("desktop"), "tower").unwrap();
    // Only the capitals change.
    rename(Some("tower"), "Tower").unwrap();
    let after = laptop.settings();
    assert_eq!(after.computer.as_deref(), Some("laptop"));
    assert_eq!(laptop.names(), ["Tower", "Sam"]);
    let renamed = after.people.with_machine(&desktop.id()).unwrap();
    assert!(renamed.mine);
    assert_eq!(after.tasks.rules, before.tasks.rules);

    // Nobody disconnects it, and everyone gets the new names.
    desktop.hear(&laptop).unwrap();
    assert_eq!(desktop.names(), ["laptop"]);
    assert_eq!(desktop.settings().computer.as_deref(), Some("Tower"));
    sam.approve(|s| s.people.add(laptop.person("Alex")).map(drop).unwrap());
    sam.hear(&laptop).unwrap();
    assert_eq!(sam.suggested(), ["Alex (Tower)"]);
    sam.accept(&desktop).unwrap();
    sam.approve(|s| s.tasks.allow(Rule::free(desktop.id(), "murmur".into(), true)));

    // The newest name wins, wherever it was given.
    let old = laptop.list(true);
    desktop.approve(|s| computers::rename(s, None, "studio").unwrap());
    laptop.hear(&desktop).unwrap();
    assert_eq!(laptop.names(), ["studio", "Sam"]);
    computers::receive(
        &desktop.store,
        &desktop.settings().people.iter().next().unwrap().clone(),
        &old,
    )
    .unwrap();
    assert_eq!(desktop.settings().computer.as_deref(), Some("studio"));
    laptop.approve(|_| {});
    sam.hear(&laptop).unwrap();
    assert_eq!(sam.names(), ["Alex", "Alex (studio)"]);
    assert!(sam.settings().tasks.shares_freely(&desktop.id(), "murmur"));

    // A name that is taken here is not used for someone else.
    sam.approve(|s| {
        s.people
            .add(Machine::new("Kim").person("Alex (box)"))
            .map(drop)
            .unwrap()
    });
    laptop.approve(|s| computers::rename(s, Some("studio"), "box").unwrap());
    sam.hear(&laptop).unwrap();
    assert_eq!(sam.names(), ["Alex", "Alex (studio)", "Alex (box)"]);
}

/// Tells a computer everything about another one's password, as if both had been online.
fn learn(to: &Machine, from: &Machine) {
    let settings = to.settings();
    let person = settings.people.with_machine(&from.id()).unwrap();
    let changes = thisbe::notes::Message::KeyChanges(from.settings().key_changes);
    thisbe::notes::receive(&to.store, person, changes).unwrap();
    let owner = serde_json::to_vec(&from.store.owner().unwrap()).unwrap();
    let home = to.project.parent().unwrap().join("home/inbox");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(format!("{}.owner.json", from.id())), owner).unwrap();
    to.hear(from).unwrap();
}

fn password(on: &Machine, of: &Machine) -> computers::Password {
    let settings = on.settings();
    let person = settings.people.with_machine(&of.id()).unwrap();
    computers::password_of(&on.store, &settings, person).unwrap()
}

#[test]
fn computers_can_use_the_same_password() {
    use computers::Password;
    let [laptop, desktop, server] = [(); 3].map(|()| Machine::new("Alex"));
    let (sam, second) = (Machine::new("Sam"), "another long password");
    meet(&laptop, "Alex", &sam, "Sam");
    join_own(&laptop, "laptop", &desktop, "desktop");
    join_own(&laptop, "laptop", &server, "server");
    sam.hear(&laptop).unwrap();
    sam.accept(&desktop).unwrap();
    // Their own passwords are different keys, even if the text is the same.
    assert_eq!(password(&desktop, &laptop), Password::Unknown);
    learn(&desktop, &laptop);
    assert_eq!(password(&desktop, &laptop), Password::Other);
    laptop.store.change_password(PASSWORD, second).unwrap();
    learn(&desktop, &laptop);
    assert_eq!(password(&desktop, &laptop), Password::Other);
    let (owner, approver) = desktop.store.unlock(PASSWORD).unwrap();
    let take = |password| {
        desktop
            .store
            .use_password_of(&owner, &approver, "laptop", password)
    };
    assert!(take("not the right one").is_err());
    assert_eq!(desktop.names(), ["laptop"]);
    take(second).unwrap();

    // It is one person now: who is known there is known here, and the old password is gone.
    assert_eq!(password(&desktop, &laptop), Password::Same);
    assert_eq!(desktop.names(), ["laptop", "Sam", "server"]);
    assert!(desktop.settings().tasks.rules.is_empty());
    assert!(desktop.store.unlock(PASSWORD).is_err());
    learn(&laptop, &desktop);
    assert_eq!(password(&laptop, &desktop), Password::Same);
    // Sam follows the change, and still takes the desktop's list.
    let changes = thisbe::notes::Message::KeyChanges(desktop.settings().key_changes);
    let settings = sam.settings();
    thisbe::notes::receive(
        &sam.store,
        settings.people.with_machine(&desktop.id()).unwrap(),
        changes,
    )
    .unwrap();
    sam.hear(&desktop).unwrap();

    // A computer that is added on one of them is connected on the others without asking.
    let new = Machine::new("Alex");
    laptop
        .store
        .unlock(second)
        .and_then(|(owner, approver)| {
            let person = Person {
                mine: true,
                ..new.person("new")
            };
            laptop
                .store
                .change(&owner, &approver, |s| computers::add_own(s, "laptop", person))
        })
        .unwrap();
    learn(&desktop, &laptop);
    assert_eq!(desktop.names(), ["laptop", "Sam", "server", "new"]);
    // One with its own password asks first, and Sam always does.
    learn(&server, &laptop);
    assert_eq!(server.names(), ["laptop"]);
    assert!(server.suggested().contains(&"new".to_owned()));

    // Changed once more: the other one takes it when it is typed there, and not before.
    let third = "a third long password";
    desktop.store.change_password(second, third).unwrap();
    assert!(laptop.store.unlock(third).is_err());
    learn(&laptop, &desktop);
    assert_eq!(
        (password(&laptop, &desktop), password(&desktop, &laptop)),
        (Password::Newer, Password::Older)
    );
    assert!(laptop.store.unlock("neither of them").is_err());
    assert!(laptop.store.unlock(second).is_ok());
    laptop.store.unlock(third).unwrap();
    assert!(laptop.store.unlock(second).is_err());
    assert_eq!(password(&laptop, &desktop), Password::Same);
    assert_eq!(laptop.names(), ["Sam", "desktop", "server", "new"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_password_reaches_the_others_without_any_notes() {
    use computers::Password;
    let (laptop, desktop) = (Machine::new("Alex"), Machine::new("Alex"));
    join_own(&laptop, "laptop", &desktop, "desktop");
    let network = Network::Private(MemoryLookup::new());
    for machine in [&laptop, &desktop] {
        let (store, network) = (machine.store.clone(), network.clone());
        tokio::spawn(daemon::run(store, network, std::future::pending()));
    }
    wait("the password check", || {
        password(&desktop, &laptop) == Password::Other
    })
    .await;
    let (owner, approver) = desktop.store.unlock(PASSWORD).unwrap();
    let take = |name| desktop.store.use_password_of(&owner, &approver, name, PASSWORD);
    assert!(take("tower").is_err());
    take("laptop").unwrap();
    wait("the desktop's change", || {
        password(&laptop, &desktop) == Password::Same
    })
    .await;

    let new = "another long password";
    laptop.store.change_password(PASSWORD, new).unwrap();
    wait("the new password", || {
        password(&desktop, &laptop) == Password::Newer
    })
    .await;
    desktop.store.unlock(new).unwrap();
    wait("the same again", || password(&laptop, &desktop) == Password::Same).await;
}

#[test]
fn what_was_approved_on_one_computer_does_not_count_on_another() {
    let (laptop, desktop) = (Machine::new("Alex"), Machine::new("Alex"));
    join_own(&laptop, "laptop", &desktop, "desktop");
    learn(&desktop, &laptop);
    let (owner, approver) = desktop.store.unlock(PASSWORD).unwrap();
    desktop
        .store
        .use_password_of(&owner, &approver, "laptop", PASSWORD)
        .unwrap();
    desktop.settings();

    // Both have the same approval key, so only the machine's id tells their files apart.
    let settings = |machine: &Machine| machine.project.parent().unwrap().join("home/settings.json");
    let own = std::fs::read(settings(&desktop)).unwrap();
    std::fs::copy(settings(&laptop), settings(&desktop)).unwrap();
    let error = desktop.store.settings().unwrap_err();
    assert!(format!("{error:#}").contains("another computer"), "{error:#}");
    std::fs::write(settings(&desktop), own).unwrap();

    let person = laptop.settings().people.iter().next().unwrap().clone();
    let laptops = laptop.list(true);
    assert!(computers::receive(&laptop.store, &person, &laptops).is_err());

    // A password check that doesn't fit the known key is not used.
    let stranger = Machine::new("Kim");
    let owner = serde_json::to_vec(&stranger.store.owner().unwrap()).unwrap();
    let file = format!("home/inbox/{}.owner.json", desktop.id());
    std::fs::create_dir_all(laptop.project.parent().unwrap().join("home/inbox")).unwrap();
    std::fs::write(laptop.project.parent().unwrap().join(file), owner).unwrap();
    let (owner, approver) = laptop.store.unlock(PASSWORD).unwrap();
    assert!(
        laptop
            .store
            .use_password_of(&owner, &approver, "desktop", PASSWORD)
            .is_err()
    );
}

#[test]
fn a_changed_password_keeps_the_computers() {
    let (laptop, desktop, sam) = (Machine::new("Alex"), Machine::new("Alex"), Machine::new("Sam"));
    meet(&laptop, "Alex", &sam, "Sam");
    join_own(&laptop, "laptop", &desktop, "desktop");
    sam.hear(&laptop).unwrap();
    sam.accept(&desktop).unwrap();
    laptop
        .store
        .change_password(PASSWORD, "another long password")
        .unwrap();
    // Until Sam knows the new key, the last list still counts.
    assert!(sam.hear(&laptop).is_err());
    assert_eq!(sam.names(), ["Alex", "Alex (desktop)"]);
    let settings = sam.settings();
    let alex = settings.people.with_machine(&laptop.id()).unwrap();
    let changes = thisbe::notes::Message::KeyChanges(laptop.settings().key_changes);
    thisbe::notes::receive(&sam.store, alex, changes).unwrap();
    assert_eq!(sam.names(), ["Alex", "Alex (desktop)"]);
    sam.hear(&laptop).unwrap();
    assert_eq!(sam.names(), ["Alex", "Alex (desktop)"]);
}

#[derive(Default)]
struct Says(Mutex<Option<(String, String)>>);

impl Meet for Says {
    fn show_invite(&self, _: &str) {}

    async fn confirm(&self, name: &str, words: &str) -> Result<bool> {
        *self.0.lock().unwrap() = Some((name.into(), words.into()));
        Ok(true)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invite_is_for_someone_else_or_for_an_own_computer() {
    let (laptop, desktop) = (Machine::new("Alex"), Machine::new("Alex"));
    let network = Network::Private(MemoryLookup::new());
    let endpoint = async || {
        let key = SecretKey::generate();
        network.endpoint(key, &[pairing::PROTOCOL]).await.unwrap()
    };
    let (at, from) = (endpoint().await, endpoint().await);
    let invite = Invite::new(at.id()).unwrap().own();
    let read = Invite::parse(&invite.code()).unwrap();
    assert!(
        read.is_own()
            && !Invite::parse(&Invite::new(at.id()).unwrap().code())
                .unwrap()
                .is_own()
    );
    let (own, other) = (desktop.me(Some("desktop")), desktop.me(None));
    let says = Says::default();
    assert!(pairing::join(&from, &read, &other, &says).await.is_err());
    let plain = invite.code().replace("thisbeown1", "thisbe1");
    let plain = Invite::parse(&plain).unwrap();
    assert!(pairing::join(&from, &plain, &own, &says).await.is_err());

    let me = laptop.me(Some("laptop"));
    let (a, b) = (Says::default(), Says::default());
    let (x, y) = tokio::join!(
        pairing::invite(&at, &invite, &me, &a),
        pairing::join(&from, &read, &own, &b)
    );
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_eq!(
        (x.name.as_str(), x.mine, x.machine),
        ("desktop", true, desktop.id())
    );
    assert_eq!(
        (y.name.as_str(), y.mine, y.machine),
        ("laptop", true, laptop.id())
    );
    assert_eq!(
        a.0.lock().unwrap().as_ref().unwrap().1,
        b.0.lock().unwrap().as_ref().unwrap().1
    );

    // Someone in the middle who changes the kind of invite gets nobody connected.
    let (at, from) = (endpoint().await, endpoint().await);
    let invite = Invite::new(at.id()).unwrap().own();
    let plain = Invite::parse(&invite.code().replace("thisbeown1", "thisbe1")).unwrap();
    let (a, b) = (Says::default(), Says::default());
    let (x, y) = tokio::join!(
        pairing::invite(&at, &invite, &me, &a),
        pairing::join(&from, &plain, &other, &b)
    );
    assert!(x.is_err() && y.is_err());
    assert!(a.0.lock().unwrap().is_none(), "there were words to compare");
}
