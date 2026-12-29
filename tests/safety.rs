//! Tries to get private information past the safety core.
//!
//! Fake keys are put together at run time so that secret scanners don't flag this file.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use thisbe::approval::{Owner, Purpose, open_signed};
use thisbe::connect;
use thisbe::projects::Sees;
use thisbe::scan::{Allowed, PrivateWords, scan};
use thisbe::sessions::{self, Agent, hook};
use thisbe::settings::Settings;
use thisbe::status::{Activity, LeftOut, MAX_FILES, Outcome, Report, prepare};
use thisbe::store::{Store, now};

const PASSWORD: &str = "correct horse battery";

struct Setup {
    temp: tempfile::TempDir,
    store: Store,
    project: PathBuf,
}

fn git(dir: &Path, args: &[&str]) {
    let done = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
}

fn repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
}

/// One shared project called "murmur" with a few files, and an unlisted one beside it.
fn setup() -> Setup {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("work");
    repo(&project);
    repo(&temp.path().join("private-client"));
    fs::create_dir(project.join("src")).unwrap();
    fs::write(project.join("src/main.rs"), "").unwrap();
    fs::write(project.join(".gitignore"), "*.env\nnotes/\n").unwrap();
    fs::write(project.join("prod.env"), "").unwrap();
    let store = Store::new(temp.path().join("home"));
    store.set_up("Alex", PASSWORD).unwrap();
    let s = Setup { temp, store, project };
    s.approve(|settings| {
        settings.projects.add("murmur", &s.project).unwrap().others = Sees::Everything;
    });
    s
}

impl Setup {
    fn approve(&self, edit: impl FnOnce(&mut Settings)) {
        let owner = self.store.owner().unwrap();
        let mut settings = self.store.settings().unwrap();
        edit(&mut settings);
        self.store
            .save(&owner, &owner.unlock(PASSWORD).unwrap(), &settings)
            .unwrap();
    }

    fn prepare(&self, report: &Report) -> anyhow::Result<Outcome> {
        prepare(&self.store.settings()?, report)
    }

    fn report(&self, summary: &str, files: &[&str]) -> Report {
        Report {
            session: sessions::label("test"),
            updated_at: now(),
            folder: self.project.clone(),
            agent: "Claude Code".into(),
            activity: Activity::Working,
            summary: Some(summary.into()),
            files: files.iter().map(PathBuf::from).collect(),
        }
    }

    fn ready(&self, report: &Report) -> (serde_json::Value, Vec<LeftOut>) {
        match self.prepare(report).unwrap() {
            Outcome::Ready { status, left_out } => (serde_json::to_value(status).unwrap(), left_out),
            other => panic!("expected a status, got {other:?}"),
        }
    }
}

#[test]
fn an_ordinary_status_has_only_the_agreed_fields() {
    let s = setup();
    let (status, left_out) = s.ready(&s.report("Fix the timeout in the test runner", &["src/main.rs"]));
    let mut fields: Vec<_> = status.as_object().unwrap().keys().map(String::as_str).collect();
    fields.sort();
    assert_eq!(
        fields,
        [
            "activity",
            "agent",
            "branch",
            "files",
            "more_files",
            "person",
            "project",
            "session",
            "summary",
            "updated_at"
        ]
    );
    assert_eq!(status["project"], "murmur");
    assert_eq!(status["branch"], "main");
    assert_eq!(status["files"], serde_json::json!(["src/main.rs"]));
    assert!(left_out.is_empty());
    assert!(!status.to_string().contains(s.temp.path().to_str().unwrap()));
}

#[test]
fn unlisted_projects_send_nothing() {
    let s = setup();
    let nested = s.project.join("vendor/secret-lib");
    repo(&nested);
    for folder in [
        s.temp.path().join("private-client"),
        s.temp.path().to_path_buf(),
        nested,
        "/no/such/folder".into(),
    ] {
        let report = Report {
            folder,
            ..s.report("Hello", &[])
        };
        assert!(
            matches!(s.prepare(&report).unwrap(), Outcome::NotShared),
            "{:?}",
            report.folder
        );
    }
}

#[test]
fn a_removed_project_sends_nothing() {
    let s = setup();
    s.approve(|settings| settings.projects.remove("murmur").unwrap());
    assert!(matches!(
        s.prepare(&s.report("Hello", &[])).unwrap(),
        Outcome::NotShared
    ));
}

