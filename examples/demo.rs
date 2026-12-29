//! Fills an empty folder with made-up people, to try the web page and the commands without a real setup:
//!
//! ```sh
//! cargo run --example demo -- /tmp/thisbe-demo
//! THISBE_HOME=/tmp/thisbe-demo/home cargo run -- run
//! THISBE_HOME=/tmp/thisbe-demo/home cargo run -- web --port 8480
//! ```

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use iroh::SecretKey;
use serde_json::json;
use thisbe::approval::{Approver, Owner, Purpose};
use thisbe::links::Listing;
use thisbe::models::{Offer, State};
use thisbe::notes::{self, Content, Message, NewDraft, Note};
use thisbe::projects::Sees;
use thisbe::sessions::{self, Agent};
use thisbe::settings::Person;
use thisbe::store::{Store, now};
use thisbe::{computers, inbox, version};

const PASSWORD: &str = "demo password";

fn main() -> Result<()> {
    let folder = PathBuf::from(std::env::args().nth(1).context("give the path of a new folder")?);
    ensure!(!folder.exists(), "{} already exists", folder.display());
    let project = std::path::absolute(folder.join("garden-planner"))?;
    std::fs::create_dir_all(project.join("src"))?;
    let made = Command::new("git")
        .args(["init", "-q", "-b", "seed-catalogue"])
        .arg(&project)
        .status()?;
    ensure!(made.success(), "git could not create the project");

    let store = Store::new(folder.join("home"));
    store.set_up("Alex", PASSWORD)?;
    let owner = store.owner()?;
    let approver = owner.unlock(PASSWORD)?;
    let mut settings = store.settings()?;
    settings.projects.add("garden-planner", &project)?.others = Sees::Everything;
    settings.private_words.add("Greenhouse Ltd")?;
    let (sam, sam_approver) = person("Sam")?;
    let (robin, robin_approver) = person("Robin")?;
    settings.people.add(sam.clone())?;
    settings.people.add(robin.clone())?;
    let (office, _) = person("office")?;
    let office = Person { mine: true, ..office };
    computers::add_own(&mut settings, "laptop", office)?;
    store.save(&owner, &approver, &settings)?;

    let session = |agent: &str, branch: &str, activity: &str, summary: &str, files: &[&str], minutes: u64| {
        json!([{"session": sessions::label(agent), "agent": agent, "project": "garden-planner", "branch": branch,
            "activity": activity, "summary": summary, "files": files, "more_files": 0,
            "updated_at": now() - minutes * 60}])
    };
    let summary = "Correct watering times after the clocks change";
    let files = ["src/schedule.rs", "tests/schedule.rs"];
    let status = session("Claude Code", "fix/watering-times", "working", summary, &files, 0);
    let offer = |model: &str, state| Offer {
        project: "garden-planner".into(),
        model: model.into(),
        state,
    };
    let offers = vec![
        offer("gaming-pc/qwen3:8b", State::Ready),
        offer("laptop/phi4-mini", State::Unavailable),
    ];
    inbox::save(
        &store,
        &sam.machine,
        Some(version::this().clone()),
        serde_json::from_value(status)?,
        offers,
    )?;
    // Sam calls the shared project something else, and has one that isn't here.
    let listing = |id: char, name: &str| Listing {
        id: id.to_string().repeat(32),
        name: name.into(),
        was: Vec::new(),
    };
    let listed = vec![listing('a', "Garden Planner"), listing('b', "recipes")];
    inbox::save_projects(&store, &sam.machine, listed)?;
    let status = session(
        "Antigravity",
        "main",
        "waiting",
        "Update the planting guide",
        &["docs/planting.md"],
        12,
    );
    inbox::save(
        &store,
        &robin.machine,
        Some(version::this().clone()),
        serde_json::from_value(status)?,
        Vec::new(),
    )?;
    // Sam has a second computer, which can be connected with one approval.
    let (second, _) = person("workshop")?;
    let list = json!({"made": now(), "for_own": false, "removed": [], "computers": [
        {"name": "workshop", "machine": second.machine, "approval_key": second.approval_key, "mine": true}]});
    let list = sam_approver.sign(Purpose::Computers, &list)?;
    computers::receive(&store, &sam, &list)?;
    let input = json!({"hook_event_name": "UserPromptSubmit", "session_id": "demo", "cwd": project});
    sessions::hook(&store, Agent::ClaudeCode, &input.to_string())?;
    sessions::set_summary(
        &store,
        None,
        "Claude Code",
        &project,
        "Add a seed catalogue import",
    )?;

    let question = note(
        "Which seed supplier format do we support first?",
        "The two suppliers export different columns:\n\n- One uses a row per packet.\n- The other uses a row \
         per variety, with packet sizes in one cell.\n\nI would start with a row per packet, because the \
         importer already groups them.",
        None,
        95,
    )?;
    let decision = note(
        "Watering times are stored in UTC",
        "Local times broke when the clocks changed. The schedule now stores UTC and converts when it is shown. \
         Please don't add new local times to the database.",
        None,
        40,
    )?;
    receive(&store, &robin, &robin_approver, &question)?;
    receive(&store, &sam, &sam_approver, &decision)?;
    let new = NewDraft {
        agent: "Claude Code",
        title: "Start with a row per packet",
        body: "Agreed. The importer reads a row per packet first. Packet sizes in one cell can come later as a \
               separate step.",
        reply_to: Some(&question.id),
        replaces: None,
        ..NewDraft::default()
    };
    notes::draft(&store, &project, new)?;
    println!("Ready. The approval password is {PASSWORD:?}.");
    Ok(())
}

fn person(name: &str) -> Result<(Person, Approver)> {
    let (owner, approver) = Owner::create(PASSWORD)?;
    let machine = SecretKey::generate().public();
    Ok((
        Person::new(name.into(), machine, owner.public_key().into()),
        approver,
    ))
}

fn note(title: &str, body: &str, reply_to: Option<String>, minutes: u64) -> Result<Note> {
    let content = Content {
        project: "garden-planner".into(),
        title: title.into(),
        body: body.into(),
        reply_to,
        topic: None,
        closes: Vec::new(),
        close_versions: Vec::new(),
    };
    let id = format!("{}{}", sessions::label(title), sessions::label(body));
    Ok(Note {
        id,
        version: 1,
        written_at: now() - minutes * 60,
        content: Some(content),
    })
}

fn receive(store: &Store, person: &Person, approver: &Approver, note: &Note) -> Result<()> {
    notes::receive(store, person, Message::Note(approver.sign(Purpose::Note, note)?))
}
