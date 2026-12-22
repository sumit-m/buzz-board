//! The HTTP API Caddy routes `/buzz-board/` to. The community asked and the
//! signer's key pick the board, so nobody can name another's; an agent's is
//! picked by the message that asked it.
//!
//!   GET  /buzz-board/state[?since=<version>]  everything on the signer's board,
//!        or `{"version", "unchanged": true}`
//!   POST /buzz-board/call  `{"method", "args"}` -> `{"ok"}` (methods.rs)
//!   POST /buzz-board/agent `{"command", "args", "message"}` -> `{"ok"}`: an
//!        agent, on the board of who wrote that message (agents.rs)

use std::convert::Infallible;
use std::os::fd::FromRawFd;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Bytes};
use hyper::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE,
    AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, HeaderValue, ORIGIN, VARY,
};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use openboard_core::{CoreError, ProjectStore};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::UnixListener;
use tracing::{info, warn};

use crate::agents::{self, OnTask, forbid};
use crate::ask::Caller;
use crate::auth::{ATTESTATION_HEADER, MEMBER_HEADER, Members, Relay, RelayRead, signer};
use crate::boards::{Board, BoardId, Boards};
use crate::config::{Config, origin_host};
use crate::methods::{self, Failure};
use crate::relay_query::agent_query;
use crate::work::{Works, holds};

const PREFIX: &str = "/buzz-board/";
const MAX_BODY: usize = 1024 * 1024;

pub struct Refusal(pub StatusCode, pub String);

impl Refusal {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self(status, message.into())
    }
}

impl From<CoreError> for Refusal {
    fn from(error: CoreError) -> Self {
        match error {
            CoreError::NotFound { .. } => Self::new(StatusCode::NOT_FOUND, "It is no longer on the board"),
            CoreError::InvalidInput { message } | CoreError::Import { message } => {
                Self::new(StatusCode::CONFLICT, message)
            }
            CoreError::Storage { message } => {
                warn!("storage: {message}");
                Self::new(StatusCode::INTERNAL_SERVER_ERROR, "The board could not be read or saved")
            }
        }
    }
}

impl From<Failure> for Refusal {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::BadCall(message) => Self::new(StatusCode::BAD_REQUEST, message),
            Failure::Core(error) => error.into(),
        }
    }
}

pub struct Service {
    config: Config,
    relay: Relay,
    members: Members,
    boards: Boards,
}

#[derive(Deserialize)]
struct Call {
    method: String,
    #[serde(default)]
    args: Value,
}

#[derive(Deserialize)]
struct AgentCall {
    command: String,
    #[serde(default)]
    args: Value,
    /// The id of the message that asked the agent.
    message: Option<String>,
}

impl Service {
    pub fn new(config: Config) -> Result<Self> {
        Ok(Self {
            relay: Relay::new(&config)?,
            members: Members::default(),
            boards: Boards::new(config.boards.clone()),
            config,
        })
    }

