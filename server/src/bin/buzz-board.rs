//! `buzz-board`: how an agent uses the task board of the person who asked it
//! to. It signs as the agent and prints JSON; the service decides what the
//! agent may do (`../agents.rs`).

use std::io::Read;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use nostr::hashes::Hash;
use nostr::hashes::sha256::Hash as Sha256;
use nostr::nips::nip98::{HttpData, HttpMethod};
use nostr::{Event, EventBuilder, JsonUtil, Keys, Kind, Tag, Url};
use reqwest::StatusCode;
use serde_json::{Map, Value, json};

#[path = "../relay_query.rs"]
mod relay_query;

const TIMEOUT: Duration = Duration::from_secs(30);

/// Read and change the task board of the person who asked you to.
///
/// A board belongs to one person. Their message naming you lets you use it for
/// an hour: pass its Event ID as --message. A task you claim is yours until
/// you finish or release it, with no time limit and no --message; everything
/// else needs a recent message from the board's owner. Tasks are named as the
/// board shows them, like WEB-4. Text given as - is read from stdin.
#[derive(Parser)]
#[command(name = "buzz-board", version)]
struct Cli {
    /// The Event ID of the message in which the board's owner asked you.
    #[arg(long, short, global = true, value_name = "EVENT_ID")]
    message: Option<String>,
    /// The community, as its relay's URL.
    #[arg(long, env = "BUZZ_RELAY_URL", hide = true)]
    relay: Option<String>,
    #[arg(long, env = "BUZZ_PRIVATE_KEY", hide = true, hide_env_values = true)]
    private_key: Option<String>,
    #[arg(long, env = "BUZZ_AUTH_TAG", hide = true, hide_env_values = true)]
    auth_tag: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// The board's projects, with their lanes, labels, modules and open tasks.
    Tasks {
        /// Only this project, by key or name.
        #[arg(long)]
        project: Option<String>,
        /// Finished tasks too.
        #[arg(long)]
        done: bool,
    },
    /// The tasks you hold, on every board.
    Held,
    /// One task: its fields, notes and links.
    Show { task: String },
    /// Add a task; it goes to Backlog unless --lane says otherwise.
    Add {
        #[arg(long)]
        project: String,
        #[command(flatten)]
        fields: Fields,
    },
    /// Change a task's fields, or move it with --lane; --notes replaces all of
    /// them, `note` adds.
    Edit {
        task: String,
        #[command(flatten)]
        fields: Fields,
    },
    /// Add to a task's notes, under your name.
    Note { task: String, text: String },
    /// Link a task to a web page or a buzz:// address, such as its result.
    Link { task: String, address: String },
    /// Take a task before you work on it: it moves to In progress and nobody
    /// but you and its owner can change it. Claim it again to go on after you
    /// waited.
    Claim { task: String },
    /// Say that a task you hold is waiting.
    Wait {
        task: String,
        /// You need its owner: what for. They see this on the board.
        #[arg(long, conflicts_with = "on", required_unless_present = "on")]
        reason: Option<String>,
        /// You wait for another agent: its name. It gets no access to the board.
        #[arg(long)]
        on: Option<String>,
    },
    /// Mark a task done; it moves to Done.
    Finish {
        task: String,
        /// A last note, such as what came of it.
        #[arg(long)]
        note: Option<String>,
    },
    /// Hand a task back unfinished, so others can take it.
    Release {
        task: String,
        /// A last note, such as what is left to do.
        #[arg(long)]
        note: Option<String>,
    },
}

#[derive(Args)]
struct Fields {
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    notes: Option<String>,
    /// A lane's name, or backlog, todo, doing or done.
    #[arg(long)]
    lane: Option<String>,
    #[arg(long = "type", value_parser = ["task", "bug", "feature", "improvement"])]
    kind: Option<String>,
    #[arg(long, value_parser = ["urgent", "high", "medium", "low", "none"])]
    priority: Option<String>,
    /// YYYY-MM-DD, or none.
    #[arg(long)]
    due: Option<String>,
    /// A label's name; repeat it for more. Replaces the task's labels; none for no label.
    #[arg(long = "label")]
    labels: Option<Vec<String>>,
    /// A module's name, or none.
    #[arg(long)]
    module: Option<String>,
}

