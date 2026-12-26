use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use iroh::{RelayUrl, SecretKey};
use thisbe::approval::{Approver, MIN_PASSWORD_CHARS, Owner};
use thisbe::network::Network;
use thisbe::pairing::{self, Confirm, Invite, Me};
use thisbe::scan::scan;
use thisbe::sessions::{self, Agent};
use thisbe::settings::Settings;
use thisbe::status::{Activity, Outcome, Report, prepare};
use thisbe::store::{Store, now};
use thisbe::{connect, daemon, inbox, mcp, service};
use zeroize::Zeroizing;

/// Share what your coding agents are working on with people you trust.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Choose your name and approval password
    Setup {
        /// The name other people will see
        name: String,
    },
    /// Send and receive status in the background, now and whenever you log in
    ///
    /// Run this again after updating Thisbe.
    Start,
    /// Stop sending and receiving in the background
    Stop,
    /// Send and receive status in this terminal until stopped
    Run,
    /// Show what everyone is working on, and what you are sharing
    Status {
        /// Show changes from the last 7 days
        #[arg(long)]
        history: bool,
    },
    /// Connect with someone: make an invite and wait for them
    Invite,
    /// Connect with someone who sent you an invite
    Join {
        /// The invite, starting with "thisbe1"
        invite: String,
    },
    /// See or remove connected people
    #[command(subcommand)]
    People(PeopleCommand),
    /// Choose which projects are shared
    #[command(subcommand)]
    Project(ProjectCommand),
    /// Choose words that are never sent, such as names of private projects
    #[command(subcommand)]
    Words(WordsCommand),
    /// Show exactly what a status would send, without sending it
    Check {
        /// Folder the agent is working in
        #[arg(long, default_value = ".")]
        folder: PathBuf,
        #[arg(long, default_value = "Claude Code")]
        agent: String,
        #[arg(long, value_enum, default_value = "working")]
        activity: Activity,
        /// One line, written to be shared
        #[arg(long)]
        summary: Option<String>,
        /// Files being changed
        files: Vec<PathBuf>,
    },
    /// Look for passwords and keys in text from standard input
    Scan,
    /// Mark something the scan found as a false alarm
    Allow {
        /// The text that was blocked
        text: String,
    },
    /// Change your approval password
    Password,
    /// Use your own iroh relay, or "public" for iroh's public ones
    Relay { address: String },
    /// Connect an agent on this machine to Thisbe
    Connect {
        #[arg(value_enum)]
        agent: Agent,
        /// Change the agent's settings for you, after making a backup
        #[arg(long)]
        install: bool,
    },
    /// Used by agents' hooks
    #[command(hide = true)]
    Hook {
        #[arg(value_enum)]
        agent: Agent,
    },
    /// Used by agents: serve tools over MCP
    #[command(hide = true)]
    Mcp,
}

#[derive(Subcommand)]
enum PeopleCommand {
    List,
    /// Stop sharing with someone, and delete what they sent
    Remove {
        name: String,
    },
}

#[derive(Subcommand)]
enum ProjectCommand {
    /// Share a project with everyone you are connected to
    Add {
        /// The name other people will see
        name: String,
        /// The top folder of its git repository
        folder: PathBuf,
    },
    /// Stop sharing a project
    Remove {
        name: String,
    },
    List,
}

#[derive(Subcommand)]
enum WordsCommand {
    Add { word: String },
    Remove { word: String },
    List,
}

/// Prints a line. Unlike `println!`, stops quietly if nobody is reading any more, as in
/// `thisbe status | head -1`.
macro_rules! say {
    () => { print_line(format_args!("")) };
    ($($text:tt)*) => { print_line(format_args!($($text)*)) };
}

