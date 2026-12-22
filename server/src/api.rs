//! The HTTP API Caddy routes `/buzz-board/` to. The community asked and the
//! signer's key pick the board, so nobody can name another's.
//!
//!   GET  /buzz-board/state[?since=<version>]  everything on the signer's board,
//!        or `{"version", "unchanged": true}`
//!   POST /buzz-board/call  `{"method", "args"}` -> `{"ok"}` (methods.rs)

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
use openboard_core::CoreError;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::UnixListener;
use tracing::{info, warn};

use crate::auth::{MEMBER_HEADER, Members, signer};
use crate::boards::{BoardId, Boards};
use crate::config::{Config, origin_host};
use crate::methods::{self, Failure};
use crate::reasons::Reasons;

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
    members: Members,
    boards: Boards,
}

#[derive(Deserialize)]
struct Call {
    method: String,
    #[serde(default)]
    args: Value,
}

impl Service {
    pub fn new(config: Config) -> Result<Self> {
        Ok(Self { members: Members::new(&config)?, boards: Boards::new(config.boards.clone()), config })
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
        self.members.check(&origin, &signer, token.as_deref()).await?;

        let id = BoardId { community: origin_host(&origin).to_string(), owner: signer };
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let service = self.clone();
        let work: Box<dyn FnOnce() -> Result<Value, Refusal> + Send> = match (&method, path.strip_prefix(PREFIX)) {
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
        tokio::task::spawn_blocking(work).await.map_err(|error| {
            warn!("a call stopped: {error}");
            Refusal::new(StatusCode::INTERNAL_SERVER_ERROR, "The board could not be read or saved")
        })?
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
        state["reasons"] = json!(board.reasons.current(&store).unwrap_or_else(|error| {
            warn!("{error}");
            Reasons::new()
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
        let answer = methods::call(&store, &method, args);
        // A call of several steps may have saved some before it failed.
        if !methods::is_read(&method) {
            self.boards.changed(&board);
            // The change is saved by now, whatever becomes of an old reason.
            if let Err(error) = board.reasons.forget_settled(&store) {
                warn!("{error}");
            }
        }
        Ok(json!({ "ok": answer? }))
    }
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
    use nostr::hashes::Hash;
    use nostr::hashes::sha256::Hash as Sha256;
    use nostr::nips::nip98::HttpData;
    use nostr::{Keys, Url};
    use openboard_core::AgentSession;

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
    async fn a_reason_goes_once_its_agent_no_longer_waits() {
        let fixture = Fixture::new();
        let owner = fixture.member();
        fixture.ok(&owner, "create_project", json!({ "name": "Website" })).await;
        let lanes = fixture.state(&owner, "").await["lanes"].clone();
        let task =
            fixture.ok(&owner, "create_task", json!({ "lane_id": lanes[1]["id"], "title": "Domain" })).await["id"]
                .as_str()
                .unwrap()
                .to_string();
        let id = BoardId { community: "board.example".into(), owner: owner.public_key().to_hex() };
        let board = fixture.service.boards.board(&id, false).unwrap_or_else(|_| panic!()).unwrap();
        board.store().claim_task(task.clone(), "opus".into(), None, false).unwrap();
        let wait = || board.store().set_agent_session(task.clone(), AgentSession::Blocked, None, None).unwrap();
        wait();
        std::fs::write(&board.reasons.0, json!({ &task: "Needs the DNS login" }).to_string()).unwrap();
        assert_eq!(fixture.state(&owner, "").await["reasons"], json!({ &task: "Needs the DNS login" }));

        fixture.ok(&owner, "move_task", json!({ "id": task, "lane_id": lanes[3]["id"] })).await;
        fixture.ok(&owner, "move_task", json!({ "id": task, "lane_id": lanes[1]["id"] })).await;
        board.store().claim_task(task.clone(), "opus".into(), None, false).unwrap();
        wait();
        assert_eq!(fixture.state(&owner, "").await["reasons"], json!({}));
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
}
