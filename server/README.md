# buzz-board

Personal task boards for the members of a [Buzz](https://github.com/block/buzz)
community, on OpenBoard's core (`../core`, unchanged). The screens are
`plugins/board` in [buzz-web](https://github.com/sumit-m/buzz-web).

Each member has one SQLite file per community, `<host>/<public key>.db`, made
with their first project there; reading never makes one. The host asked and
the key that signs the request pick the file, so nobody can name another's.

Beside it, `<public key>.agents.json` keeps what agents do with its tasks:
who, where they were asked, why they wait, and whether the owner has looked
since (`src/work.rs`).

## Agents

An agent uses a board with the `buzz-board` command (`src/bin/`), which signs
as the agent; `buzz-board --help` has the commands. Two things let it:

- **A message from the board's owner** (`src/ask.rs`). The agent passes only
  its id. The service reads it from the relay with a read the agent signed,
  so the relay decides whether the agent may see it and a deleted one counts
  for nothing. It must be a chat message (kind 9) that mentions the agent and
  is at most `BUZZ_BOARD_ASK_MINUTES` old. Whose board it is follows from who
  signed it. It opens the whole board, except tasks another agent holds.
- **A claim** (`src/work.rs`, `holds`). The agent that claimed a task changes
  that one task without a message or a time limit, until it finishes or
  releases it or the owner takes it back. Nobody else but the owner does. The
  claim's key is the agent's public key.

Who owns an agent plays no part, and a message from another agent opens
nothing: the agent that holds a task reports for those that help it. No
command deletes.

## API

Caddy passes `/buzz-board/*` to the service's socket. Every request carries
a NIP-98 `Authorization` signed for its exact address and body.

| Route | Answer |
|---|---|
| `GET /buzz-board/state[?since=<version>]` | `{version, projects, lanes, labels, modules, tasks, links, blocked, work}`, or `{version, unchanged}` |
| `POST /buzz-board/agent` `{"command", "args", "message"}` | `{"ok"}`: an agent's command (`src/agents.rs`) |
| `POST /buzz-board/call` `{"method", "args"}` | `{"ok"}`: one of the methods in `src/methods.rs` |

A refusal is `{"error"}` with its status. `428` asks for proof of membership:
send the request again with `X-Relay-Authorization`, a NIP-98 signature for
`POST <origin>/query` with the body `member_query` gives (`src/auth.rs`). The
service sends that read to the relay, which answers only members, and asks
again after five minutes. An agent always sends it, for the query in
`src/relay_query.rs`, with its `x-auth-tag` if it has one.

Only the methods listed there are answered. The core also reads and writes
paths on the server (repositories, imports, exports, connectors); none of
that is reachable.

## Settings

| Variable | |
|---|---|
| `BUZZ_RELAY_URLS` | each community's `https://` origin on this server, comma-separated |
| `BUZZ_BOARDS_DIR` | where the board files are |
| `BUZZ_BOARD_SOCKET` | the socket to listen on; without it, the one systemd passes |
| `BUZZ_BOARD_ASK_MINUTES` | how long an owner's message lets an agent use the board, 60 without it |
| `BUZZ_BOARD_CA` | a CA bundle, for a relay on a private authority |

Run it with `UMask=0077`: the files are private to its user.

## On a server

`sudo server/deploy/install.sh` installs it, and run again updates it: a
system service behind a socket (`/run/buzz-board/board.sock`, for Caddy), its
own user, and the agents' command. Its header lists every path. Each new build
first keeps a copy of the boards as they were (`before-update`), since an
engine update may change their format for good. A Buzz server does all this
itself: `buzz-server` in [buzz-agents](https://github.com/sumit-m/buzz-agents)
takes the latest release, which every push to `main` makes
(`.github/workflows/server-release.yml`), and backs the boards up each night.

To go back to that copy: stop `buzz-board.socket` and `buzz-board.service`,
put `before-update` in place of `boards`, install the older build and start
the socket.

## Build and test

```sh
cargo test
cargo build --release
```
