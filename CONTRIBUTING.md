# Contributing

Thanks for taking an interest in Thisbe. Bug reports, ideas and pull requests are
all welcome.

## Development setup

You need git and [Rust](https://rustup.rs) 1.91 or newer.

```sh
cargo build
```

Set `THISBE_HOME` to try things without touching your real settings. With two
different folders you can run two copies on one machine and pair them:

```sh
THISBE_HOME=/tmp/thisbe-a cargo run -- setup "Alex"
THISBE_HOME=/tmp/thisbe-b cargo run -- setup "Sam"
```

## Checks

Run these before opening a pull request. CI runs the same commands on Linux,
macOS and Windows.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

To see the web page with made-up people, follow the steps at the top of
`examples/demo.rs`.

The network tests connect copies on your own computer and contact no outside
server.

## Where things are

| File | Purpose |
|---|---|
| `src/status.rs` | Decides what may be sent. Everything sent goes through `prepare` |
| `src/scan.rs` | Finds secrets and private words |
| `src/approval.rs` | Turns the approval password into signatures |
| `src/projects.rs`, `src/settings.rs`, `src/store.rs` | The project list, settings and files on disk |
| `src/sessions.rs` | Reads hook events from agents |
| `src/connect.rs` | Adds Thisbe to agents' settings |
| `src/pairing.rs` | Connects two people for the first time |
| `src/daemon.rs`, `src/network.rs` | Sends and receives status |
| `src/notes.rs` | Drafts, approval, checking and storing notes |
| `src/repo.rs` | The git history of notes, and syncing through a repository |
| `src/inbox.rs` | Checks and keeps what others sent |
| `src/version.rs`, `build.rs` | Which version someone runs |
| `src/tasks.rs` | Tasks: what is sent, approved and allowed in advance |
| `src/runner.rs` | Runs received tasks with an agent in a copy of the project |
| `src/workers.rs` | Which agents can work in the background, and how to start and limit them |
| `src/service.rs` | Runs Thisbe in the background |
| `src/web.rs`, `src/web/`, `web/` | The web page |
| `src/passkeys.rs` | Approving with a fingerprint or security key |
| `src/mcp.rs` | The tools agents can use |

## Rules for changes

- Anything new that leaves the machine must go through `status::prepare` or
  `notes::outgoing`, with a test that tries to misuse it.
- If something can't be checked, don't send it.
- Never add an MCP tool that approves, connects people or changes settings.
- In the web page, add text only with the `h` helper, never as HTML.
- Never put another person's text in hook output or MCP instructions.
- Build fake keys at run time in tests, so secret scanners don't flag them.

## Commits and pull requests

- Keep commits focused and write messages in the imperative mood
  ("Add Codex hooks").
- Reference the issue a change addresses (`Fixes #12`).
- Update `CHANGELOG.md` under "Unreleased" for user-visible changes.

## Releasing

1. Set the version in `Cargo.toml` and run `cargo check`, so that `Cargo.lock`
   follows.
2. In `CHANGELOG.md`, move what is under "Unreleased" to a section such as
   `## [0.1.0] - 2026-12-31`. Its text becomes the release notes.
3. After that is on `main` and CI passes, run the *Release* workflow by hand. It
   builds and tests the downloads without releasing anything.
4. Push the tag, such as `v0.1.0`. This makes a draft release with the downloads
   and their checksums.
5. Try the downloads, then publish the draft.

## License

By contributing, you agree that your contributions are licensed under the
Apache License 2.0.

## Adding an agent

Thisbe should work the same with every vendor's agent. Anything that needs to know
the vendor belongs in one of these places, and nowhere else:

- **Tools:** one entry in `Known` in `src/connect.rs`. If the agent has a command to add
  an MCP server for the user, use that instead of changing its files.
- **Hooks**, for status without the agent's help: `src/connect.rs` and
  `src/sessions.rs`.
- **Background work:** one entry in `KNOWN` in `src/workers.rs`. Leave `limits` empty
  unless you tried to break them: reading and writing outside the folder, also
  through links, running commands, opening web pages, and changing the agent's own
  settings from inside the project. `scripts/try-antigravity.sh` shows how.
  Leave `key` empty unless the agent itself can say that it uses an API key and not a
  subscription, because only then it may work on other people's tasks.
