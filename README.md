<p align="center">
  <img src="assets/banner.svg" alt="vena: Matrix for agents, in the terminal" width="100%">
</p>

<p align="center">
  <b>Keep the channel open.</b><br>
  A headless, end-to-end encrypted <a href="https://matrix.org">Matrix</a> client for agents, and for the people who run them.
</p>

<p align="center">
  <a href="https://github.com/antonsxh/vena/actions/workflows/ci.yml"><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/antonsxh/vena/ci.yml?branch=main&label=CI&labelColor=14070b"></a>
  <a href="LICENSE"><img alt="MIT licence" src="https://img.shields.io/badge/licence-MIT-e11d3f?labelColor=14070b"></a>
  <img alt="Written in Blood" src="https://img.shields.io/badge/written_in-Blood-e11d3f?labelColor=14070b">
  <img alt="Built on matrix-rust-sdk" src="https://img.shields.io/badge/built_on-matrix--rust--sdk-e11d3f?labelColor=14070b">
  <img alt="Status: early" src="https://img.shields.io/badge/status-early-ff5a5f?labelColor=14070b">
</p>

One program, four ways in:

| | | |
|---|---|---|
| **`vena send`** | The command line | Plain arguments in, JSON out, exit codes a script can branch on |
| **`vena mcp`** | For agents | The same operations as tools for Claude Code and any other MCP client |
| **`vena serve`** | For services | The same operations over HTTP, for Grafana, Home Assistant and the like |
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

## Install