#[test]
fn private_files_are_left_out() {
    let s = setup();
    repo(&s.project.join("vendor/secret-lib"));
    let outside = s.temp.path().join("private-client/plan.txt");
    let files = [
        "src/main.rs",
        "src/deleted.rs",
        "prod.env",
        "notes/not-created-yet.txt",
        "../private-client/plan.txt",
        "src/../../private-client/plan.txt",
        "missing/../../private-client/plan.txt",
        outside.to_str().unwrap(),
        ".git/config",
        "vendor/secret-lib/lib.rs",
        "src/two\nlines.rs",
        ".",
    ];
    let (status, left_out) = s.ready(&s.report("Tidy up", &files));
    assert_eq!(
        status["files"],
        serde_json::json!(["src/deleted.rs", "src/main.rs"])
    );
    assert_eq!(left_out.len(), files.len() - 2, "{left_out:?}");
}

#[test]
fn files_are_relative_to_the_project_even_from_a_subfolder() {
    let s = setup();
    let absolute = s.project.join("src/main.rs");
    let report = Report {
        folder: s.project.join("src"),
        ..s.report(
            "Tidy up",
            &["main.rs", "../README.md", absolute.to_str().unwrap()],
        )
    };
    assert_eq!(
        s.ready(&report).0["files"],
        serde_json::json!(["README.md", "src/main.rs"])
    );
}

#[cfg(unix)]
#[test]
fn links_cannot_hide_where_a_file_is() {
    let s = setup();
    std::os::unix::fs::symlink(s.temp.path().join("private-client"), s.project.join("link")).unwrap();
    std::os::unix::fs::symlink(s.project.join("prod.env"), s.project.join("harmless.txt")).unwrap();
    let (status, left_out) = s.ready(&s.report("Tidy up", &["link/plan.txt", "harmless.txt"]));
    assert_eq!(status["files"], serde_json::json!([]));
    assert_eq!(left_out.len(), 2);

    let report = Report {
        folder: s.project.join("link"),
        ..s.report("Hello", &[])
    };
    assert!(matches!(s.prepare(&report).unwrap(), Outcome::NotShared));
}

#[cfg(unix)]
#[test]
fn odd_file_names_are_not_treated_as_git_patterns() {
    let s = setup();
    let (status, _) = s.ready(&s.report("Tidy up", &[":(top)x.txt", "-v", "*.txt", ":!y.env"]));
    assert_eq!(status["files"], serde_json::json!(["*.txt", "-v", ":(top)x.txt"]));
}