fn print_line(text: std::fmt::Arguments) {
    if let Err(error) = writeln!(std::io::stdout(), "{text}") {
        let nobody_reading = error.kind() == std::io::ErrorKind::BrokenPipe;
        std::process::exit(if nobody_reading { 0 } else { 1 });
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let store = Store::new(Store::default_dir()?);
    match cli.command {
        Commands::Setup { name } => {
            ensure!(!store.is_set_up(), "Thisbe is already set up");
            say!("Choose an approval password of at least {MIN_PASSWORD_CHARS} characters.");
            say!("It proves that you, not an agent, approved something. It can't be recovered.");
            store.set_up(&name, &ask_new_password()?)?;
            say!("Ready. Nothing is shared until you add a project and connect with someone.");
        }
        Commands::Start => {
            store.settings()?;
            service::start(&std::env::current_exe()?)?;
            // Wait to see whether it keeps running, for example if `thisbe run` is open elsewhere.
            std::thread::sleep(std::time::Duration::from_secs(2));
            ensure!(
                daemon::is_running(&store)?,
                "it did not start; try `thisbe run` to see why"
            );
            say!("Thisbe is running in the background, and will start when you log in.");
        }
        Commands::Stop => {
            if service::stop()? {
                // The system may answer before the program has finished closing its connections.
                let mut tries = 0;
                while daemon::is_running(&store)? {
                    tries += 1;
                    ensure!(
                        tries < 100,
                        "Thisbe is still running; is `thisbe run` open in a terminal?"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                say!("Stopped. Thisbe will not start when you log in.");
            } else {
                say!("Thisbe was not set up to run in the background.");
            }
        }
        Commands::Run => {
            let settings = store.settings()?;
            let network = Network::Public {
                relay: settings.relay,
            };
            say!("Thisbe is running. Press Ctrl+C to stop.");
            async_runtime()?.block_on(daemon::run(store, network, stop_signal()))?;
        }
        Commands::Status { history } => show_status(&store, history)?,
        Commands::Invite => pair(&store, None)?,
        Commands::Join { invite } => pair(&store, Some(Invite::parse(&invite)?))?,
        Commands::People(PeopleCommand::List) => {
            let settings = store.settings()?;
            for person in settings.people.iter() {
                say!("{}  {}", person.name, person.machine.fmt_short());
            }
            say_if_empty(settings.people.iter(), "You are not connected to anyone.");
        }
        Commands::People(PeopleCommand::Remove { name }) => {
            change(&store, &format!("Stop sharing with {name:?}?"), |s| {
                s.people.remove(&name).map(drop)
            })?;
            inbox::tidy(&store, &store.settings()?)?;
            say!("Removed. They keep what they already received.");
        }
        Commands::Project(ProjectCommand::List) => {
            let settings = store.settings()?;
            for project in settings.projects.iter() {
                say!("{}  {}", project.name, project.root.display());
            }
            say_if_empty(settings.projects.iter(), "No projects are shared.");
        }
        Commands::Project(ProjectCommand::Add { name, folder }) => {
            let root = dunce::canonicalize(&folder).unwrap_or(folder);
            let question = format!(
                "Share {} as {name:?} with everyone you connect to?",
                root.display()
            );
            change(&store, &question, |s| s.projects.add(&name, &root).map(drop))?;
            say!("Shared.");
        }
        Commands::Project(ProjectCommand::Remove { name }) => {
            change(&store, &format!("Stop sharing {name:?}?"), |s| {
                s.projects.remove(&name)
            })?;
            say!("No longer shared.");
        }
        Commands::Words(WordsCommand::List) => {
            let settings = store.settings()?;
            settings.private_words.iter().for_each(|word| say!("{word}"));
            say_if_empty(settings.private_words.iter(), "There are no private words.");
        }
        Commands::Words(WordsCommand::Add { word }) => {
            change(&store, &format!("Never send {word:?}?"), |s| {
                s.private_words.add(&word)
            })?;
            say!("Added.");
        }
        Commands::Words(WordsCommand::Remove { word }) => {
            change(&store, &format!("Allow {word:?} to be sent again?"), |s| {
                s.private_words.remove(&word)
            })?;
            say!("Removed.");
        }
        Commands::Check {
            folder,
            agent,
            activity,
            summary,
            files,
        } => {
            let session = sessions::label("check");
            let report = Report {
                session,
                folder,
                agent,
                activity,
                summary,
                files,
                updated_at: now(),
            };
            return show_check(&store.settings()?, &report);
        }
        Commands::Scan => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .context("could not read the text")?;
            let findings = scan(&text, &store.settings()?.allowed);
            findings.iter().for_each(|finding| say!("{finding}"));
            if !findings.is_empty() {
                return Ok(ExitCode::from(2));
            }
            say!("Nothing found. The scan can miss secrets.");
        }
        Commands::Allow { text } => {
            let findings = scan(&text, &store.settings()?.allowed);
            ensure!(!findings.is_empty(), "the scan finds nothing in that text");
            say!("Allow this to be shared from now on?");
            for finding in &findings {
                say!("  {}: {:?}", finding.kind, finding.reveal());
            }
            change(&store, "", |s| {
                findings.iter().for_each(|finding| s.allowed.add(finding));
                Ok(())
            })?;
            say!("Allowed.");
        }
        Commands::Password => {
            let old = store.owner()?;
            let old_password = ask("Current approval password: ")?;
            old.unlock(&old_password)?;
            let new_password = ask_new_password()?;
            let _lock = store.lock("settings")?;
            let mut settings = store.settings()?;
            let (new, approver) = Owner::create(&new_password)?;
            settings.change_key(&old, &old_password, &new)?;
            store.save(&new, &approver, &settings)?;
            say!("Changed.");
        }
        Commands::Relay { address } => {
            let relay = match address.as_str() {
                "public" => None,
                url => Some(url.parse::<RelayUrl>().context("that is not a relay address")?),
            };
            change(&store, &format!("Use this relay: {address}?"), |s| {
                s.relay = relay;
                Ok(())
            })?;
            say!("Changed. Run `thisbe start` again to use it.");
        }
        Commands::Connect { agent, install } => connect(agent, install)?,
        Commands::Hook { agent } => {
            // A problem here must never get in the agent's way.
            let mut input = String::new();
            std::io::stdin().read_to_string(&mut input)?;
            let output = if store.is_set_up() {
                sessions::hook(&store, agent, &input)
            } else {
                Ok(None)
            };
            match (output, agent) {
                (Ok(Some(text)), _) => say!("{text}"),
                (_, Agent::Antigravity) => say!("{{}}"),
                (Err(error), _) => eprintln!("Thisbe: {error:#}"),
                (Ok(None), _) => {}
            }
        }
        Commands::Mcp => {
            let folder = std::env::var_os("CLAUDE_PROJECT_DIR")
                .map_or_else(std::env::current_dir, |d| Ok(d.into()))?;
            mcp::serve(&store, &folder, std::io::stdin().lock(), std::io::stdout().lock())?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Shows what is about to change, asks for the password, and saves.
fn change(store: &Store, question: &str, edit: impl FnOnce(&mut Settings) -> Result<()>) -> Result<()> {
    // Try it first, so mistakes are reported before asking for the password.
    let mut settings = store.settings()?;
    edit(&mut settings)?;
    let before = format!("{:?}", store.settings()?);
    if !question.is_empty() {
        say!("{question}");
    }
    let (owner, approver) = unlock(store)?;
    let _lock = store.lock("settings")?;
    ensure!(
        format!("{:?}", store.settings()?) == before,
        "the settings changed meanwhile; try again"
    );
    store.save(&owner, &approver, &settings)
}

fn unlock(store: &Store) -> Result<(Owner, Approver)> {
    let owner = store.owner()?;
    let approver = owner.unlock(&ask("Approval password: ")?)?;
    Ok((owner, approver))
}

fn ask_new_password() -> Result<Zeroizing<String>> {
    let password = ask("New approval password: ")?;
    ensure!(password == ask("Type it again: ")?, "the passwords don't match");
    Ok(password)
}

/// Reads from the terminal itself, not standard input, so a password can't be piped in.
fn ask(prompt: &str) -> Result<Zeroizing<String>> {
    rpassword::prompt_password(prompt)
        .map(Zeroizing::new)
        .context("the approval password must be typed in a terminal")
}

struct AskPerson;

impl Confirm for AskPerson {
    async fn confirm(&self, name: &str, words: &str) -> Result<bool> {
        say!("\nConnected to {name:?}. Call them, or ask in person, and compare these words:\n");
        say!("    {words}\n");
        say!("If the words differ, someone may be in the middle. Answer no.");
        tokio::task::spawn_blocking(|| {
            print!("Do they see the same words? (yes/no) ");
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().lock().read_line(&mut answer)?;
            Ok(answer.trim().eq_ignore_ascii_case("yes"))
        })
        .await?
    }
}

fn pair(store: &Store, invite: Option<Invite>) -> Result<()> {
    ensure!(
        std::io::stdin().is_terminal(),
        "connecting with someone needs a person at a terminal"
    );
    let settings = store.settings()?;
    say!("The person you connect with will see the status of every project you share:");
    settings
        .projects
        .iter()
        .for_each(|project| say!("  {}", project.name));
    say_if_empty(settings.projects.iter(), "  (none yet)");
    let (owner, approver) = unlock(store)?;
    let me = Me::new(&settings.person, &owner, &approver, store.machine_key()?)?;

    let person = async_runtime()?.block_on(async {
        let network = Network::Public {
            relay: settings.relay,
        };
        // A key used only for this meeting, so the invite does not reveal the machine's own.
        let endpoint = network.endpoint(SecretKey::generate(), pairing::PROTOCOL).await?;
        let person = match invite {
            Some(invite) => {
                say!("Connecting…");
                pairing::join(&endpoint, &invite, &me, &AskPerson).await
            }
            None => {
                // Without this the invite could be used before anyone can find us.
                let online = tokio::time::timeout(std::time::Duration::from_secs(20), endpoint.online());
                online.await.context("could not reach the internet")?;
                let invite = Invite::new(endpoint.id())?;
                say!("\nSend this invite to one person. It works once, for 10 minutes, while this waits:\n");
                say!("    thisbe join {}\n", invite.code());
                pairing::invite(&endpoint, &invite, &me, &AskPerson).await
            }
        };
        endpoint.close().await;
        person
    })?;

    let _lock = store.lock("settings")?;
    let mut settings = store.settings()?;
    let name = settings.people.add(person)?;
    store.save(&owner, &approver, &settings)?;
    say!("Connected with {name:?}. Run `thisbe start` if you have not yet.");
    Ok(())
}

fn show_check(settings: &Settings, report: &Report) -> Result<ExitCode> {
    match prepare(settings, report)? {
        Outcome::Ready { status, left_out } => {
            say!("{}", serde_json::to_string_pretty(&status)?);
            for item in left_out {
                eprintln!("Left out {:?}: {}", item.file, item.reason);
            }
        }
        Outcome::NotShared => eprintln!("Nothing would be sent: this folder is not in a shared project."),
        Outcome::Blocked(fields) => {
            eprintln!("Blocked: nothing would be sent.");
            fields.iter().for_each(|field| eprintln!("  {field}"));
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn show_status(store: &Store, history: bool) -> Result<()> {
    let settings = store.settings()?;
    for person in settings.people.iter() {
        let latest = inbox::latest(store, &person.machine)?;
        let age = now().saturating_sub(latest.last_seen);
        match latest.last_seen {
            0 => say!("{}: nothing received yet", person.name),
            _ if age < inbox::OFFLINE_SECONDS => say!("{}: online", person.name),
            _ => say!("{}: last seen {}", person.name, ago(age)),
        }
        if history {
            for entry in inbox::history(store, &person.machine)? {
                say!("  {}", ago(now().saturating_sub(entry.at)));
                show_received(&entry.status);
            }
        } else {
            latest.sessions.iter().for_each(show_received);
        }
    }
    say_if_empty(settings.people.iter(), "You are not connected to anyone.");

    if !daemon::is_running(store)? {
        say!("\nThisbe is not running, so nothing is sent or received. Run `thisbe start`.");
    }
    for project in settings.projects.iter().filter(|p| !p.root.is_dir()) {
        say!(
            "\nThe folder of {:?} is gone: {}",
            project.name,
            project.root.display()
        );
        say!("If it moved, run `thisbe project remove`, then `thisbe project add` with the new folder.");
    }
    say!("\nYou:");
    let reports = sessions::reports(store)?;
    say_if_empty(reports.iter(), "  No agent has reported anything.");
    for report in reports {
        match prepare(&settings, &report) {
            Ok(Outcome::Ready { status, .. }) => {
                show_received(&serde_json::from_value(serde_json::to_value(status)?)?);
            }
            Ok(Outcome::NotShared) => {}
            Ok(Outcome::Blocked(fields)) => {
                say!("  {} is blocked, so nothing about it is sent:", report.agent);
                fields.iter().for_each(|field| say!("    {field}"));
            }
            Err(error) => say!("  {} can't be shared: {error:#}", report.agent),
        }
    }
    say!("\nHooks:");
    let health = sessions::hook_health(store)?;
    say_if_empty(health.iter(), "  None have run yet. See `thisbe connect`.");
    for hook in health {
        let when = ago(now().saturating_sub(hook.last_ran));
        match hook.problem {
            Some(problem) => say!("  {}: failed {when}: {problem}", hook.agent),
            None if hook.shared => say!("  {}: working, last ran {when}", hook.agent),
            None => say!(
                "  {}: working, last ran {when} in a folder that is not shared",
                hook.agent
            ),
        }
    }
    Ok(())
}

fn show_received(status: &inbox::ReceivedStatus) {
    let branch = status
        .branch
        .as_ref()
        .map(|b| format!(" ({b})"))
        .unwrap_or_default();
    let activity = match status.activity {
        Activity::Working => "working",
        Activity::Waiting => "waiting",
    };
    say!("  {} on {}{branch}: {activity}", status.agent, status.project);
    if let Some(summary) = &status.summary {
        say!("    {summary}");
    }
    if !status.files.is_empty() {
        let more = if status.more_files > 0 {
            format!(" and {} more", status.more_files)
        } else {
            String::new()
        };
        say!("    Files: {}{more}", status.files.join(", "));
    }
}

fn ago(seconds: u64) -> String {
    match seconds {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..86400 => format!("{} h ago", seconds / 3600),
        _ => format!("{} days ago", seconds / 86400),
    }
}

fn say_if_empty<T>(mut items: impl Iterator<Item = T>, text: &str) {
    if items.next().is_none() {
        say!("{text}");
    }
}

fn connect(agent: Agent, install: bool) -> Result<()> {
    let program = std::env::current_exe()?;
    let program = program.to_str().context("the path to thisbe is not valid text")?;
    if install {
        install_for(agent, program)?;
    } else {
        show_settings(agent, program)?;
        say!("\nOr let Thisbe do this: thisbe connect {} --install", agent.id());
    }
    say!("\nThen start a new session.");
    Ok(())
}

fn install_for(agent: Agent, program: &str) -> Result<()> {
    let dirs = directories::BaseDirs::new().context("could not find your home folder")?;
    match agent {
        Agent::ClaudeCode => {
            let folder = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty());
            let folder = folder.map_or_else(|| dirs.home_dir().join(".claude"), PathBuf::from);
            let changes = connect::install_claude_hooks(&folder, program)?;
            changes.iter().for_each(|change| say!("{change}"));
            // Claude Code changes the file with its tools often, so it has to do this itself.
            let claude = |arguments: &[&str]| {
                let output = std::process::Command::new("claude").args(arguments).output();
                output.is_ok_and(|o| o.status.success())
            };
            claude(&["mcp", "remove", "--scope", "user", "thisbe"]);
            if claude(&["mcp", "add", "--scope", "user", "thisbe", "--", program, "mcp"]) {
                say!("Added the tools to Claude Code");
            } else {
                say!(
                    "Could not add the tools. Run this yourself:\n\n    {}",
                    claude_tools(program)
                );
            }
        }
        Agent::Antigravity => {
            let changes = connect::install_antigravity(&dirs.home_dir().join(".gemini/config"), program)?;
            changes.iter().for_each(|change| say!("{change}"));
        }
    }
    Ok(())
}

fn claude_tools(program: &str) -> String {
    format!("claude mcp add --scope user thisbe -- \"{program}\" mcp")
}

fn show_settings(agent: Agent, program: &str) -> Result<()> {
    let show = |value| serde_json::to_string_pretty(&value);
    match agent {
        Agent::ClaudeCode => {
            say!("1. Add the tools:\n\n    {}\n", claude_tools(program));
            say!("2. Merge this into ~/.claude/settings.json, keeping any hooks you already have:\n");
            say!("{}", show(connect::claude_hooks(program))?);
        }
        Agent::Antigravity => {
            say!("1. Merge this into ~/.gemini/config/mcp_config.json:\n");
            say!("{}\n", show(connect::antigravity_server(program))?);
            say!("2. Merge this into ~/.gemini/config/hooks.json, exactly as it is:\n");
            say!("{}", show(connect::antigravity_hooks(program))?);
        }
    }
    Ok(())
}

fn async_runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?)
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
