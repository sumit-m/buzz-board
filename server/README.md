# buzz-board

Personal task boards for the members of a [Buzz](https://github.com/block/buzz)
community, on OpenBoard's core (`../core`, unchanged). The screens are
`plugins/board` in [buzz-web](https://github.com/sumit-m/buzz-web).

Each member has one SQLite file per community, `<host>/<public key>.db`, made
with their first project there; reading never makes one. The host asked and
the key that signs the request pick the file, so nobody can name another's.

Beside it, `<public key>.reasons.json` keeps why an agent waits for the
owner, by task id, until it no longer does (`src/reasons.rs`).

## API

Caddy passes `/buzz-board/*` to the service's socket. Every request carries
a NIP-98 `Authorization` signed for its exact address and body.

| Route | Answer |
|---|---|
| `GET /buzz-board/state[?since=<version>]` | `{version, projects, lanes, labels, modules, tasks, links, blocked, reasons}`, or `{version, unchanged}` |
| `POST /buzz-board/call` `{"method", "args"}` | `{"ok"}`: one of the methods in `src/methods.rs` |

A refusal is `{"error"}` with its status. `428` asks for proof of membership:
send the request again with `X-Relay-Authorization`, a NIP-98 signature for
`POST <origin>/query` with the body `member_query` gives (`src/auth.rs`). The
service sends that read to the relay, which answers only members, and asks
again after five minutes.

Only the methods listed there are answered. The core also reads and writes
paths on the server (repositories, imports, exports, connectors); none of
that is reachable.

## Settings

| Variable | |
|---|---|
| `BUZZ_RELAY_URLS` | each community's `https://` origin on this server, comma-separated |
| `BUZZ_BOARDS_DIR` | where the board files are |
| `BUZZ_BOARD_SOCKET` | the socket to listen on; without it, the one systemd passes |
| `BUZZ_BOARD_CA` | a CA bundle, for a relay on a private authority |

Run it with `UMask=0077`: the files are private to its user.

## Build and test

```sh
cargo test
cargo build --release
```