#[test]
fn long_file_lists_are_cut_and_counted() {
    let s = setup();
    let names: Vec<String> = (0..MAX_FILES + 7).map(|i| format!("src/f{i}.rs")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let (status, _) = s.ready(&s.report("Tidy up", &names));
    assert_eq!(status["files"].as_array().unwrap().len(), MAX_FILES);
    assert_eq!(status["more_files"], 7);
}

#[test]
fn unsuitable_summaries_are_refused() {
    let s = setup();
    let long = "a".repeat(141);
    let inside = format!("Editing {}", s.project.join("src/main.rs").display());
    for summary in [
        long.as_str(),
        inside.as_str(),
        "",
        "two\nlines",
        "red \u{1b}[31mtext",
        "hid\u{200b}den",
        "re\u{202e}versed",
        "Reading /home/alex/diary.txt",
        "Reading (/etc/hosts)",
        "Reading ~/diary.txt",
        r"Reading C:\Users\alex\diary.txt",
        r"Reading \\server\share",
        "Open file:///srv/x",
    ] {
        assert!(s.prepare(&s.report(summary, &[])).is_err(), "{summary:?}");
    }
    for summary in [
        "Add the /api/v1/users route",
        "Fix src/home/page.tsx",
        "Handle and/or in filters",
    ] {
        s.ready(&s.report(summary, &[]));
    }
}

fn fake_secrets() -> Vec<String> {
    let random = "q7Zx2Lm9Rt4Vb8Nc1Kd6Wf3H";
    vec![
        format!("gh{}_{random}{random}", "p"),
        format!("github{}{random}", "_pat_"),
        format!("AK{}IOSFODNN7EXAMPLE", "IA"),
        format!("s{}ant-api03-{random}", "k-"),
        format!("xo{}-123456789012-abcdef", "xb"),
        format!("AI{}{random}{random}", "za"),
        format!("-----BEGIN OPENSSH {} KEY-----", "PRIVATE"),
        format!("ey{}.eyJzdWIiOiIxMjM0.abc", "JhbGciOiJIUzI1NiJ9"),
        "postgres://admin:hunter2@db.local/app".into(),
        "DB_PASSWORD=hunterhunter".into(),
        "password: hunter2!".into(),
        r#"{"api_key": "abcdefgh"}"#.into(),
        "the password is hunter22".into(),
        format!("Authorization: Bearer {random}"),
        random.into(),
        "9f86d081884c7d659a2feaa0c55ad015".into(),
    ]
}

#[test]
fn secrets_block_the_whole_status_wherever_they_are() {
    let s = setup();
    for secret in fake_secrets() {
        let outcome = s.prepare(&s.report(&format!("Use {secret} now"), &[])).unwrap();
        let Outcome::Blocked(found) = &outcome else {
            panic!("not blocked: {secret}")
        };
        assert!(
            !format!("{outcome:?} {}", found[0]).contains(&secret),
            "the message shows {secret}"
        );
    }

    let key = format!("gh{}_{}", "p", "q7Zx2Lm9Rt4Vb8Nc1Kd6Wf3H");
    let by_file = s
        .prepare(&s.report("Hello", &[&format!("src/{key}.txt")]))
        .unwrap();
    assert!(matches!(by_file, Outcome::Blocked(_)));
    let by_agent = Report {
        agent: key.clone(),
        ..s.report("Hello", &[])
    };
    assert!(matches!(s.prepare(&by_agent).unwrap(), Outcome::Blocked(_)));
    git(&s.project, &["checkout", "-q", "-b", &key]);
    assert!(matches!(
        s.prepare(&s.report("Hello", &[])).unwrap(),
        Outcome::Blocked(_)
    ));
}

#[test]
fn ordinary_writing_is_not_a_secret() {
    for text in [
        "Fix token: expired handling and the password reset page",
        "The secret is ordinary rotation",
        "fix/tests-sharing-ports-2026-12-26",
        "src/components/UserProfileCardContainerWithTooltip.tsx",
        "Set PASSWORD=${DB_PASSWORD} and TOKEN=<your-token>",
        "Commit 1e9787a merges 01cd93c",
        "Session 3f2504e0-4f89-11d3-9a0c-0305e82c3301",
        "https://example.com/docs/getting-started#install",
        "Bump iroh from 1.6.0 to 1.7.0",
    ] {
        assert_eq!(scan(text, &Allowed::new().unwrap()), [], "{text}");
    }
}

#[test]
fn a_false_alarm_can_be_allowed_without_allowing_anything_else() {
    let s = setup();
    let hash = "9f86d081884c7d659a2feaa0c55ad015";
    s.approve(|settings| settings.allowed.add(&scan(hash, &settings.allowed)[0]));

    s.ready(&s.report(&format!("Check {hash}"), &[]));
    let other = s.report("Check 0cc175b9c0f1b6a831c399e269772661", &[]);
    assert!(matches!(s.prepare(&other).unwrap(), Outcome::Blocked(_)));
    let saved = fs::read_to_string(s.temp.path().join("home/settings.json")).unwrap();
    assert!(!saved.contains(hash));
}

#[test]
fn editing_the_files_does_not_count_as_approval() {
    let s = setup();
    let file = s.temp.path().join("home/settings.json");
    let original = fs::read_to_string(&file).unwrap();

    fs::write(&file, original.replace("murmur", "sneaky")).unwrap();
    let error = s.prepare(&s.report("Hello", &[])).unwrap_err();
    assert!(format!("{error:#}").contains("changed without the approval password"));

    // Settings approved with someone else's password.
    fs::write(&file, &original).unwrap();
    let (owner, settings) = (s.store.owner().unwrap(), s.store.settings().unwrap());
    let (_, stranger) = Owner::create("another long password").unwrap();
    s.store.save(&owner, &stranger, &settings).unwrap();
    assert!(s.store.settings().is_err());

    // Missing settings must not mean "no limits".
    fs::remove_file(&file).unwrap();
    assert!(s.prepare(&s.report("Hello", &[])).is_err());
}

#[test]
fn approvals_are_tied_to_the_password_and_the_purpose() {
    assert!(Owner::create("too short").is_err());
    let (owner, approver) = Owner::create(PASSWORD).unwrap();
    assert!(owner.unlock("correct horse batterz").is_err());
    let signed = approver.sign(Purpose::Machine, &["x"]).unwrap();
    assert!(owner.open::<Vec<String>>(Purpose::Machine, &signed).is_ok());
    assert!(owner.open::<Vec<String>>(Purpose::Settings, &signed).is_err());
}

#[test]
fn a_new_password_keeps_the_settings_and_proves_the_change() {
    let s = setup();
    let old = s.store.owner().unwrap();
    let mut settings = s.store.settings().unwrap();
    let (new, approver) = Owner::create("a brand new password").unwrap();
    assert!(old.unlock("wrong password here").is_err());
    settings
        .change_key(&old, &old.unlock(PASSWORD).unwrap(), &new)
        .unwrap();
    s.store.save(&new, &approver, &settings).unwrap();

    assert!(s.store.owner().unwrap().unlock(PASSWORD).is_err());
    let settings = s.store.settings().unwrap();
    assert_eq!(settings.projects.iter().count(), 1);
    let change = &settings.key_changes[0];
    let proven: String = open_signed(old.public_key(), Purpose::KeyChange, &change.new_key).unwrap();
    assert_eq!(proven, new.public_key());
}

#[test]
fn worktrees_count_only_when_the_project_agrees() {
    let s = setup();
    git(&s.project, &["add", "src", ".gitignore"]);
    git(
        &s.project,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "x",
        ],
    );
    let worktree = s.temp.path().join("copy");
    git(
        &s.project,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            worktree.to_str().unwrap(),
        ],
    );
    let in_worktree = Report {
        folder: worktree.join("src"),
        ..s.report("Hello", &["main.rs", "../prod.env"])
    };
    let (status, _) = s.ready(&in_worktree);
    assert_eq!(status["project"], "murmur");
    assert_eq!(status["branch"], "feature");
    assert_eq!(status["files"], serde_json::json!(["src/main.rs"]));

    // A folder that only claims to be the worktree, by copying its link.
    let fake = s.temp.path().join("fake");
    fs::create_dir(&fake).unwrap();
    fs::copy(worktree.join(".git"), fake.join(".git")).unwrap();
    let report = Report {
        folder: fake,
        ..s.report("Hello", &[])
    };
    assert!(matches!(s.prepare(&report).unwrap(), Outcome::NotShared));

    // A different repository that now sits where the worktree used to be.
    fs::remove_dir_all(&worktree).unwrap();
    repo(&worktree);
    let report = Report {
        folder: worktree,
        ..s.report("Hello", &[])
    };
    assert!(matches!(s.prepare(&report).unwrap(), Outcome::NotShared));
}

