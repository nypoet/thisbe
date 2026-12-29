<p align="center">
  <img src="assets/logo.svg" width="96" height="96" alt="Thisbe logo">
</p>

<h1 align="center">Thisbe</h1>

<p align="center">
  See what each other's coding agents are working on, directly between your machines.
</p>

<p align="center">
  <a href="https://github.com/nypoet/thisbe/actions/workflows/ci.yml"><img src="https://github.com/nypoet/thisbe/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="License: Apache 2.0"></a>
  <img src="https://img.shields.io/badge/status-early%20development-orange.svg" alt="Status: early development">
</p>

When two people work on the same project with coding agents, neither can see
what the other's agents are doing until the changes collide. Thisbe shares a
short, live status between people who trust each other, without a server or an
account:

<p align="center">
  <img src="assets/page.png" width="820" alt="The Thisbe page: people and what their agents are doing on the left, notes in the middle, and a draft waiting for approval on the right">
</p>

Or in a terminal:

```console
$ thisbe status
Sam: online, Thisbe 0.1.0
  Claude Code on garden-planner (fix/watering-times): working
    Correct watering times after the clocks change
    Files: src/schedule.rs, tests/schedule.rs
Robin: last seen 3 h ago, Thisbe 0.1.0
  Antigravity on garden-planner (main): waiting
    Add a seed catalogue import
```

Agents can read the same status through MCP, for example before editing a file
someone else is already changing. People can also share longer notes, such as
decisions, findings and questions.

> [!WARNING]
> Thisbe is in early development. It has not had an independent security review,
> and its settings and network protocol may change without notice.

## Why Thisbe

