<p align="center">
  <img src="assets/banner.svg" alt="vena: Matrix for agents, in the terminal" width="100%">
</p>

<p align="center">
  <b>Keep the channel open.</b><br>
  A headless, end-to-end encrypted <a href="https://matrix.org">Matrix</a> client for agents, and for the people who run them.
</p>

<p align="center">
  <a href="LICENSE"><img alt="MIT licence" src="https://img.shields.io/badge/licence-MIT-e11d3f?labelColor=14070b"></a>
  <img alt="Written in Blood" src="https://img.shields.io/badge/written_in-Blood-e11d3f?labelColor=14070b">
  <img alt="Built on matrix-rust-sdk" src="https://img.shields.io/badge/built_on-matrix--rust--sdk-e11d3f?labelColor=14070b">
  <img alt="Status: early" src="https://img.shields.io/badge/status-early-ff5a5f?labelColor=14070b">
</p>

One program, one account, three ways in:

| | | |
|---|---|---|
| **`vena send`** | The command line | Plain arguments in, JSON out, exit codes a script can branch on |
| **`vena mcp`** | For agents | The same operations as tools for Claude Code and any other MCP client |
| **`vena tui`** | For you | Rooms and chat, right in the terminal |

<p align="center">
  <img src="assets/tui.svg" alt="The vena TUI: rooms on the left, an encrypted conversation on the right" width="860">
</p>

An agent that reports, asks and waits for the answer fits in two lines:

```sh
event=$(vena send "Release" "1.4 is built. Ship it?" | jq -r .event_id)
vena wait --room "Release" --after "$event" --timeout 600 | jq -r .message.body
```

Vena (Latin for *vein*) is written in [Blood](https://github.com/anomalyco/blood), a young language, hence the name. Matrix itself, encryption included, comes from [matrix-rust-sdk](https://github.com/matrix-org/matrix-rust-sdk), linked in as a static library.

## Build

You need Blood 0.0.22, Rust 1.100 and Clang 16 or newer. The first build compiles the whole SDK and takes several minutes.

```sh
git clone https://github.com/antonsxh/vena && cd vena
./build.sh
install -Dm755 vena ~/.local/bin/vena
```

Built and tested on Linux x86-64. The manifest has a macOS section that nobody has tried yet.

## Start

```sh
vena login @you:example.org   # asks for the password, or reads VENA_PASSWORD or standard input
vena recover                  # asks for your recovery key: unlocks old encrypted messages
vena tui
```

On a new account without a recovery key, `create-recovery` makes one and prints it once. Keep it: without it, a new device cannot read old encrypted messages.

`login --sso --homeserver example.org` logs in through a browser on the same computer.

## For agents

```sh
vena inbox                                  # what is unread, with the messages
vena messages "Team" --limit 20
vena send "Team" "Build is **green**" --reply-to '$event'
vena wait --room "Team" --after '$event'    # blocks until someone answers
git log -5 | vena send "Team" - --format plain
vena listen                                 # live events, one JSON object a line
vena schema                                 # every operation as JSON Schema
```

- **Output:** JSON on standard output when it is not a terminal, or with `--json`. Errors are JSON on standard error with a stable `code`, a `message`, often a `hint`, and `retryable`.
- **Exit status:** 0 done, 2 wrong arguments, 3 log in first, 4 not found, 5 not allowed, 6 try again later, 7 timed out, 1 anything else.
- **No missed messages:** `wait --after EVENT` also counts messages that arrived between two calls.
- **No double messages:** the same `--txn-id` delivers once, however often you send it.
- **Rooms** go by ID, `#alias`, exact name, or `@user` for a direct chat. A name shared by two rooms is an error that lists both.

### MCP

```sh
claude mcp add matrix -- vena mcp
```

| Option | Effect |
|---|---|
| `--read-only` | Offers only tools that change nothing |
| `--room ROOM` | Allows only this room; repeatable |
| `--files FOLDER` | Offers `send_file` and `download`, inside this folder only |

Logging in, logging out and recovery keys are never offered as tools, and files only with `--files`. Messages are written by other people, so an agent that reads them can be lied to: the server tells the agent to treat them as information, but that is advice to a model and not a barrier. Use the options above to limit what a fooled agent could do.

## In the terminal

Up and Down choose a room, and Enter with nothing typed opens it. PgUp, PgDn or the mouse wheel scroll. `/help` lists the commands, such as `/join`, `/dm`, `/react`, `/edit`, `/delete` and `/file`. Ctrl-C quits.

## Several at once

The encryption keys can have only one writer. The first `vena` process that needs the account opens it and serves the others through a socket in the data folder; when it exits, the next one takes over. So the TUI, an MCP server and any number of commands work side by side.

## Where things are

The account lives in `~/.local/share/vena` (or `--home`, or `VENA_HOME`), readable only by you. The databases are encrypted, but their key and the access token are in `session.json` next to them: whoever can read your files can read your messages.

| | |
|---|---|
| `src/spec.blood` | The operations. Command line, help, `schema` and MCP tools are all read from here |
| `src/main.blood`, `src/mcp.blood`, `src/tui.blood` | The three ways in |
| `src/bridge.blood`, `rust/src/lib.rs` | The two sides of the C interface: JSON in, JSON out |
| `rust/src/ops.rs` | What each operation does |
| `rust/src/host.rs` | Sharing one account between processes |

## Tests

```sh
./build.sh test
tests/e2e.py http://localhost:8008 @alice:localhost PASSWORD @bob:localhost PASSWORD
```

The second needs a homeserver of your own with two fresh throwaway accounts (`recovery` works only once per account). Name tests at the end to run only those; groups with their own accounts can run at the same time.

## Not there yet

- Verifying a device by comparing emoji. `recover` verifies this one with the recovery key instead.
- Logging in to servers that offer only OAuth 2.0, without passwords or SSO.
- Sliding sync: the first sync of a large account takes a while.
- Calls, polls and threads as a view of their own in the TUI.
- In the TUI, picking a single message to answer or react to. `/react` takes the newest message from someone else, `/edit` and `/delete` your own last one.

Blood is pre-alpha, and so is this. The compiler version is pinned in `package.blood`.

## Licence

[MIT](LICENSE). The libraries it links keep their own licences: mostly MIT and Apache 2.0, a few MPL 2.0.