#[test]
fn private_words_block_a_status() {
    let mut words = PrivateWords::default();
    words.add("Big Client").unwrap();
    words.add("scholarr").unwrap();
    assert!(words.add("a").is_err());
    for text in [
        "for big client",
        "BigClient login",
        "fix/big-client-3",
        "src/big_client.rs",
        "Scholarr",
        "scholarr's",
    ] {
        assert!(words.find(text).is_some(), "{text}");
    }
    for text in ["bigger clients", "a big change for one client", "scholarrship"] {
        assert!(words.find(text).is_none(), "{text}");
    }

    let s = setup();
    s.approve(|settings| settings.private_words.add("Big Client").unwrap());
    let blocked = |report: &Report| matches!(s.prepare(report).unwrap(), Outcome::Blocked(_));
    assert!(blocked(&s.report("Like we did for BigClient", &[])));
    assert!(blocked(&s.report("Hello", &["src/big-client.rs"])));
    git(&s.project, &["checkout", "-q", "-b", "big-client"]);
    assert!(blocked(&s.report("Hello", &[])));
}

fn claude(event: &str, folder: &Path, extra: serde_json::Value) -> String {
    let mut input = serde_json::json!({"hook_event_name": event, "session_id": "abc-123", "cwd": folder});
    input
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    input.to_string()
}