    pub async fn handle<B>(self: &Arc<Self>, request: Request<B>) -> Response<Full<Bytes>>
    where
        B: Body<Data = Bytes> + Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        // A page switches community in place, so a page of one community here
        // calls another's: those origins get CORS.
        let origin = request
            .headers()
            .get(ORIGIN)
            .filter(|origin| self.config.origins.iter().any(|known| known.as_bytes() == origin.as_bytes()))
            .cloned();
        let mut response = if request.method() == Method::OPTIONS {
            preflight()
        } else {
            match self.respond(request).await {
                Ok(value) => reply(StatusCode::OK, &value),
                Err(Refusal(status, message)) => reply(status, &json!({ "error": message })),
            }
        };
        let headers = response.headers_mut();
        headers.insert(VARY, HeaderValue::from_static("origin"));
        if let Some(origin) = origin {
            headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        }
        response
    }

    async fn respond<B>(self: &Arc<Self>, request: Request<B>) -> Result<Value, Refusal>
    where
        B: Body<Data = Bytes> + Send,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let header = |name: &str| {
            request.headers().get(name).and_then(|value| value.to_str().ok()).unwrap_or_default().to_string()
        };
        let host = header(HOST.as_str());
        let authorization = header(AUTHORIZATION.as_str());
        let token = Some(header(MEMBER_HEADER)).filter(|token| !token.is_empty());
        let attestation = header(ATTESTATION_HEADER);
        let origin = self
            .config
            .origin_for(&host)
            .ok_or_else(|| Refusal::new(StatusCode::MISDIRECTED_REQUEST, "No such community on this server"))?
            .to_string();
        let method = request.method().clone();
        let target = request.uri().path_and_query().map(ToString::to_string).unwrap_or_default();
        let body = Limited::new(request.into_body(), MAX_BODY)
            .collect()
            .await
            .map_err(|_| Refusal::new(StatusCode::PAYLOAD_TOO_LARGE, "The request is too large"))?
            .to_bytes();

        let signer = signer(&format!("{origin}{target}"), &method, &authorization, &body)?;
        let community = origin_host(&origin).to_string();
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let route = path.strip_prefix(PREFIX);
        let service = self.clone();
        if (&method, route) == (&Method::POST, Some("agent")) {
            let call: AgentCall = serde_json::from_slice(&body)
                .map_err(|error| Refusal::new(StatusCode::BAD_REQUEST, error.to_string()))?;
            let message = call.message.as_deref();
            if message
                .is_some_and(|id| id.len() != 64 || !id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
            {
                return Err(Refusal::new(StatusCode::BAD_REQUEST, "A message's id is 64 lowercase hex digits"));
            }
            let token =
                token.ok_or_else(|| Refusal::new(StatusCode::PRECONDITION_REQUIRED, "Sign the relay read too"))?;
            let query = agent_query(&signer, message);
            let attestation = Some(attestation.as_str()).filter(|tag| !tag.is_empty());
            let read = RelayRead { origin: &origin, signer: &signer, query, token: &token, attestation };
            let answer = self.relay.read(read).await?;
            let caller = Caller::new(signer, message, &answer, self.config.ask_for);
            return blocking(move || service.agent(&community, &caller, &call.command, call.args)).await;
        }
        self.members.check(&self.relay, &origin, &signer, token.as_deref()).await?;

        let id = BoardId { community, owner: signer };
        let work: Box<dyn FnOnce() -> Result<Value, Refusal> + Send> = match (&method, route) {
            (&Method::GET, Some("state")) => {
                let since = query.strip_prefix("since=").map(str::to_string);
                Box::new(move || service.state(&id, since.as_deref()))
            }
            (&Method::POST, Some("call")) => {
                let call = serde_json::from_slice::<Call>(&body)
                    .map_err(|error| Refusal::new(StatusCode::BAD_REQUEST, error.to_string()))?;
                Box::new(move || service.call(&id, call))
            }
            _ => return Err(Refusal::new(StatusCode::NOT_FOUND, "No such route")),
        };
        blocking(work).await
    }

    fn state(&self, id: &BoardId, since: Option<&str>) -> Result<Value, Refusal> {
        let Some(board) = self.boards.board(id, false)? else {
            return Ok(versioned("none".into(), methods::empty_state()));
        };
        let store = board.store();
        let version = self.boards.version(&board, &store)?;
        if since == Some(version.as_str()) {
            return Ok(json!({ "version": version, "unchanged": true }));
        }
        let mut state = methods::state(&store)?;
        state["work"] = json!(board.work.read().unwrap_or_else(|error| {
            warn!("{error}");
            Works::new()
        }));
        Ok(versioned(version, state))
    }

    fn call(&self, id: &BoardId, Call { method, args }: Call) -> Result<Value, Refusal> {
        let board = match self.boards.board(id, false)? {
            Some(board) => board,
            None => {
                // Refused here what the new board would refuse, so no empty
                // file is left behind.
                let answer = methods::call(&*Boards::blank()?, &method, args.clone())?;
                if method != "create_project" {
                    return Ok(json!({ "ok": answer }));
                }
                self.boards
                    .board(id, true)?
                    .ok_or_else(|| Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, "The board could not be made"))?
            }
        };
        let store = board.store();
        if method == "mark_seen" {
            let Seen { id } = methods::args(args)?;
            board.work.update(&store, |works| {
                if let Some(work) = works.get_mut(&id) {
                    work.seen = true;
                }
            })?;
            self.boards.changed(&board);
            return Ok(json!({ "ok": null }));
        }
        let answer = methods::call(&store, &method, args);
        // A call of several steps may have saved some before it failed.
        if !methods::is_read(&method) {
            self.changed(&board, &store);
        }
        Ok(json!({ "ok": answer? }))
    }

    fn changed(&self, board: &Board, store: &ProjectStore) {
        self.boards.changed(board);
        // The change is saved by now, whatever becomes of an agent's old wait.
        if let Err(error) = board.work.update(store, |_| {}) {
            warn!("{error}");
        }
    }

    fn agent(&self, community: &str, caller: &Caller, command: &str, args: Value) -> Result<Value, Refusal> {
        let answer = match (command, OnTask::named(command)) {
            ("held", _) => self.held(community, caller)?,
            ("tasks" | "add", _) => {
                let ask = caller.fresh().map_err(forbid)?;
                let id = BoardId { community: community.to_string(), owner: ask.owner.clone() };
                let board = self.boards.board(&id, false)?.ok_or_else(no_board)?;
                let store = board.store_for(&caller.name);
                if command == "tasks" {
                    agents::list(&store, args)?
                } else {
                    let added = agents::add(&store, args);
                    self.changed(&board, &store);
                    added?
                }
            }
            (_, Some(command)) => {
                let Named { task: name } = methods::args(args.clone())?;
                let id = self.board_of(community, caller, &name)?;
                let board = self.boards.board(&id, false)?.ok_or_else(no_board)?;
                let store = board.store_for(&caller.name);
                let ask = caller.fresh().ok().filter(|ask| ask.owner == id.owner);
                // Looked up again: the board was free since `board_of`.
                let task = agents::find(&store, &name)?.filter(|task| ask.is_some() || holds(task, &caller.key));
                let task = task.ok_or_else(|| forbid(format!("You no longer hold {name}.")))?;
                let answer = agents::on_task(&board, &store, caller, ask, task, command, args);
                self.changed(&board, &store);
                answer?
            }
            _ => return Err(Refusal::new(StatusCode::BAD_REQUEST, format!("Unknown command '{command}'"))),
        };
        Ok(json!({ "ok": answer }))
    }

    /// The board `name` is on for `caller`: where it holds that task, or the
    /// one it was asked to use.
    fn board_of(&self, community: &str, caller: &Caller, name: &str) -> Result<BoardId, Refusal> {
        let mut holding = Vec::new();
        for id in self.boards.worked_on_by(community, &caller.key)? {
            let Some(board) = self.boards.board(&id, false)? else { continue };
            if agents::find(&board.store(), name)?.is_some_and(|task| holds(&task, &caller.key)) {
                holding.push(id);
            }
        }
        // An old message still says whose board a held task is on.
        let author = caller.ask.as_ref().ok().map(|ask| &ask.owner);
        if let Some(at) = holding.iter().position(|id| Some(&id.owner) == author) {
            return Ok(holding.swap_remove(at));
        }
        match caller.fresh() {
            Ok(ask) => {
                let id = BoardId { community: community.to_string(), owner: ask.owner.clone() };
                let board = self.boards.board(&id, false)?;
                let found = board.as_ref().map(|board| agents::find(&board.store(), name)).transpose()?.flatten();
                match (found, holding.pop()) {
                    (Some(_), _) => Ok(id),
                    // Asked by someone else meanwhile, such as a helper.
                    (None, Some(held)) if holding.is_empty() => Ok(held),
                    _ if board.is_none() => Err(no_board()),
                    _ => Err(Refusal::new(StatusCode::NOT_FOUND, format!("The board has no {name}."))),
                }
            }
            Err(why) => match holding.pop() {
                Some(held) if holding.is_empty() => Ok(held),
                Some(_) => Err(forbid(format!(
                    "You hold a {name} on more than one board. Pass --message with a message of the owner you mean."
                ))),
                None => Err(forbid(format!("You don't hold {name}. {why}"))),
            },
        }
    }

    /// What `caller` holds, on every board.
    fn held(&self, community: &str, caller: &Caller) -> Result<Value, Refusal> {
        let mut held = Vec::new();
        for id in self.boards.worked_on_by(community, &caller.key)? {
            let Some(board) = self.boards.board(&id, false)? else { continue };
            let store = board.store();
            for (task_id, work) in board.work.read()? {
                let Some(task) = store.task(task_id)?.filter(|task| holds(task, &caller.key)) else { continue };
                held.push(json!({
                    "task": agents::display(&store, &task)?,
                    "title": task.title,
                    "waiting_for_owner": work.reason,
                    "waiting_on": work.helper,
                    "owner": id.owner,
                    "asked_in": { "channel": work.channel, "message": work.message },
                }));
            }
        }
        Ok(json!(held))
    }
}