[Releases](https://github.com/antonsxh/vena/releases) have a ready program for each system:

| System | File | Needs |
|---|---|---|
| Debian, Ubuntu | `vena_*_amd64.deb`, `vena_*_arm64.deb` | Debian 13 or Ubuntu 24.04 |
| Other Linux | `vena-*-linux-x86_64.tar.gz`, `vena-*-linux-arm64.tar.gz` | glibc 2.38 |
| macOS | `vena-*-macos-arm64.tar.gz` | macOS 15 on Apple silicon |
| Windows | `vena-*-windows-x86_64.zip` | Windows 10; experimental |

On x86-64 the processor has to be from about 2015 or newer.

```sh
sudo apt install ./vena_*_amd64.deb                                   # Debian, Ubuntu

tar -xzf vena-v*.tar.gz                                               # other Linux, macOS
mkdir -p ~/.local/bin && install -m755 vena-v*/vena ~/.local/bin/vena

nix run github:antonsxh/vena                                          # NixOS: builds from source
```

On Windows, unpack the archive and put `vena.exe` in a folder on your `PATH`.

The programs are not signed by a registered developer. macOS therefore refuses one that a browser downloaded, until you run `xattr -d com.apple.quarantine ~/.local/bin/vena`, and Windows may ask first.

## Build

You need Blood 0.0.22, Rust 1.100 and Clang 16 or newer. The first build compiles the whole SDK and takes several minutes.

```sh
git clone https://github.com/antonsxh/vena && cd vena
./build.sh
install -Dm755 vena ~/.local/bin/vena
```

On Windows you also need the Visual Studio Build Tools and LLVM; run `build.sh` in Git Bash. CI builds and tests all the systems above on every push.

## Start

```sh
vena login @you:example.org   # asks for the password, or reads VENA_PASSWORD or standard input
vena recover                  # asks for your recovery key: unlocks old encrypted messages
vena tui
```

On a new account without a recovery key, `create-recovery` makes one and prints it once. Keep it: without it, a new device can neither read old encrypted messages nor send new ones ([why](#who-can-read-and-who-wrote-it)).

Other ways in, for servers that keep passwords to themselves:

```sh
vena login --oauth --homeserver matrix.org     # shows a code to confirm on any device, such as your phone
vena login --oauth --browser --homeserver matrix.org   # through a browser on this computer
vena login --sso --homeserver example.org      # the same, for servers with single sign-on
```

Where a server has OAuth but no codes, `--oauth` goes through the browser by itself. The browser has to run on the same computer, because it brings the answer back to a local port.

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

### Stickers and custom emoji

```sh
vena packs "Team"                             # what you can send there
vena send-sticker "Team" shipit
vena send "Team" "done :party:" --emoji party
vena react "Team" '$event' party --custom
```

These are image packs ([MSC2545](https://github.com/matrix-org/matrix-spec-proposals/pull/2545)): of the room, the spaces around it, your account, or enabled everywhere. To make some:

```sh
vena pack-create "Team" "Release cats"        # in a room, if you may change its settings
vena pack-add "Release cats" shipit cat.png
vena pack-add user wave wave.png              # in your account's own pack
vena pack-enable "Release cats"               # offer it in all your rooms; --stop ends that
```

Images in packs are not encrypted, so the server can see them, and see which are in use. Vena writes room packs under the name the specification settled on, and reads and updates the older `im.ponies` ones of other clients. Clients that know only the older name do not see packs made here. In messages, custom emoji are shown as `:name:`, not drawn.

### MCP

```sh
claude mcp add matrix -- vena mcp
```

| Option | Effect |
|---|---|
| `--read-only` | Offers only tools that change nothing |
| `--room ROOM` | Allows only this room; repeatable |
| `--files FOLDER` | Offers `send_file`, `download`, `set_avatar` and `pack_add`, inside this folder only |
| `--verified-only` | Leaves out every message whose sender is not proven, and says how many in `left_out`. That includes everything in rooms without encryption, and reactions, which Matrix never encrypts |

Logging in, logging out, recovery keys, verification and the choice of who gets keys are never offered as tools, and files only with `--files`. Messages are written by other people, so an agent that reads them can be lied to: the server tells the agent to treat them as information, but that is advice to a model and not a barrier. Use the options above to limit what a fooled agent could do.

## Over HTTP

`vena serve` lets other programs use encrypted rooms without encrypting anything themselves:

```sh
vena serve --room "Alerts"        # http://127.0.0.1:8420, for this room only

curl http://127.0.0.1:8420/v1/send \
  -H "Authorization: Bearer $(cat ~/.local/share/vena/serve.token)" \
  -H "Content-Type: application/json" \
  -d '{"room": "Alerts", "body": "**Disk full** on db1"}'
```

| | |
|---|---|
| `POST /v1/OPERATION` | Any operation that MCP offers, with the same arguments as JSON. The answer is the operation's data, or `{"error": {"code", "message", ...}}` with a fitting status |
| `GET /v1/events` | Live events as Server-Sent Events, for all rooms allowed or one: `?room=!id:server`. With several accounts, `?account=NAME` picks one |
| `GET /v1/openapi.json` | All of it as OpenAPI 3.1, for generating clients |
| `POST /mcp` | MCP over HTTP (Streamable HTTP), for agents on the same terms as `vena mcp` |

- **Limits** are those of `vena mcp`: `--read-only`, `--room`, `--files`, `--verified-only`, each for the account it follows. Logging in, recovery keys and verification are never offered.
- **The token** is made the first time and kept in `serve.token` in the account's folder, readable only by you, or comes from `VENA_SERVE_TOKEN` (16 characters or more). Every request needs it, also from this computer. Whoever has it can do everything the limits leave open: read the allowed rooms and write in your name. Delete the file and restart to change it.
- **Only this computer** can connect, unless `--listen 0.0.0.0:8420` says otherwise. Requests for another host name are refused, so name the ones you use: `--host vena` for a container called `vena`, `--host matrix.example.org` behind a proxy.
- **There is no HTTPS** in Vena. For access from outside, put a proxy such as Caddy or nginx in front of it; without one, the token and your messages cross the network readable.
- Bodies may have 1 MiB, and 128 event streams and `wait` calls can be open at once. A stream that falls 1024 events behind is closed; connect again and read `messages`.

Of the MCP transport, sessions, streams started by the server and batches are left out: Vena answers each message with one JSON document, which the specification allows. It is tested with requests written for the purpose, not with every client.

## In the terminal

Up and Down choose a room, and Enter with nothing typed opens it. Tab picks a message, and then one key does the rest:

| Key | | Key | |
|---|---|---|---|
| `r` | reply | `t` | open its thread |
| `a` | react | `s` | save its file |
| `u` | take your reaction back | `p` / `P` | pin / unpin |
| `e` | edit, if it is yours | `d` `d` | delete for everyone |
| `1`-`9` | vote in a poll | `x` | end your poll |
| `v` | view its picture large | | |

<p align="center">
  <img src="assets/tui-picture.svg" alt="A photo of a sunset in the vena TUI, drawn with colored blocks" width="760">
</p>

- **Spaces:** Shift-Tab goes through them. `/space` looks inside one: rooms you have not joined are there too, Enter joins or opens them, and spaces inside spaces open the same way.
- **Threads and pins:** `/threads` and `/pins` list them. Esc always goes one step back.
- **Pictures** appear in the conversation: in full resolution in Kitty and Ghostty, as colored blocks in any other terminal with true color. `v` opens one large, and in terminals with Sixel (foot, WezTerm, iTerm2, Konsole, Windows Terminal) that is in full resolution too. `--no-images` leaves them out.
- **Stickers and custom emoji:** stickers are shown as pictures. `/sticker` lists those you can send, and Ctrl-G puts a custom emoji into your text or reaction; type to search in either.
- **Polls:** `/poll Lunch? | Soup | Salad` asks, and digits vote.
- **Notifications** follow your account's push rules and go to the terminal, which passes them to the desktop if it can and rings its bell if not. `--no-notify` turns them off.
- **German** is spoken where the locale is German; `--lang en` or `--lang de` decides otherwise. Details of an error and names that Vena makes up for rooms without one stay English, and so does everything outside the TUI.
- `/help` lists the commands, among them `/verify`, `/devices`, `/profile` and `/ban`.

## Verifying devices

```sh
vena devices            # yours, and which of them are verified
vena verify             # compare emoji with your other device
vena verify @friend:example.org
vena verify --wait      # the other side starts
vena verify --qr        # show a QR code for the other device to scan
vena verify --scan      # read the other device's QR code from a screenshot
vena sign-out --device ABCDEFGHIJ
```

It works in the TUI as well, with `/verify`. Agents cannot do it: whoever says the emoji match vouches for it.

## Who can read, and who wrote it

Vena shares message keys only with devices that their owner has verified (cross-signing, [MSC4153](https://github.com/matrix-org/matrix-spec-proposals/pull/4153)). So a fresh login has to be verified before it can send encrypted messages; until then sending fails with `device_not_verified`:

- `vena recover` with the recovery key, or `vena verify` with another device of yours.
- The very first device of an account is verified from the start.
- With neither key nor device, `vena create-recovery --reset` starts a new identity. Others see that yours changed, and old encrypted messages stay locked.
- `vena key-sharing all` sends regardless and shares keys with every device, also ones nobody vouches for. `vena key-sharing signed` goes back.

A message in an encrypted room that cannot be traced to a verified device of its sender is shown, but marked: in the TUI and in `--human` output with a warning before the text, in JSON with

```json
"unverified": { "code": "unsigned_device", "warning": "Sent from a device that its owner has not verified. Someone else may be writing." }
```

| `code` | |
|---|---|
| `unsigned_device`, `unknown_device` | The device is not verified by its owner, or not known (any more) |
| `identity_changed` | The sender has another encryption identity than before. After checking with them, `vena trust @user:server` accepts it |
| `not_encrypted` | It came without encryption, so the server could have written it |
| `wrong_sender` | The device belongs to somebody else |
| `unproven` | Its key came from the key backup or was passed on. Usual for old messages after `recover`, and only a small mark in the TUI |

An edit counts like a message. Reactions, room names and topics are never encrypted in Matrix and carry no mark. Live events have `proven` on each of them: false for whatever would be marked, for reactions, and for everything in rooms without encryption.

## Several accounts

```sh
vena --account work login @me:work.example   # beside the main account
vena --account work rooms                    # any command, as that account
vena accounts                                # which there are
vena tui --account default --account work    # both in one window; Ctrl-O changes between them
```

`default` is the main account, the one you use without `--account`. `NAME=FOLDER` names one that is kept elsewhere, such as in a folder you used with `--home`.

`vena mcp` and `vena serve` can serve several, too. Every tool then needs an `account`, every answer names the one it is from, and limits hold for the account they follow:

```sh
claude mcp add matrix -- vena mcp --account default --read-only --account work --room "#builds:work.example"
```

An option before the first of several accounts is refused, because it could be meant for any. An account without options has no limits, so check the summary that the server writes to standard error when it starts.

## Several processes

The encryption keys can have only one writer. The first `vena` process that needs the account opens it and serves the others through a socket in the data folder (a named pipe on Windows); when it exits, the next one takes over. So the TUI, an MCP server and any number of commands work side by side.

## Where things are

The account lives in `~/.local/share/vena`, on Windows in `%LOCALAPPDATA%\vena` (or `--home`, or `VENA_HOME`), and further accounts in `accounts/NAME` inside it, readable only by you. The databases are encrypted, but their key and the access token are in `session.json` next to them: whoever can read your files can read your messages.

| | |
|---|---|
| `src/spec.blood` | The operations. Command line, help, `schema` and MCP tools are all read from here |
| `src/main.blood`, `src/mcp.blood`, `src/serve.blood`, `src/tui.blood` | The four ways in |
| `src/words.blood`, `src/shown.blood` | The two languages, and messages in words |
| `src/accounts.blood`, `src/desk.blood` | Several accounts, and how the TUI holds them |
| `src/bridge.blood`, `rust/src/lib.rs` | The two sides of the C interface: JSON in, JSON out |
| `rust/src/ops.rs`, `rust/src/verify.rs` | What each operation does |
| `rust/src/packs.rs` | Stickers and custom emoji |
| `rust/src/trust.rs` | Who wrote a message, and how sure that is |
| `rust/src/serve.rs` | Sockets, token and limits of `vena serve` |
| `rust/src/host.rs` | Sharing one account between processes |
| `rust/src/platform.rs` | What differs between Linux, macOS and Windows |

## Tests

```sh
./build.sh test   # unit tests
tests/smoke.py vena   # the built program, without a server
tests/e2e.sh      # everything else, against a Synapse it starts itself (pip install matrix-synapse)
tests/oauth.sh    # logging in with OAuth; needs PostgreSQL and Matrix Authentication Service
```

Single sign-on is tested with a stub of a CAS provider behind a real Synapse, not with a commercial one.

All of them run on every push; on Windows, where Synapse does not run, only the first two. `tests/e2e.py` runs single tests against a homeserver of your choice.

## Good to know

- **Sliding sync** is used where the server has it, which makes logging in to a large account fast. Other servers get the classic sync, and so does `login --classic-sync`.
- **No calls.** Vena is for text, and stays that way.

Blood is pre-alpha, and so is this. The compiler version is pinned in `package.blood`.

## Licence

[MIT](LICENSE). The libraries it links keep their own licences: mostly MIT and Apache 2.0, a few MPL 2.0.