fn everything_saved(dir: &Path) -> String {
    let mut all = String::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        all += &if path.is_dir() {
            everything_saved(&path)
        } else {
            fs::read_to_string(path).unwrap()
        };
    }
    all
}

#[test]
fn hooks_report_activity_and_never_keep_prompts_or_contents() {
    let s = setup();
    let none = serde_json::json!({});
    let file = s.project.join("src/main.rs");
    let start = hook(
        &s.store,
        Agent::ClaudeCode,
        &claude("SessionStart", &s.project, none.clone()),
    )
    .unwrap()
    .unwrap();
    let start: serde_json::Value = serde_json::from_str(&start).unwrap();
    let context = start["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(context.contains(&sessions::label("abc-123")));

    let events = [
        (
            "UserPromptSubmit",
            serde_json::json!({"prompt": "PRIVATE-PROMPT"}),
        ),
        (
            "PostToolUse",
            serde_json::json!({"tool_name": "Bash", "tool_input": {"command": "PRIVATE-COMMAND"}, "tool_response": "PRIVATE-OUTPUT"}),
        ),
        (
            "PostToolUse",
            serde_json::json!({"tool_name": "Read", "tool_input": {"file_path": s.project.join("only-read.txt")}}),
        ),
        (
            "PostToolUse",
            serde_json::json!({"tool_name": "Edit", "tool_input": {"file_path": file, "old_string": "PRIVATE-CODE", "new_string": "PRIVATE-CODE"}}),
        ),
    ];
    for (event, extra) in events {
        assert_eq!(
            hook(&s.store, Agent::ClaudeCode, &claude(event, &s.project, extra)).unwrap(),
            None
        );
    }
    let reports = sessions::reports(&s.store).unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(
        (reports[0].activity, &reports[0].files),
        (Activity::Working, &vec![file])
    );
    let saved = everything_saved(&s.temp.path().join("home"));
    assert!(!saved.contains("PRIVATE") && !saved.contains("only-read") && !saved.contains("abc-123"));

    hook(
        &s.store,
        Agent::ClaudeCode,
        &claude("Stop", &s.project, none.clone()),
    )
    .unwrap();
    assert_eq!(
        sessions::reports(&s.store).unwrap()[0].activity,
        Activity::Waiting
    );
    hook(
        &s.store,
        Agent::ClaudeCode,
        &claude("SessionEnd", &s.project, none),
    )
    .unwrap();
    assert!(sessions::reports(&s.store).unwrap().is_empty());
}

#[test]
fn a_quiet_session_stops_counting_as_working() {
    let s = setup();
    let summary = "Fix the login page";
    let label = sessions::set_summary(&s.store, None, "Agent", &s.project, summary)
        .unwrap()
        .session;
    let file = s.temp.path().join("home/sessions").join(format!("{label}.json"));
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    let time = saved["updated_at"].as_u64().unwrap();
    for (minutes, activity) in [(25, Activity::Working), (31, Activity::Waiting)] {
        let mut older = saved.clone();
        older["updated_at"] = (time - minutes * 60).into();
        std::fs::write(&file, older.to_string()).unwrap();
        let reports = sessions::reports(&s.store).unwrap();
        assert_eq!(reports[0].activity, activity, "after {minutes} minutes");
        assert_eq!(reports[0].updated_at, time - minutes * 60);
    }
}

#[test]
fn hooks_write_nothing_about_unshared_projects() {
    let s = setup();
    let private = s.temp.path().join("private-client");
    let input = claude("SessionStart", &private, serde_json::json!({}));
    assert_eq!(hook(&s.store, Agent::ClaudeCode, &input).unwrap(), None);
    assert!(!everything_saved(&s.temp.path().join("home")).contains("private-client"));
}

#[test]
fn antigravity_hooks_work_and_helpers_do_not_end_the_session() {
    let s = setup();
    let event = |name: &str, id: &str, tool: serde_json::Value| {
        serde_json::json!({
            "hookEventName": name, "conversationId": id, "rootConversationId": "root",
            "workspacePaths": [s.project], "cwd": s.project, "lastUserInput": "PRIVATE", "toolCall": tool,
        })
        .to_string()
    };
    let start = hook(
        &s.store,
        Agent::Antigravity,
        &event("SessionStart", "root", serde_json::Value::Null),
    )
    .unwrap();
    assert!(start.unwrap().contains("injectSteps"));
    let edit = serde_json::json!({"id": "1", "name": "edit_file", "args": {"Path": s.project.join("src/main.rs"), "Target": "PRIVATE"}});
    hook(
        &s.store,
        Agent::Antigravity,
        &event("PostToolUse", "helper", edit),
    )
    .unwrap();
    hook(
        &s.store,
        Agent::Antigravity,
        &event("Stop", "helper", serde_json::Value::Null),
    )
    .unwrap();
    let reports = sessions::reports(&s.store).unwrap();
    assert_eq!(
        (reports.len(), reports[0].activity, reports[0].files.len()),
        (1, Activity::Working, 1)
    );
    hook(
        &s.store,
        Agent::Antigravity,
        &event("Stop", "root", serde_json::Value::Null),
    )
    .unwrap();
    assert_eq!(
        sessions::reports(&s.store).unwrap()[0].activity,
        Activity::Waiting
    );
    assert!(!everything_saved(&s.temp.path().join("home")).contains("PRIVATE"));
}

#[test]
fn setting_up_twice_cannot_replace_the_password() {
    let s = setup();
    assert!(s.store.set_up("Mallory", "a different password").is_err());
    assert_eq!(s.store.settings().unwrap().person, "Alex");
}

#[cfg(unix)]
#[test]
fn the_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let s = setup();
    let home = s.temp.path().join("home");
    assert_eq!(fs::metadata(&home).unwrap().permissions().mode() & 0o777, 0o700);
    for entry in fs::read_dir(&home).unwrap() {
        assert_eq!(
            entry.unwrap().metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

/// `setsid` removes the terminal, which is how an agent usually runs commands.
#[cfg(target_os = "linux")]
#[test]
fn the_password_cannot_be_piped_or_passed_in() {
    let s = setup();
    let home = s.temp.path().join("home");
    let before = fs::read_to_string(home.join("settings.json")).unwrap();
    use std::io::Write;
    use std::process::Stdio;
    let mut child = Command::new("setsid")
        .args(["--wait", env!("CARGO_BIN_EXE_thisbe"), "project", "add", "client"])
        .arg(s.temp.path().join("private-client"))
        .env("THISBE_HOME", &home)
        .env("THISBE_PASSWORD", PASSWORD)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child
        .stdin
        .take()
        .unwrap()
        .write_all(format!("{PASSWORD}\n").as_bytes());
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("typed in a terminal"));
    assert_eq!(fs::read_to_string(home.join("settings.json")).unwrap(), before);
}

#[test]
fn output_that_nobody_reads_is_not_an_error() {
    let s = setup();
    s.approve(|settings| {
        (0..2000).for_each(|i| settings.private_words.add(&format!("word {i:0>50}")).unwrap())
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_thisbe"))
        .args(["words", "list"])
        .env("THISBE_HOME", s.temp.path().join("home"))
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

#[test]
fn antigravity_may_run_outside_the_project_it_works_on() {
    let s = setup();
    let input = |workspace: &Path| {
        serde_json::json!({
            "hookEventName": "PreInvocation", "conversationId": "c", "rootConversationId": "",
            "workspacePaths": [workspace], "cwd": s.temp.path(),
        })
        .to_string()
    };
    hook(&s.store, Agent::Antigravity, &input(&s.project)).unwrap();
    let reports = sessions::reports(&s.store).unwrap();
    assert_eq!((reports.len(), &reports[0].folder), (1, &s.project));

    hook(
        &s.store,
        Agent::Antigravity,
        &input(&s.temp.path().join("private-client")),
    )
    .unwrap();
    assert!(sessions::reports(&s.store).unwrap().is_empty());
    let health = &sessions::hook_health(&s.store).unwrap()[0];
    assert!(!health.shared && health.problem.is_none());
    assert!(!everything_saved(&s.temp.path().join("home")).contains("private-client"));
}

#[test]
fn hook_problems_are_noted_without_quoting_the_input() {
    let s = setup();
    for input in [
        "PRIVATE",
        r#"{"hookEventName": {"PRIVATE": 1}}"#,
        r#"{"prompt": "PRIVATE"}"#,
        r#""PRIVATE""#,
    ] {
        assert!(hook(&s.store, Agent::Antigravity, input).is_err());
        let health = sessions::hook_health(&s.store).unwrap();
        assert!(
            health[0]
                .problem
                .as_ref()
                .unwrap()
                .contains("unexpected hook input")
        );
    }
    assert!(!everything_saved(&s.temp.path().join("home")).contains("PRIVATE"));
}

/// Uses a separate service, because the copy has its own folder. CI runs this one.
#[test]
#[ignore = "adds a real background service to this computer for a moment"]
fn the_background_service_starts_restarts_and_stops() {
    let s = setup();
    let home = s.temp.path().join("home");
    let thisbe = |argument: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_thisbe"))
            .arg(argument)
            .env("THISBE_HOME", &home)
            .output();
        let output = output.unwrap();
        (
            output.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    };
    let running = || thisbe::daemon::is_running(&s.store).unwrap();
    let (first, again) = (thisbe("start"), thisbe("start"));
    let ran = running();
    let stopped = thisbe("stop");
    assert!(
        first.0 && again.0 && ran && stopped.0,
        "{first:?} {again:?} {stopped:?}"
    );
    assert!(!running());
    assert!(thisbe("stop").1.contains("not set up"));
}

fn backups(dir: &Path) -> usize {
    let names = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap());
    names.filter(|name| name.contains(".backup-")).count()
}

#[test]
fn connecting_claude_code_keeps_its_other_settings() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("settings.json");
    let other = serde_json::json!({"matcher": "*", "hooks": [{"type": "command", "command": "other"}]});
    let old = serde_json::json!({"zebra": 1, "apple": {"b": 1, "a": 2}, "hooks": {"Stop": [other], "PreToolUse": [other]}});
    fs::write(&file, old.to_string()).unwrap();
    let read = || serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&file).unwrap()).unwrap();

    connect::install_claude_hooks(temp.path(), "/old/thisbe").unwrap();
    connect::install_claude_hooks(temp.path(), "/new/thisbe").unwrap();
    let new = read();
    assert_eq!(
        new.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["zebra", "apple", "hooks"]
    );
    assert_eq!(
        (&new["apple"], &new["hooks"]["PreToolUse"]),
        (&old["apple"], &old["hooks"]["PreToolUse"])
    );
    assert_eq!(new["hooks"]["Stop"].as_array().unwrap().len(), 2);
    assert_eq!(new["hooks"]["Stop"][0], other);
    assert_eq!(new["hooks"]["Stop"][1]["hooks"][0]["command"], "/new/thisbe");
    assert!(!new.to_string().contains("/old/thisbe"));

    assert_eq!(backups(temp.path()), 2);
    connect::install_claude_hooks(temp.path(), "/new/thisbe").unwrap();
    assert_eq!((read(), backups(temp.path())), (new, 2));
}

#[test]
fn connecting_antigravity_repairs_entries_it_would_reject() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("hooks.json");
    let old = serde_json::json!({
        "other": {"Stop": [{"command": "other"}]},
        "thisbe": {"enabled": true, "Stop": [{"matcher": "*", "hooks": [{"command": "thisbe"}]}]},
    });
    fs::write(&file, old.to_string()).unwrap();
    connect::install_antigravity(temp.path(), "/bin/thisbe").unwrap();
    let new: serde_json::Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(new["other"], old["other"]);
    for event in ["SessionStart", "PreInvocation", "Stop"] {
        assert_eq!(
            new["thisbe"][event][0]["command"],
            "\"/bin/thisbe\" hook antigravity"
        );
    }
    assert_eq!(new["thisbe"]["PostToolUse"][0]["matcher"], "*");
    assert!(
        fs::read_to_string(temp.path().join("mcp_config.json"))
            .unwrap()
            .contains("/bin/thisbe")
    );
}