impl Fields {
    fn into_args(self) -> Result<Map<String, Value>> {
        let or_none = |text: String| if text == "none" { Value::Null } else { json!(text) };
        let given = [
            ("title", self.title.map(Value::from)),
            ("notes", self.notes.map(text).transpose()?.map(Value::from)),
            ("lane", self.lane.map(Value::from)),
            ("type", self.kind.map(Value::from)),
            ("priority", self.priority.map(Value::from)),
            ("due", self.due.map(or_none)),
            ("labels", self.labels.map(|names| if names == ["none"] { json!([]) } else { json!(names) })),
            ("module", self.module.map(or_none)),
        ];
        Ok(given.into_iter().filter_map(|(name, value)| Some((name.to_string(), value?))).collect())
    }
}

fn text(given: String) -> Result<String> {
    if given != "-" {
        return Ok(given);
    }
    let mut read = String::new();
    std::io::stdin().read_to_string(&mut read).context("reading stdin")?;
    Ok(read)
}

impl Command {
    fn into_call(self) -> Result<(&'static str, Value)> {
        Ok(match self {
            Self::Tasks { project, done } => ("tasks", json!({ "project": project, "done": done })),
            Self::Held => ("held", json!({})),
            Self::Show { task } => ("show", json!({ "task": task })),
            Self::Add { project, fields } => {
                let mut args = fields.into_args()?;
                args.insert("project".into(), json!(project));
                ("add", args.into())
            }
            Self::Edit { task, fields } => {
                let mut args = fields.into_args()?;
                if args.is_empty() {
                    bail!("Say what to change, such as --title or --lane.");
                }
                args.insert("task".into(), json!(task));
                ("edit", args.into())
            }
            Self::Note { task, text: given } => ("note", json!({ "task": task, "text": text(given)? })),
            Self::Link { task, address } => ("link", json!({ "task": task, "address": address })),
            Self::Claim { task } => ("claim", json!({ "task": task })),
            Self::Wait { task, reason, on } => ("wait", json!({ "task": task, "reason": reason, "on": on })),
            Self::Finish { task, note } => ("finish", json!({ "task": task, "note": note.map(text).transpose()? })),
            Self::Release { task, note } => ("release", json!({ "task": task, "note": note.map(text).transpose()? })),
        })
    }
}

/// `Nostr <event>` for exactly this POST. The relay takes each signed event
/// once, and two requests signed in one second would be the same event.
fn authorization(keys: &Keys, url: &str, body: &str) -> Result<String> {
    let request = HttpData::new(Url::parse(url)?, HttpMethod::POST).payload(Sha256::hash(body.as_bytes()));
    let tags: Vec<Tag> = request.into();
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let nonce = Tag::parse(["nonce", &format!("{now}-{}", std::process::id())])?;
    let event: Event = EventBuilder::new(Kind::HttpAuth, "").tags(tags).tag(nonce).sign_with_keys(keys)?;
    use base64::Engine;
    Ok(format!("Nostr {}", base64::engine::general_purpose::STANDARD.encode(event.as_json())))
}

async fn run(cli: Cli) -> Result<Value> {
    let (Some(relay), Some(private_key)) = (cli.relay, cli.private_key) else {
        bail!("BUZZ_RELAY_URL and BUZZ_PRIVATE_KEY say where and as whom; Buzz sets both for its agents.")
    };
    let keys = Keys::parse(&private_key).ok().context("BUZZ_PRIVATE_KEY is not a key")?;
    let origin = relay.trim_end_matches('/').replacen("wss://", "https://", 1).replacen("ws://", "http://", 1);
    let (command, args) = cli.command.into_call()?;
    let message = cli.message.as_deref();
    let body = json!({ "command": command, "args": args, "message": message }).to_string();
    let url = format!("{origin}/buzz-board/agent");
    let query = relay_query::agent_query(&keys.public_key().to_hex(), message);
    let mut request = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .build()?
        .post(&url)
        .header("authorization", authorization(&keys, &url, &body)?)
        .header("x-relay-authorization", authorization(&keys, &format!("{origin}/query"), &query)?)
        .header("content-type", "application/json")
        .body(body);
    if let Some(tag) = cli.auth_tag.filter(|tag| !tag.is_empty()) {
        request = request.header("x-auth-tag", tag);
    }
    let answer = request.send().await.context("the board can't be reached")?;
    let status = answer.status();
    let mut value: Value = serde_json::from_slice(&answer.bytes().await?).unwrap_or_default();
    if status.is_success() {
        return Ok(value["ok"].take());
    }
    match value["error"].as_str() {
        Some(why) => bail!("{why}"),
        None if matches!(status, StatusCode::NOT_FOUND | StatusCode::BAD_GATEWAY) => {
            bail!("This server has no task boards, or they are off.")
        }
        None => bail!("The board answered HTTP {status}"),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let answer = run(Cli::parse()).await;
    match answer.and_then(|value| Ok(serde_json::to_string_pretty(&value)?)) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
