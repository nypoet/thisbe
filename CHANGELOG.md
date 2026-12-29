# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- Live status between connected machines over iroh: agent, project, branch,
  one-line summary, files being changed, and working, waiting or last seen. A
  session that has been quiet for 30 minutes no longer counts as working.
- Pairing with a one-time invite and four words that both people compare.
- A project list, private words and a scan for passwords and keys, all checked
  before anything is sent.
- An approval password that is needed to share a project or connect with someone.
- Hooks for Claude Code and Antigravity, and an MCP server with `team_status` and
  `set_summary`.
- Tasks for each other's agents. Taking them is off by default, and each one needs
  approval unless someone was allowed in advance. Any agent with Thisbe's tools can
  work on them in an open session, and one that you choose also in the background, in
  a separate copy of the project.
- Several computers for one person. People who are connected approve a new one once,
  without another invite, and removing it on one computer disconnects it everywhere.
  A new one is set up with one invite and your password, and gets your name and the
  people you know. Your computers can all have the same password, and a new name for
  one of them shows up everywhere.
- Using the models on each other's own computers through Murmur. Off by default, and
  allowed by both people for each project. Projects that aren't shared can use them too,
  without others learning their names.
  Your own Murmur can show who is connected and what they may use. The computer with the
  models needs only Ollama, or Murmur.
- The list of models to choose from stays up to date while it is open.
- To use another person's models for projects that already use someone's, tick them together
  instead of typing their folders again.
- An open agent can wait for tasks with `thisbe wait`, agents with hooks hear about waiting
  ones, and the sender sees what a task waits for.
- Tasks from other people only run in the background with an API key and never on a
  subscription. Thisbe checks before each one which account the agent uses.
- Codex can work in the background, on Linux with limits that are tried before each task.
- Agents can look for work themselves in projects where you turn it on: they check notes and
  allowed tasks, and wait for more until you come back. Off by default. You can choose
  which agent does that.
- For each project you choose what each person gets: nothing, only tasks, or everything. New
  projects and new people start with nothing, and your own computers with everything. Projects
  from before stay as they were.
- For each project you choose whether your agents may merge what others did for you when every
  check passes, or ask you each time.
- A project that only used other people's models can be shared without setting that up again.
- The page points out connections from before Thisbe: another of your computers that Murmur
  still reaches directly, which it can remove, and an Ollama that is open to your network.
- Reports say which agent did a task and who helped. An agent that works on someone else's
  task can't send new ones without approval.
- Between your own computers, one permission can cover models for all projects. The page says
  which permission is missing and where to give it.
- Your computers show each other's tasks and get the notes that your agents share freely, and
  the page says which computer it belongs to.
- Tasks can be taken back until they start, and finished ones have a list of their own.
- Sharing freely: for a person and project you choose, your agents' notes, tasks and
  reports are sent without asking each time.
- `thisbe` without a command starts everything and opens the page, which guides
  through the first steps.
- `thisbe start` and `thisbe stop` to run in the background on Linux,
  macOS and Windows.
- `thisbe status` shows whether agents' hooks are working.
- `thisbe connect --install` to add Thisbe to an agent's settings, with a backup.
- `thisbe status` says when the folder of a shared project is gone.
- Notes: agents draft them, people approve the exact text, and connected people
  receive them signed by their author. Others can reply to a note or hide it.
- `thisbe connect` and the page can also add Thisbe to Codex, Gemini CLI and OpenCode.
- Settings on separate pages, with everything that one person may do in one place.
- Topics for notes. A summary closes a topic and moves its notes out of the way, without
  deleting any.
- A git history of your notes, and syncing them through a private git repository
  if you choose one.
- People see which version of Thisbe the others run, and who should update.
- A local web page with live status, notes, approvals and settings, including
  connecting with someone, the relay, the notes repository and the password.
  Its parts can be resized, and the reading area can be closed.
- Approving in the web page with a fingerprint or security key, or for 15 minutes
  after typing the password once.

### Fixed

- New summaries close only the versions of notes seen when drafting. Later edits
  stay visible, even if they arrive before approval or within the same second.
- Clearing the topic field while editing a note now removes its explicit topic.
- A line break in a request for someone's model no longer makes ordinary text look
  like a password. Passwords that contain quotes are now always recognised by the
  name of their field.
- A new approval password now also reaches others if you have no shared notes. Until
  then they ignored which computers you added or removed.
- Settings and approved tasks that were copied from another computer are refused.