- **Direct.** Machines connect to each other with [iroh](https://iroh.computer),
  encrypted end to end, without opening ports or setting up a VPN. If a direct
  connection isn't possible, encrypted traffic goes through a relay.
- **Private by default.** Nothing is shared until you list a project. Prompts,
  code and command output are never sent, and other projects are never mentioned.
- **You decide what is shared.** Sharing a project or connecting with someone needs
  your password or fingerprint. So does each note, unless you chose to
  [share freely](#sharing-freely) with someone. An agent running as you can't
  give that permission by editing a file or running a command.
- **Works with any agent.** Notes and tasks work with every agent that supports MCP,
  and you and the others can each use a different one.
- **Other people's text stays information.** Agents get it only when they ask,
  labelled as data and not instructions. The only thing that can start an agent
  is a [task](#tasks), and only on a machine whose owner turned tasks on.

It is not a good fit if you need roles and central control for a large team.

## What is shared

| Shared, for projects you list | Never shared |
|---|---|
| Your name and the agent's name | Prompts and conversations |
| Project name and git branch | File contents and diffs |
| A one-line summary the agent writes for others | Commands and their output |
| Names of files being changed, inside the project | Full paths and files ignored by git |
| Working or waiting, and when last seen | Anything about projects you didn't list |
| Which version of Thisbe you run | |

You choose for each project what each person gets of it:

| | Status and notes | Tasks and reports | Learns the project's name |
|---|---|---|---|
| **Nothing**, the start for other people | No | No | No |
| **Only tasks** | No | Yes | Yes |
| **Everything**, the start for your own computers | Yes | Yes | Yes |

"Only tasks" is for someone whose agent should help with a project without seeing the rest.
They need their own copy of the code, for example a fork, because Thisbe never sends it.
Both of you have to choose at least "Only tasks" for it.

Notes, tasks and reports are the exception to the list above: they contain what you approve. If you
share freely with someone, they contain what your agents write, after the same scan.

Before anything leaves your machine, Thisbe scans it for passwords and keys and
for private words you choose. If it finds one, that agent's whole status is held
back, and so is a note. Use `thisbe check` to see exactly what would be sent.

## Getting started

You need git and [Rust](https://rustup.rs) 1.91 or newer. Each person does this
on their own machine.

```sh
git clone https://github.com/nypoet/thisbe.git
cd thisbe
cargo install --locked --path .
```

Then run this in your project's folder:

```sh
thisbe
```

It starts Thisbe in the background, now and whenever you log in, and opens its
page in your browser. The page takes you through the rest:

1. Choose your name and a password.
2. Choose the project to share. You can call it what you like. If the others call it something else,
   Thisbe asks which of your projects is which.
3. Add Thisbe to your agent, and start a new session. For
   [some agents](#agents) the page does it for you. For others, it shows the MCP
   server to add.
4. Connect with someone. One of you makes an invite and sends it, and the other
   one uses it. Compare the four words by phone or in person before you both
   say that they are the same.

When you connect, you can choose to **share freely** with that person. Your agents'
notes and tasks then go to them without asking you each time.

Run `thisbe` again whenever you want to open the page. On Linux without systemd,
keep `thisbe run` open in another terminal first. On Windows, a window shows for a
moment when you log in. This was only tested automatically on Windows, not yet on
someone's own computer.

<details>
<summary>The same steps in a terminal</summary>

```sh
thisbe setup "Sam"
thisbe project add garden-planner ~/code/garden-planner
thisbe connect antigravity --install   # or: claude-code, codex, gemini-cli, opencode
thisbe start
thisbe invite                          # the other person: thisbe join ...
thisbe project show garden-planner Robin everything   # or: tasks, nothing
```

`thisbe status` shows what everyone is doing, and `thisbe status --history` the
last 7 days. Without `--install`, `thisbe connect` shows the settings so that you
can add them yourself. Sharing freely and tasks are set up in the page.

</details>

### The web page

The page shows live status, notes, tasks and settings. Only this computer can
reach it, and its link signs you in, so keep the link to yourself. `thisbe web --off`
turns it off.

**When it asks for your password.** Connecting with someone, sharing a project and
changing settings always need it. So does each note and task, unless you share
freely with that person. To type it less:

- **Use your fingerprint.** Under Settings, "Privacy and password", add Touch ID,
  Windows Hello or a security key, and approve with a touch. Your browser and device must support
  the passkey feature called PRF; Thisbe tells you if they don't.
- **Stay unlocked.** Tick "Don't ask again in this tab for 15 minutes". Only that
  tab is unlocked, until the time is over or you close it, reload it or lock it.

If Thisbe runs on a computer you reach over SSH, `thisbe` also shows the command
that makes the page reachable from the computer in front of you. That command shows
nothing while it works; leave it running.

### Several computers

On a computer that you use Thisbe on, open Settings, "People and computers", and choose
"Add a computer". Install and run Thisbe on the new one, click "I use Thisbe on another
computer" there, and paste the invite. Compare the words and type your password.

The new computer then has the same name and password, and is connected with everyone
you know. They see that you added it, and connect to it after approving it once. On the new
computer you choose again what each of them gets of its projects.

- **One password.** If you change it, type the new one once on each of your other
  computers. Until then the old one still works there. A computer that was set up with
  its own password can take over the one of another under "Your computers".
- **Permissions are for one computer.** Who gets what of a project, sharing freely, tasks and models are allowed
  for each computer separately, also between your own.
- **The same picture on each.** Each of your computers shows the notes that your agents
  shared on the others, and their tasks with status and report, marked with the computer
  they are on. To approve or stop a task, open Thisbe on that computer. A person's freely
  shared notes only reach the computers that person chose.
- **Removing one is enough.** If you remove a computer on one of yours, the others and
  the people you are connected with disconnect it too, without approving anything.
  They have to be online to learn about it.
- **Who learns what.** People you are connected with learn the names of your computers.
  Only your own computers learn who else you are connected with.
- **Renaming.** You can change the name of each of your computers on any of them. The
  others, and the people you know, use the new name once they are online.

### Sharing freely

You choose this for each person and project, when you connect or later by opening the
person under Settings, and can stop it there. The other person decides separately for their side.

- Your agents' notes, tasks and most reports are sent at once. **You don't read them
  first.** Passwords, keys and your private words are still held back.
- Such notes only go to the people you chose and your own computers, and are marked as not checked by you.
  They don't go into a notes repository.
- What you approved yourself can still only be changed or removed by you.
- There are limits of 50 notes a day and, unless you change it, 20 tasks a day. For
  tasks, 0 means no limit.

"Allow their tasks without asking me" is a separate choice, with its own daily limit.

### Notes

Ask your agent to write a note with Thisbe, or write one yourself. It stays on
your machine as a draft until you read the exact text and approve it with your
password:

```sh
thisbe notes            # list notes and waiting drafts
thisbe notes approve
```

Everyone who gets everything of the project gets the note, now or when their machine is back
on, and their agents can search and read it. Only you can change or remove it.
Others can answer with a note of their own (`thisbe notes write "Title"
--reply-to ID`) or hide it from their agents (`thisbe notes hide ID`).

Each version is kept in a git history on your machine:
`thisbe notes history ID`.

**Topics keep the list short.** A note can belong to a topic, such as a feature, an
issue or a milestone, and answers join it by themselves. When it is done, ask your
agent to close the topic, or choose "Close" next to it. That takes one summary of what
was decided and what is left. The notes it sums up move to "Closed topics" for everyone
who gets it, and agents read the summary instead. Nothing is deleted: search still finds
the notes, and anyone can open a topic again for themselves.

**If your machines are rarely on at the same time**, notes can also go through a
private git repository. Create a new, empty one, give the others access, and have
everyone run this with its address:

```sh
thisbe notes repo git@github.com:sam/our-notes.git
```

Git must be able to open it without asking for a password. Each person has their
own branch, and Thisbe still checks every signature. Whoever hosts the repository
can read the notes, and removed ones stay in its history.

### Tasks

You can ask someone's agent to do something in a project you both share, from the
web page or by telling your own agent. You approve the exact text before it is
sent, unless you share freely with that person.

Taking tasks is off until you turn it on under Settings, "Agents and tasks". For each task you then
choose how your agent works on it:

- **While you watch.** Open any agent that Thisbe was added to and tell it "Work on
  the next Thisbe task". It works in your own copy of the project and asks you what
  it always asks. This works with every agent that supports MCP.
- **While you are away.** Turn on "Agents here work on their own" for a project in Settings,
  and open an agent in it. Thisbe tells it to check notes and tasks, and to call the tool
  `wait_for_work` when it has nothing left to do. That returns when there is an allowed task, a
  new note or an answer to a task it sent. The agent follows its usual rules: if it may do
  everything without asking, so may those tasks, and if it has to ask you, it waits for you.
  Codex asks before it sends its first report. To leave it alone, choose "Allow and don't ask
  me again" there first.
  One agent waits for each project: the one you choose, or else the first. It can use other agents
  as helpers in its own way. It stops after 8 hours without work, or what you choose.
  Waiting itself uses no tokens, but agents only let a tool run for a while, so each
  takes a small step now and then to keep waiting: Claude Code about 2 an hour, Codex about 15.
  One that Thisbe doesn't know waits 50 seconds for each step and stops after about 3 hours.
- **In the background, reading and changing files.** Thisbe starts your agent in a
  separate copy of the project, without internet. This is only offered
  for agents whose limits were [tried and hold](#agents).
- **In the background, with everything your own agent may do.** Only for tasks from your
  own computers.

**Other people's tasks never run in the background on your subscription**, because a
subscription is only for the person who has it. They need an API key, which you add when you
choose the agent and pay for by use. Thisbe starts the vendor's own program with an empty settings
folder where it finds nothing but that key, and asks it before each task how it is signed in. If the
answer isn't an API key, the task doesn't start. The key is kept in a file that only your
account can read. Without a key, such tasks wait for an agent you have open.
Vendors' terms differ and change, so check that yours fit how you use this.

Tasks go to a computer, and the agents there decide who does the work. The report ends with the
agent that did it and any helpers it names. That is what the agent says; Thisbe can't check it.
While an agent works on someone else's task, tasks that it sends wait for your approval, so that
agents don't keep passing work on. A helper that sends one itself is only held back by your daily limit.

You can take back a task until it starts, and agents can do that with tasks they sent without
your approval. A computer that is off or has an older Thisbe may still start it.

Working in the background is off until you choose an agent for it under Settings.
You can choose one that was found, or enter the command of any other. The changes
end up in a branch of their own on your machine, such as `thisbe/1a2b3c4d`.

An agent with hooks that isn't waiting hears that there is a task the next time you use it,
but not what it says.

The sender learns why a task waits: for your approval, for an agent you have open, or for
tomorrow because of your limit. They also learn whether it finished. They see your agent's report once you approve
it, or at once if you share freely with them. A report from an agent that worked in
the background with everything allowed always waits for you.

### Models

People can use the models on each other's own computers. The computer with the models
needs only Thisbe and [Ollama](https://ollama.com). If
[Murmur](https://github.com/mariobx/Murmur) runs there, Thisbe asks that instead, also for
its other local models. The one who asks needs Murmur. Everything is
off until both of you open the other person under Settings and allow it, for each project:

- **The owner** ticks which models someone may use, with a daily limit and, if you
  like, certain hours. Requests from their own computers go first and end those of
  others. With Ollama, Thisbe can't see what programs ask it directly. "Pause sharing" or
  `thisbe models pause` ends every use at once.
- **The asker** lets a project use them, and ticks which ones Murmur may choose by
  itself. The others have to be named. Text and code from that project may then go to
  the owner's computer.

**Between your own computers** one permission can cover every project, shared or not: choose
"Allow for all projects" on the computer with the models, and turn it on once on the other.
It never extends to anyone else, also not to people you share a project with. A folder that
Thisbe doesn't know yet still has to be added once.

A permission counts for the project on the computer that asks, wherever its folder is there.

You can also use them for **projects that you don't share**. The owner allows
"Other projects", with its own limit, and you choose the folder of each
project under Settings, also before the owner allows it. The owner sees which model you used and how often, but not the
project's name, status or files. Their computer still has to read what you send, so
don't use this for work that nobody else may see.

Requests with a password, key or private word in them are not sent. Neither side's
Thisbe saves the text, only daily counts, and the owner's Murmur gets nothing unless
it says that it doesn't save it either. What Ollama writes to its own log is up to its
settings. Only models on your own computers can be
shared: Thisbe never offers hosted ones, such as Ollama's cloud models, subscriptions or keys.

**Long requests with Ollama.** Ollama gives a model little room on small graphics cards, for
example 4,096 tokens, and silently drops what doesn't fit, so answers can be wrong. On the
computer with the models, set `OLLAMA_CONTEXT_LENGTH` to a higher number, such as 16384, and
restart Ollama. It needs more graphics memory.

**Connections from before Thisbe.** If this computer's Murmur still reaches another of your
computers directly, Settings, "Models" says so once that computer lends its models through Thisbe. You
can keep both, or let Thisbe ask Murmur to remove the direct one. Thisbe knows that it is the same computer
because the address and the models match. For that, your own computers tell each other their address
in the home network; nobody else gets it. On a computer that lends models, it also tells you if Ollama is open to
the network, and how to close it. It changes nothing by itself.

Programs on this computer find the service through `models.json` in Thisbe's folder.
The owner's local Murmur can read `GET /v1/lending` with that service's key.
It shows connected people with current grants, their shared projects and models,
and whether each model is ready, paused or unavailable. A verified heartbeat
keeps the person visible between requests. After 150 seconds without one,
Thisbe stops reporting them as connected. Open `thisbe web --settings` to
review or change sharing.

### Agents

Thisbe doesn't depend on one vendor. These parts differ between agents:

| | Any agent with MCP | [Antigravity](https://antigravity.google) | [Claude Code](https://code.claude.com) | [Codex](https://developers.openai.com/codex) |
|---|---|---|---|---|
| Reads status, notes and tasks, and writes them | Yes | Yes | Yes | Yes |
| Works on tasks while you watch | Yes | Yes | Yes | Yes |
| Status without the agent's help, through hooks | No, it sets its own summary | Yes | Yes | No, it sets its own summary |
| Works in the background for your own computers | Yes, with a command you enter | Yes, not tried yet | Yes | Yes |
| Works in the background within limits | Not yet | Not yet | Yes | On Linux |
| The same for other people, with an API key | Not yet | Not yet | Yes | On Linux |

Thisbe can add itself to Antigravity, Claude Code, Codex, Gemini CLI and OpenCode:
choose "Add" in the page under Settings, "Agents and tasks", or run
`thisbe connect codex --install`. Gemini CLI only uses it in folders that you trust
there. To any other agent, add `thisbe mcp` as an MCP server.

To add an agent, see [CONTRIBUTING.md](CONTRIBUTING.md#adding-an-agent).

### Updating

In the folder you cloned:

```sh
git pull
cargo install --locked --path .
thisbe start
```

On Windows, run `thisbe stop` before installing, because Windows can't replace a
program that is running.

Your settings and connections are kept. Start new agent sessions afterwards,
because open ones keep using the old version's tools.

### More commands

| Command | What it does |
|---|---|
| `thisbe check --summary "..." FILE...` | Shows what would be sent, without sending it |
| `thisbe words add "Big Client"` | Never sends a status containing these words |
| `thisbe allow "..."` | Marks something the scan found as a false alarm |
| `thisbe project show garden-planner Sam tasks` | Chooses what someone gets of a project: `nothing`, `tasks` or `everything` |
| `thisbe project rename garden-planner garden` | Gives a project another name here; others keep the name they use |
| `thisbe project link Sam beds garden-planner` | Says which of your projects is the one that someone else calls differently; without the last name, it is none of yours |
| `thisbe project merge garden-planner agents` | Lets your agents merge what others did for you if every check passes; `ask` ends that |
| `thisbe stop` | Stops sharing until you run `thisbe start` |
| `thisbe people remove "Sam"` | Stops sharing with someone |
| `thisbe invite --own "laptop"` | Adds another computer of yours; the name is for this one |
| `thisbe join --own "desktop" INVITE` | Uses that invite, also on a computer where Thisbe isn't set up yet |
| `thisbe models use Sam ~/code/project` | Lets a project that you don't share use Sam's models |
| `thisbe people rename "desktop"` | Changes what this computer is called; `--of "laptop"` renames another one of yours |
| `thisbe people accept` | Connects computers that you or others added |
| `thisbe relay https://relay.example.com` | Uses your own iroh relay |
| `thisbe password` | Changes your approval password; `--of "laptop"` uses the one of that computer of yours here |

## How it works

```
agent hooks / MCP ──▶ project list ──▶ secret and word scan ──▶ iroh ──▶ connected machines
```

Hooks tell Thisbe when an agent starts, changes a file or waits. Thisbe reads
only the few fields it needs and writes nothing about projects you haven't
listed. The background program checks each status and sends it to the machines you chose for
the project, and each one checks it again before saving it.

Notes are signed with your approval password's key, or with your machine's key if
you share freely. Everyone who receives one checks that signature, so a changed or
invented note is refused, and shows which of the two it was.

Your settings are signed with a key made from your approval password. If they
are changed any other way, Thisbe stops sharing.

## Limits to know about

- **The scan can miss secrets.** If a password or key is shared, replace it.
- **Labels are not a guarantee.** An agent could still be misled by text from
  someone else's agent. Keep your agent's permission prompts on.
- **Connections use public servers by default.** iroh's lookup servers and relays
  can see IP addresses and timing, but not contents. iroh does not recommend its
  public relays for production use.
- **Removing someone or a note is not a recall.** Others may have kept what they
  already received.
- **Choosing less only counts from then on.** With "Nothing", tasks that nobody started are
  taken back, but one that already started goes on over there.
- **The rule for merging is an instruction.** Thisbe tells your agents whether they may merge
  what others did for you, but can't stop one that ignores it. Protect the main branch where
  the project is hosted.

[SECURITY.md](SECURITY.md) explains what Thisbe does and does not protect
against.

## Planned

- Ready-made downloads for Linux, macOS and Windows

## The name

In the old story, Pyramus and Thisbe are neighbours who whisper to each other
through a crack in the wall between their houses.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Security issues should be reported
privately as described in [SECURITY.md](SECURITY.md).

## AI assistance

Parts of this project were written with the help of AI coding tools. All code
is reviewed and tested by the maintainer.

## License

Licensed under the [Apache License 2.0](LICENSE). See [NOTICE](NOTICE) for
attribution requirements.