#[derive(Deserialize)]
struct Seen {
    id: String,
}

#[derive(Deserialize)]
struct Named {
    task: String,
}

fn no_board() -> Refusal {
    Refusal::new(
        StatusCode::NOT_FOUND,
        "The author of that message has no board here. Only a board's owner can ask you to use it.",
    )
}

async fn blocking(work: impl FnOnce() -> Result<Value, Refusal> + Send + 'static) -> Result<Value, Refusal> {
    tokio::task::spawn_blocking(work).await.map_err(|error| {
        warn!("a call stopped: {error}");
        Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, "The board could not be read or saved")
    })?
}

fn versioned(version: String, mut state: Value) -> Value {
    state["version"] = json!(version);
    state
}

fn reply(status: StatusCode, value: &Value) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(value.to_string())));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn preflight() -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::NO_CONTENT;
    let headers = response.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST"));
    headers.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("authorization, content-type, x-relay-authorization"),
    );
    headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    response
}

pub fn listener(socket: Option<&Path>) -> Result<UnixListener> {
    if let Some(path) = socket {
        let _ = std::fs::remove_file(path);
        return UnixListener::bind(path).with_context(|| format!("binding {}", path.display()));
    }
    ensure!(
        std::env::var("LISTEN_FDS").as_deref() == Ok("1"),
        "no socket from systemd (LISTEN_FDS); set BUZZ_BOARD_SOCKET"
    );
    // SAFETY: systemd passes exactly one listening socket as fd 3.
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(3) };
    listener.set_nonblocking(true)?;
    Ok(UnixListener::from_std(listener)?)
}