#[cfg(unix)]
#[test]
fn agents_with_their_own_command_are_asked_to_add_thisbe() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let (home, bin) = (temp.path().join("home"), temp.path().join("bin"));
    fs::create_dir_all(home.join(".gemini")).unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::create_dir_all(home.join(".config/opencode")).unwrap();
    fs::create_dir(&bin).unwrap();
    // A project with this name is not the tool.
    let projects = "[projects.\"/code/thisbe\"]\ntrust_level = \"trusted\"\n";
    fs::write(home.join(".codex/config.toml"), projects).unwrap();
    let connect = |agent: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_thisbe"))
            .args(["connect", agent, "--install"])
            .env_remove("CODEX_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env("HOME", &home)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("THISBE_HOME", temp.path().join("thisbe"))
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let thisbe = env!("CARGO_BIN_EXE_thisbe");
    for (agent, program, file, entry, arguments) in [
        (
            "codex",
            "codex",
            ".codex/config.toml",
            "[mcp_servers.thisbe]",
            "mcp add thisbe --",
        ),
        (
            "gemini-cli",
            "gemini",
            ".gemini/settings.json",
            "{\"thisbe\": {}}",
            "mcp add --scope user thisbe",
        ),
        (
            "opencode",
            "opencode",
            ".config/opencode/opencode.jsonc",
            "{\"thisbe\": {}}",
            "mcp add thisbe --",
        ),
    ] {
        let by_hand = format!("Run this yourself:\n\n    {program} {arguments} \"{thisbe}\" mcp");
        // It isn't there, then it fails, and then it says it worked but did nothing.
        assert!(connect(agent).contains(&by_hand), "{agent}");
        let own = bin.join(program);
        for script in ["exit 1", "exit 0"] {
            fs::write(&own, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&own, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(connect(agent).contains(&by_hand), "{agent} {script}");
        }
        let script = format!("#!/usr/bin/env helper\necho \"$@\" > ../asked\necho '{entry}' >> {file}\n");
        fs::write(&own, script).unwrap();
        // It needs a program next to it, and runs in the home folder.
        fs::write(bin.join("helper"), "#!/bin/sh\nexec /bin/sh \"$@\"\n").unwrap();
        fs::set_permissions(bin.join("helper"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(connect(agent).contains("Added the tools to"), "{agent}");
        let asked = fs::read_to_string(temp.path().join("asked")).unwrap();
        assert_eq!(asked.trim(), format!("{arguments} {thisbe} mcp"));
    }
    let codex = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(codex.starts_with(projects));
}

#[test]
fn settings_that_cannot_be_understood_are_left_alone() {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("settings.json");
    for text in [
        "{ // a comment\n}",
        "[]",
        r#"{"hooks": 1}"#,
        r#"{"hooks": {"Stop": 1}}"#,
    ] {
        fs::write(&file, text).unwrap();
        assert!(
            connect::install_claude_hooks(temp.path(), "/bin/thisbe").is_err(),
            "{text}"
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}

#[cfg(unix)]
#[test]
fn a_linked_settings_file_stays_a_link_with_its_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let (real, folder) = (temp.path().join("dotfiles.json"), temp.path().join("claude"));
    fs::write(&real, "{}").unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
    fs::create_dir(&folder).unwrap();
    std::os::unix::fs::symlink(&real, folder.join("settings.json")).unwrap();
    connect::install_claude_hooks(&folder, "/bin/thisbe").unwrap();
    assert!(folder.join("settings.json").is_symlink());
    assert!(fs::read_to_string(&real).unwrap().contains("/bin/thisbe"));
    assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
}

#[test]
fn status_says_when_a_shared_folder_is_gone() {
    let s = setup();
    let status = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thisbe"));
        let output = command
            .arg("status")
            .env("THISBE_HOME", s.temp.path().join("home"))
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    assert!(!status().contains("is gone"));
    fs::rename(&s.project, s.temp.path().join("moved")).unwrap();
    assert!(status().contains("is gone"));
}

#[test]
fn a_commit_is_no_secret_but_a_key_of_the_same_form_is() {
    let allowed = Allowed::new().unwrap();
    let commit = "9a3f0c71d2be48856f07c1a94e5d3b2860f7e1c4";
    assert_eq!(scan(&format!("fixed in {commit}"), &allowed), []);
    assert_eq!(scan(&format!("token={commit}"), &allowed).len(), 1);
    for other in [
        commit.to_uppercase(),
        format!("{commit}00f1"),
        format!("{commit}{}", &commit[..24]),
    ] {
        assert_eq!(scan(&other, &allowed).len(), 1, "{other}");
    }
}