pub async fn serve(listener: UnixListener, service: Arc<Service>) -> Result<()> {
    info!("listening");
    loop {
        let (stream, _) = listener.accept().await?;
        let service = service.clone();
        tokio::spawn(async move {
            let answer = hyper::service::service_fn(move |request| {
                let service = service.clone();
                async move { Ok::<_, Infallible>(service.handle(request).await) }
            });
            if let Err(error) =
                hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), answer).await
            {
                warn!("connection: {error}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use nostr::filter::MatchEventOptions;
    use nostr::hashes::Hash;
    use nostr::hashes::sha256::Hash as Sha256;
    use nostr::nips::nip98::HttpData;
    use nostr::{Event, EventBuilder, Filter, Keys, Kind, Tag, Timestamp, Url};

    use super::*;
    use crate::auth::member_query;

    const ORIGIN: &str = "https://board.example";

    struct Fixture {
        service: Arc<Service>,
        boards: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let boards = tempfile::tempdir().unwrap();
            let config = Config {
                origins: vec![ORIGIN.into(), "https://second.example".into()],
                boards: boards.path().to_path_buf(),
                socket: None,
                ca: None,
                ask_for: Duration::from_secs(3600),
            };
            Self { service: Arc::new(Service::new(config).unwrap()), boards }
        }

        fn member(&self) -> Keys {
            let keys = Keys::generate();
            self.service.members.remember(format!("{ORIGIN} {}", keys.public_key().to_hex()));
            keys
        }

        async fn ask(&self, request: Request<Full<Bytes>>) -> (StatusCode, Value) {
            let response = self.service.handle(request).await;
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            (status, serde_json::from_slice(&body).unwrap())
        }

        async fn state(&self, keys: &Keys, query: &str) -> Value {
            let (status, state) = self.ask(signed(keys, "GET", &format!("/buzz-board/state{query}"), "").await).await;
            assert_eq!(status, StatusCode::OK, "{state}");
            state
        }

        async fn call(&self, keys: &Keys, method: &str, args: Value) -> (StatusCode, Value) {
            let body = json!({ "method": method, "args": args }).to_string();
            self.ask(signed(keys, "POST", "/buzz-board/call", &body).await).await
        }

        async fn ok(&self, keys: &Keys, method: &str, args: Value) -> Value {
            let (status, answer) = self.call(keys, method, args).await;
            assert_eq!(status, StatusCode::OK, "{method}: {answer}");
            answer["ok"].clone()
        }

        fn files(&self) -> usize {
            std::fs::read_dir(self.boards.path()).unwrap().count()
        }
    }

    async fn authorization(keys: &Keys, method: &str, url: &str, body: &str) -> String {
        let mut data = HttpData::new(Url::parse(url).unwrap(), method.parse().unwrap());
        if method == "POST" {
            data = data.payload(Sha256::hash(body.as_bytes()));
        }
        data.to_authorization(keys).await.unwrap()
    }

    async fn signed(keys: &Keys, method: &str, target: &str, body: &str) -> Request<Full<Bytes>> {
        Request::builder()
            .method(method)
            .uri(target)
            .header(HOST, "board.example")
            .header(AUTHORIZATION, authorization(keys, method, &format!("{ORIGIN}{target}"), body).await)
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap()
    }

    #[tokio::test]
    async fn a_board_is_its_owners_alone_and_made_with_the_first_project() {
        let fixture = Fixture::new();
        let (owner, other) = (fixture.member(), fixture.member());

        assert_eq!(fixture.state(&owner, "").await["projects"], json!([]));
        assert_eq!(fixture.ok(&owner, "suggest_project_key", json!({ "name": "Personal website" })).await, "PW");
        assert_eq!(fixture.call(&owner, "create_project", json!({ "name": " " })).await.0, StatusCode::CONFLICT);
        assert_eq!(fixture.files(), 0);

        let project = fixture.ok(&owner, "create_project", json!({ "name": "Website", "key": "WEB" })).await;
        let state = fixture.state(&owner, "").await;
        let lanes: Vec<_> = state["lanes"].as_array().unwrap().iter().map(|lane| lane["name"].clone()).collect();
        assert_eq!(lanes, ["Backlog", "To do", "In progress", "Done"]);

        assert_eq!(fixture.state(&other, "").await["projects"], json!([]));
        let theirs = json!({ "id": project["id"] });
        assert_eq!(fixture.call(&other, "delete_project", theirs.clone()).await.0, StatusCode::NOT_FOUND);
        fixture.ok(&other, "create_project", json!({ "name": "Other" })).await;
        assert_eq!(fixture.call(&other, "delete_project", theirs).await.0, StatusCode::NOT_FOUND);
        assert_eq!(fixture.state(&owner, "").await["projects"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn only_a_members_own_signature_is_answered() {
        let fixture = Fixture::new();
        let (member, stranger) = (fixture.member(), Keys::generate());
        let path = "/buzz-board/state";

        assert_eq!(fixture.ask(signed(&stranger, "GET", path, "").await).await.0, StatusCode::PRECONDITION_REQUIRED);
        let mut borrowed = signed(&stranger, "GET", path, "").await;
        let query = member_query(&stranger.public_key().to_hex());
        let token = authorization(&member, "POST", &format!("{ORIGIN}/query"), &query).await;
        borrowed.headers_mut().insert(MEMBER_HEADER, token.parse().unwrap());
        assert_eq!(fixture.ask(borrowed).await.0, StatusCode::UNAUTHORIZED);

        let mut unsigned = signed(&member, "GET", path, "").await;
        unsigned.headers_mut().remove(AUTHORIZATION);
        assert_eq!(fixture.ask(unsigned).await.0, StatusCode::UNAUTHORIZED);
        let mut elsewhere = signed(&member, "GET", path, "").await;
        elsewhere.headers_mut().insert(HOST, HeaderValue::from_static("other.example"));
        assert_eq!(fixture.ask(elsewhere).await.0, StatusCode::MISDIRECTED_REQUEST);
        let mut altered = signed(&member, "POST", "/buzz-board/call", r#"{"method":"a"}"#).await;
        *altered.body_mut() = Full::new(Bytes::from(r#"{"method":"b"}"#));
        assert_eq!(fixture.ask(altered).await.0, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn what_reaches_the_servers_files_is_not_answered() {
        let fixture = Fixture::new();
        let owner = fixture.member();
        let project = fixture.ok(&owner, "create_project", json!({ "name": "Website" })).await;
        let everything = [
            ("save_project_settings", json!({ "project": project, "repository": "/etc" })),
            ("import_json", json!({ "json": "{}", "mode": "replace" })),
            ("export_json", Value::Null),
            ("connector_state", json!({ "connector": "github" })),
            ("restore_change", json!({ "change": "e1" })),
            ("claim_task", json!({ "id": "x", "agent": "claude", "force": true })),
        ];
        for (method, args) in everything {
            assert_eq!(fixture.call(&owner, method, args).await.0, StatusCode::BAD_REQUEST, "{method}");
        }
        let lane = fixture.state(&owner, "").await["lanes"][0]["id"].clone();
        let task = fixture.ok(&owner, "create_task", json!({ "lane_id": lane, "title": "Header" })).await;
        let commit = json!({ "id": task["id"], "changes": { "commit_id": "abc1234" } });
        assert_eq!(fixture.call(&owner, "update_task", commit).await.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn an_edit_changes_only_the_fields_it_names() {
        let fixture = Fixture::new();
        let owner = fixture.member();
        let project = fixture.ok(&owner, "create_project", json!({ "name": "Website", "key": "WEB" })).await;
        let id = &project["id"];
        let label =
            fixture.ok(&owner, "create_label", json!({ "project_id": id, "name": "Bug", "color": "red" })).await;
        let module = fixture.ok(&owner, "create_module", json!({ "project_id": id, "name": "Launch" })).await;
        let state = fixture.state(&owner, "").await;
        let (backlog, done) = (&state["lanes"][0]["id"], &state["lanes"][3]["id"]);
        let task = fixture
            .ok(
                &owner,
                "create_task",
                json!({ "lane_id": backlog, "title": "Header", "changes": {
                "priority": "high", "due_date": "2026-12-01", "module_id": module["id"], "label_ids": [label["id"]]
            } }),
            )
            .await;
        assert_eq!((&task["priority"], &task["label_ids"]), (&json!("high"), &json!([label["id"]])));

        let edit = json!({ "id": task["id"], "changes": { "title": "Page header", "due_date": null } });
        let edited = fixture.ok(&owner, "update_task", edit).await;
        assert_eq!((&edited["title"], &edited["due_date"]), (&json!("Page header"), &Value::Null));
        assert_eq!((&edited["priority"], &edited["module_id"]), (&json!("high"), &module["id"]));

        let to_done = json!({ "id": task["id"], "lane_id": done, "changes": { "priority": "low" } });
        let moved = fixture.ok(&owner, "move_task", to_done).await;
        assert_eq!((&moved["status"], &moved["priority"]), (&json!("done"), &json!("low")));

        let state = fixture.state(&owner, "").await;
        let since = format!("?since={}", state["version"].as_str().unwrap());
        assert_eq!(fixture.state(&owner, &since).await["unchanged"], true);
        fixture.ok(&owner, "archive_task", json!({ "id": task["id"] })).await;
        assert_eq!(fixture.state(&owner, &since).await["tasks"], json!([]));
    }

    #[tokio::test]
    async fn a_task_lands_beside_the_one_it_was_dropped_at() {
        let fixture = Fixture::new();
        let owner = fixture.member();
        fixture.ok(&owner, "create_project", json!({ "name": "Website" })).await;
        let lane = fixture.state(&owner, "").await["lanes"][1]["id"].clone();
        let mut ids = Vec::new();
        for title in ["A", "Archived", "B", "C"] {
            let task = fixture.ok(&owner, "create_task", json!({ "lane_id": lane, "title": title })).await;
            ids.push(task["id"].clone());
        }
        fixture.ok(&owner, "archive_task", json!({ "id": ids[1] })).await;
        let moves = [
            (json!({ "id": ids[3], "lane_id": lane, "before": ids[2] }), ["A", "C", "B"]),
            (json!({ "id": ids[0], "lane_id": lane, "after": ids[2] }), ["C", "B", "A"]),
            (json!({ "id": ids[2], "lane_id": lane }), ["B", "C", "A"]),
        ];
        for (to, order) in moves {
            fixture.ok(&owner, "move_task", to).await;
            let state = fixture.state(&owner, "").await;
            let titles: Vec<_> = state["tasks"].as_array().unwrap().iter().map(|task| task["title"].clone()).collect();
            assert_eq!(titles, order);
        }
    }

    #[tokio::test]
    async fn each_community_has_its_own_board_of_a_member() {
        let fixture = Fixture::new();
        let owner = fixture.member();
        let second = "https://second.example";
        fixture.service.members.remember(format!("{second} {}", owner.public_key().to_hex()));
        fixture.ok(&owner, "create_project", json!({ "name": "Website" })).await;
        let path = "/buzz-board/state";
        let mut there = signed(&owner, "GET", path, "").await;
        there.headers_mut().insert(HOST, HeaderValue::from_static("second.example"));
        let token = authorization(&owner, "GET", &format!("{second}{path}"), "").await;
        there.headers_mut().insert(AUTHORIZATION, token.parse().unwrap());
        let (status, state) = fixture.ask(there).await;
        assert_eq!((status, &state["projects"]), (StatusCode::OK, &json!([])));
        assert_eq!(fixture.state(&owner, "").await["projects"].as_array().unwrap().len(), 1);
    }
    /// A relay that answers `/query` with what it holds, and a service for it.
    struct Asked {
        fixture: Fixture,
        origin: String,
        owner: Keys,
        messages: Arc<Mutex<Vec<Event>>>,
    }

    impl Asked {
        async fn new() -> Self {
            let messages: Arc<Mutex<Vec<Event>>> = Arc::default();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let held = messages.clone();
            tokio::spawn(async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    let held = held.clone();
                    let answer = hyper::service::service_fn(move |request: Request<hyper::body::Incoming>| {
                        let held = held.clone();
                        async move {
                            let body = request.into_body().collect().await.unwrap().to_bytes();
                            let filters: Vec<Filter> = serde_json::from_slice(&body).unwrap();
                            let held = held.lock().unwrap();
                            let found = held.iter().filter(|event| {
                                filters.iter().any(|filter| filter.match_event(event, MatchEventOptions::new()))
                            });
                            let found = serde_json::to_vec(&found.collect::<Vec<_>>()).unwrap();
                            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(found))))
                        }
                    });
                    let http = hyper::server::conn::http1::Builder::new();
                    tokio::spawn(http.serve_connection(TokioIo::new(stream), answer));
                }
            });
            let boards = tempfile::tempdir().unwrap();
            let config = Config {
                origins: vec![origin.clone()],
                boards: boards.path().to_path_buf(),
                socket: None,
                ca: None,
                ask_for: Duration::from_secs(3600),
            };
            let service = Arc::new(Service::new(config).unwrap());
            let owner = Keys::generate();
            service.members.remember(format!("{origin} {}", owner.public_key().to_hex()));
            Self { fixture: Fixture { service, boards }, origin, owner, messages }
        }

        fn publish(&self, author: &Keys, kind: u16, content: &str, tags: &[[&str; 2]], minutes_ago: u64) -> String {
            let event = EventBuilder::new(Kind::from(kind), content)
                .tags(tags.iter().map(|tag| Tag::parse(tag.iter().copied()).unwrap()))
                .custom_created_at(Timestamp::from(Timestamp::now().as_secs() - minutes_ago * 60))
                .sign_with_keys(author)
                .unwrap();
            let id = event.id.to_hex();
            self.messages.lock().unwrap().push(event);
            id
        }

        fn agent(&self, name: &str) -> Keys {
            let keys = Keys::generate();
            self.publish(&keys, 0, &json!({ "name": name }).to_string(), &[], 0);
            keys
        }

        /// The owner's message to `agent`.
        fn ask(&self, agent: &Keys, minutes_ago: u64) -> String {
            let key = agent.public_key().to_hex();
            self.publish(&self.owner, 9, "please", &[["h", "channel"], ["p", &key]], minutes_ago)
        }

        async fn post(&self, keys: &Keys, route: &str, body: Value, token: Option<String>) -> (StatusCode, Value) {
            let (body, target) = (body.to_string(), format!("/buzz-board/{route}"));
            let url = format!("{}{target}", self.origin);
            let mut request = Request::builder()
                .method("POST")
                .uri(&target)
                .header(HOST, self.origin.strip_prefix("http://").unwrap())
                .header(AUTHORIZATION, authorization(keys, "POST", &url, &body).await);
            if let Some(token) = token {
                request = request.header(MEMBER_HEADER, token);
            }
            self.fixture.ask(request.body(Full::new(Bytes::from(body))).unwrap()).await
        }

        async fn owner(&self, method: &str, args: Value) -> Value {
            let (status, answer) =
                self.post(&self.owner, "call", json!({ "method": method, "args": args }), None).await;
            assert_eq!(status, StatusCode::OK, "{method}: {answer}");
            answer["ok"].clone()
        }

        async fn run(&self, agent: &Keys, message: Option<&str>, command: &str, args: Value) -> (StatusCode, Value) {
            let query = agent_query(&agent.public_key().to_hex(), message);
            let token = authorization(agent, "POST", &format!("{}/query", self.origin), &query).await;
            let body = json!({ "command": command, "args": args, "message": message });
            self.post(agent, "agent", body, Some(token)).await
        }

        async fn done(&self, agent: &Keys, message: Option<&str>, command: &str, args: Value) -> Value {
            let (status, answer) = self.run(agent, message, command, args).await;
            assert_eq!(status, StatusCode::OK, "{command}: {answer}");
            answer["ok"].clone()
        }

        async fn refused(&self, agent: &Keys, message: Option<&str>, command: &str, args: Value) {
            let (status, answer) = self.run(agent, message, command, args).await;
            assert!(status.is_client_error(), "{command}: {answer}");
        }

        /// The owner's board as its pages read it.
        fn board(&self) -> Value {
            let community = self.origin.strip_prefix("http://").unwrap().to_string();
            let id = BoardId { community, owner: self.owner.public_key().to_hex() };
            self.fixture.service.state(&id, None).unwrap_or_else(|Refusal(_, why)| panic!("{why}"))
        }

        /// Its two tasks, WEB-1 and WEB-2, by id.
        async fn with_tasks() -> (Self, [String; 2]) {
            let asked = Self::new().await;
            asked.owner("create_project", json!({ "name": "Website", "key": "WEB" })).await;
            let lane = asked.board()["lanes"][1]["id"].clone();
            let mut ids = [String::new(), String::new()];
            for id in &mut ids {
                let task = asked.owner("create_task", json!({ "lane_id": lane, "title": "Header" })).await;
                *id = task["id"].as_str().unwrap().to_string();
            }
            (asked, ids)
        }
    }

    fn web(number: u8) -> Value {
        json!({ "task": format!("WEB-{number}") })
    }

    #[tokio::test]
    async fn an_agent_uses_a_board_only_when_its_owner_just_asked_it_to() {
        let (asked, _) = Asked::with_tasks().await;
        let (opus, sonnet) = (asked.agent("Opus"), asked.agent("Sonnet"));
        let fresh = asked.ask(&opus, 1);
        let listed = asked.done(&opus, Some(&fresh), "tasks", json!({})).await;
        assert_eq!(listed["projects"][0]["tasks"][0]["task"], "WEB-1");
        let new = json!({ "project": "web", "title": "Footer", "lane": "To do", "priority": "high" });
        assert_eq!(asked.done(&opus, Some(&fresh), "add", new.clone()).await["task"], "WEB-3");

        let old = asked.ask(&opus, 61);
        let to_sonnet = asked.ask(&sonnet, 1);
        let opus_key = opus.public_key().to_hex();
        let by_an_agent = asked.publish(&sonnet, 9, "please", &[["h", "channel"], ["p", &opus_key]], 1);
        let deleted = "0".repeat(64);
        for message in [None, Some(&old), Some(&to_sonnet), Some(&by_an_agent), Some(&deleted)] {
            let message = message.map(String::as_str);
            for (command, args) in [("tasks", json!({})), ("add", new.clone()), ("show", web(1)), ("claim", web(1))] {
                asked.refused(&opus, message, command, args).await;
            }
        }
        for command in ["delete", "delete_task", "restore_change", "create_project"] {
            asked.refused(&opus, Some(&fresh), command, web(1)).await;
        }

        let query = agent_query(&opus_key, Some(&fresh));
        let borrowed = authorization(&sonnet, "POST", &format!("{}/query", asked.origin), &query).await;
        let body = json!({ "command": "tasks", "message": fresh });
        assert_eq!(asked.post(&opus, "agent", body.clone(), Some(borrowed)).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(asked.post(&opus, "agent", body, None).await.0, StatusCode::PRECONDITION_REQUIRED);
    }

    #[tokio::test]
    async fn a_claim_lasts_for_that_task_until_it_ends() {
        let (asked, [first, second]) = Asked::with_tasks().await;
        // Two agents of one name: the key tells them apart.
        let (opus, other) = (asked.agent("Opus"), asked.agent("Opus"));
        let (fresh, others) = (asked.ask(&opus, 1), asked.ask(&other, 1));
        asked.done(&opus, Some(&fresh), "claim", web(1)).await;
        let work = &asked.board()["work"][&first];
        assert_eq!((&work["agent"], &work["message"]), (&json!(opus.public_key().to_hex()), &json!(fresh)));

        let note = |text: &str| json!({ "task": "WEB-1", "text": text });
        asked.done(&opus, None, "note", note("Halfway")).await;
        assert_eq!(asked.done(&opus, None, "held", json!({})).await[0]["task"], "WEB-1");
        asked.refused(&opus, None, "note", json!({ "task": "WEB-2", "text": "x" })).await;
        asked.refused(&opus, None, "tasks", json!({})).await;
        for (command, args) in
            [("edit", json!({ "task": "WEB-1", "title": "x" })), ("claim", web(1)), ("finish", web(1))]
        {
            asked.refused(&other, Some(&others), command, args).await;
        }

        let history = asked.owner("task_history", json!({ "id": first })).await;
        assert_eq!((&history[0]["field"], &history[0]["actor"]), (&json!("notes"), &json!("opus")));
        asked.owner("update_task", json!({ "id": first, "changes": { "priority": "low" } })).await;
        assert_eq!(asked.owner("task_history", json!({ "id": first })).await[0]["actor"], "");

        asked.owner("release_task", json!({ "id": first })).await;
        asked.refused(&opus, None, "note", note("Still me")).await;
        asked.done(&other, Some(&others), "claim", web(1)).await;
        asked.refused(&opus, Some(&fresh), "claim", web(1)).await;

        asked.done(&opus, Some(&fresh), "claim", web(2)).await;
        asked.done(&opus, None, "finish", json!({ "task": "WEB-2", "note": "Shipped" })).await;
        let board = asked.board();
        assert_eq!(
            (&board["work"][&second]["finished"], &board["work"][&second]["seen"]),
            (&json!(true), &json!(false))
        );
        asked.refused(&opus, None, "note", json!({ "task": "WEB-2", "text": "x" })).await;
        asked.owner("mark_seen", json!({ "id": second })).await;
        assert_eq!(asked.board()["work"][&second]["seen"], true);
    }

    #[tokio::test]
    async fn a_wait_says_what_for_and_ends_with_it() {
        let (asked, [first, _]) = Asked::with_tasks().await;
        let opus = asked.agent("Opus");
        let fresh = asked.ask(&opus, 1);
        let wait = |reason: Value, on: Value| json!({ "task": "WEB-1", "reason": reason, "on": on });
        asked.refused(&opus, Some(&fresh), "wait", wait(json!("The login"), Value::Null)).await;
        asked.done(&opus, Some(&fresh), "claim", web(1)).await;
        asked.refused(&opus, None, "wait", wait(json!("  "), Value::Null)).await;
        asked.done(&opus, None, "wait", wait(json!("The login"), Value::Null)).await;
        let session = |board: &Value| {
            let tasks = board["tasks"].as_array().unwrap();
            tasks.iter().find(|task| task["id"] == *first).unwrap()["agent_session"].clone()
        };
        let board = asked.board();
        assert_eq!((session(&board), &board["work"][&first]["reason"]), (json!("blocked"), &json!("The login")));

        asked.done(&opus, None, "claim", web(1)).await;
        asked.done(&opus, None, "wait", wait(Value::Null, json!("sonnet"))).await;
        let board = asked.board();
        assert_eq!((session(&board), &board["work"][&first]["helper"]), (json!("working"), &json!("sonnet")));
        assert_eq!(board["work"][&first]["reason"], Value::Null);
        asked.done(&opus, None, "note", json!({ "task": "WEB-1", "text": "Sonnet is done" })).await;
        assert_eq!(asked.board()["work"][&first]["helper"], Value::Null);
    }

    #[tokio::test]
    async fn an_agents_note_outlives_what_the_owner_was_typing() {
        let (asked, [first, _]) = Asked::with_tasks().await;
        let opus = asked.agent("Opus");
        asked.owner("update_task", json!({ "id": first, "changes": { "notes": "Plan" } })).await;
        asked.done(&opus, Some(&asked.ask(&opus, 1)), "note", json!({ "task": "WEB-1", "text": "Done" })).await;
        let typed = json!({ "notes": "The plan", "notes_before": "Plan" });
        let saved = asked.owner("update_task", json!({ "id": first, "changes": typed })).await;
        assert_eq!(saved["notes"], "The plan\n\n**opus:** Done");

        // Typed on while the last words were being saved.
        for (notes, before) in [("The plan, b", "The plan"), ("The plan, better", "The plan")] {
            let typed = json!({ "notes": notes, "notes_before": before });
            asked.owner("update_task", json!({ "id": first, "changes": typed })).await;
        }
        let notes = asked.owner("task_history", json!({ "id": first })).await[0]["new_value"].clone();
        assert!(!notes.as_str().unwrap().contains("better, b"), "{notes}");
    }
}
