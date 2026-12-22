//! What an agent can do with a board. Two things let it (`ask.rs`): a recent
//! message from the board's owner, for the whole board, and a claim it holds,
//! for that one task until it is finished or released. Nothing here deletes.

use openboard_core::{
    AgentSession, CoreError, Lane, LinkKind, Module, Priority, Project, ProjectStore, TaskItem, TaskKind, TaskLabel,
    TaskStatus,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::Refusal;
use crate::ask::{Ask, Caller};
use crate::boards::Board;
use crate::methods::{NOTE_MARK, TaskChanges, args, edit_task, given};
use crate::work::{Work, holds};

const MAX_REASON: usize = 500;
const MAX_HELPER: usize = 64;

/// The commands that name a task; the others are about a whole board or all
/// of the agent's claims.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OnTask {
    Show,
    Edit,
    Note,
    Link,
    Claim,
    Wait,
    Finish,
    Release,
}

impl OnTask {
    pub fn named(command: &str) -> Option<Self> {
        Some(match command {
            "show" => Self::Show,
            "edit" => Self::Edit,
            "note" => Self::Note,
            "link" => Self::Link,
            "claim" => Self::Claim,
            "wait" => Self::Wait,
            "finish" => Self::Finish,
            "release" => Self::Release,
            _ => return None,
        })
    }
}

#[derive(Deserialize)]
struct List {
    project: Option<String>,
    /// Finished tasks too.
    #[serde(default)]
    done: bool,
}

/// A task's fields, named as an agent reads them.
#[derive(Deserialize, Default)]
struct Fields {
    title: Option<String>,
    notes: Option<String>,
    lane: Option<String>,
    #[serde(rename = "type")]
    kind: Option<TaskKind>,
    priority: Option<Priority>,
    #[serde(default, deserialize_with = "given")]
    due: Option<Option<String>>,
    labels: Option<Vec<String>>,
    #[serde(default, deserialize_with = "given")]
    module: Option<Option<String>>,
}

#[derive(Deserialize)]
struct Add {
    project: String,
    #[serde(flatten)]
    fields: Fields,
}

#[derive(Deserialize)]
struct Text {
    text: String,
}

#[derive(Deserialize)]
struct Address {
    address: String,
}

#[derive(Deserialize)]
struct Wait {
    reason: Option<String>,
    on: Option<String>,
}

#[derive(Deserialize)]
struct Closing {
    note: Option<String>,
}

fn refuse(why: impl Into<String>) -> Refusal {
    Refusal::new(hyper::StatusCode::CONFLICT, why)
}

pub fn forbid(why: impl Into<String>) -> Refusal {
    Refusal::new(hyper::StatusCode::FORBIDDEN, why)
}

/// One project with what its tasks refer to by name.
struct Shelf {
    project: Project,
    lanes: Vec<Lane>,
    labels: Vec<TaskLabel>,
    modules: Vec<Module>,
}

impl Shelf {
    fn of(store: &ProjectStore, project: Project) -> Result<Self, CoreError> {
        let id = &project.id;
        Ok(Self {
            lanes: store.lanes(id.clone())?,
            labels: store.labels(id.clone())?,
            modules: store.modules(id.clone())?.into_iter().filter(|module| !module.archived).collect(),
            project,
        })
    }

    fn key(&self, task: &TaskItem) -> String {
        format!("{}-{}", self.project.key, task.number)
    }

    /// The lane called `name`, or the first one with that status (`doing`).
    fn lane(&self, name: &str) -> Result<&Lane, Refusal> {
        let status = serde_json::from_value::<TaskStatus>(json!(name.trim().to_lowercase())).ok();
        self.lanes
            .iter()
            .find(|lane| same(&lane.name, name))
            .or_else(|| self.lanes.iter().find(|lane| Some(lane.status) == status))
            .ok_or_else(|| unknown("lane", name, self.lanes.iter().map(|lane| lane.name.as_str())))
    }

    fn changes(&self, fields: Fields) -> Result<TaskChanges, Refusal> {
        let label = |name: &String| {
            let found = self.labels.iter().find(|label| same(&label.name, name));
            let found = found.map(|label| label.id.clone());
            found.ok_or_else(|| unknown("label", name, self.labels.iter().map(|label| label.name.as_str())))
        };
        let module = |name: String| {
            let found = self.modules.iter().find(|module| same(&module.name, &name));
            let found = found.map(|module| module.id.clone());
            found.ok_or_else(|| unknown("module", &name, self.modules.iter().map(|module| module.name.as_str())))
        };
        Ok(TaskChanges {
            title: fields.title,
            notes: fields.notes,
            kind: fields.kind,
            priority: fields.priority,
            due_date: fields.due,
            module_id: fields.module.map(|name| name.map(module).transpose()).transpose()?,
            label_ids: fields.labels.map(|names| names.iter().map(label).collect()).transpose()?,
            ..TaskChanges::default()
        })
    }

    fn line(&self, task: &TaskItem, blocked: &[String]) -> Value {
        let name = |lane: &&Lane| lane.id == task.lane_id;
        let labels = self.labels.iter().filter(|label| task.label_ids.contains(&label.id));
        let module = self.modules.iter().find(|module| Some(&module.id) == task.module_id.as_ref());
        let mut line = json!({
            "task": self.key(task),
            "title": task.title,
            "lane": self.lanes.iter().find(name).map(|lane| &lane.name),
            "type": task.kind,
            "priority": task.priority,
        });
        let mut say = |field: &str, value: Value| line[field] = value;
        if let Some(due) = &task.due_date {
            say("due", json!(due));
        }
        if !task.label_ids.is_empty() {
            say("labels", labels.map(|label| label.name.as_str()).collect());
        }
        if let Some(module) = module {
            say("module", json!(module.name));
        }
        if blocked.contains(&task.id) {
            say("blocked", json!(true));
        }
        if task.agent_session.holds() {
            say("held_by", json!(task.agent));
        }
        line
    }
}

fn same(name: &str, given: &str) -> bool {
    name.trim().to_lowercase() == given.trim().to_lowercase()
}

fn unknown<'a>(what: &str, given: &str, known: impl Iterator<Item = &'a str>) -> Refusal {
    let known: Vec<_> = known.collect();
    let known = if known.is_empty() { "it has none".into() } else { format!("it has {}", known.join(", ")) };
    refuse(format!("The project has no {what} '{given}': {known}."))
}

fn shelf(store: &ProjectStore, key: &str) -> Result<Shelf, Refusal> {
    let projects = store.projects(false)?;
    let found = projects.iter().find(|project| same(&project.key, key) || same(&project.name, key)).cloned();
    let known = projects.iter().map(|project| project.key.as_str()).collect::<Vec<_>>().join(", ");
    let found = found.ok_or_else(|| refuse(format!("The board has no project '{key}'. Its projects: {known}.")))?;
    Ok(Shelf::of(store, found)?)
}

/// The task `name` says, like `WEB-4`, unless it is archived.
pub fn find(store: &ProjectStore, name: &str) -> Result<Option<TaskItem>, CoreError> {
    let Some((key, number)) = name.trim().rsplit_once('-') else { return Ok(None) };
    let Ok(number) = number.parse::<i64>() else { return Ok(None) };
    let Some(project) = store.projects(false)?.into_iter().find(|project| same(&project.key, key)) else {
        return Ok(None);
    };
    Ok(store.tasks(project.id)?.into_iter().find(|task| task.number == number))
}

pub fn list(store: &ProjectStore, value: Value) -> Result<Value, Refusal> {
    let List { project, done } = args(value)?;
    let shelves = match project {
        Some(key) => vec![shelf(store, &key)?],
        None => {
            store.projects(false)?.into_iter().map(|project| Shelf::of(store, project)).collect::<Result<_, _>>()?
        }
    };
    let blocked = store.blocked_task_ids(None)?;
    let mut projects = Vec::new();
    for shelf in shelves {
        let tasks = store.tasks(shelf.project.id.clone())?;
        let shown = tasks.iter().filter(|task| done || task.status != TaskStatus::Done);
        projects.push(json!({
            "key": shelf.project.key,
            "name": shelf.project.name,
            "notes": shelf.project.notes,
            "lanes": shelf.lanes.iter().map(|lane| &lane.name).collect::<Vec<_>>(),
            "labels": shelf.labels.iter().map(|label| &label.name).collect::<Vec<_>>(),
            "modules": shelf.modules.iter().map(|module| &module.name).collect::<Vec<_>>(),
            "tasks": shown.map(|task| shelf.line(task, &blocked)).collect::<Vec<_>>(),
        }));
    }
    Ok(json!({ "projects": projects }))
}

pub fn add(store: &ProjectStore, value: Value) -> Result<Value, Refusal> {
    let Add { project, fields } = args(value)?;
    let shelf = shelf(store, &project)?;
    let title = fields.title.clone().unwrap_or_default();
    let lane = shelf.lane(fields.lane.as_deref().unwrap_or("backlog"))?.id.clone();
    let changes = shelf.changes(Fields { title: None, ..fields })?;
    let task = edit_task(store, store.create_task(lane, title, false)?, changes)?;
    detail(store, &task)
}

/// Everything about one task.
pub fn detail(store: &ProjectStore, task: &TaskItem) -> Result<Value, Refusal> {
    let project = store.projects(true)?.into_iter().find(|project| project.id == task.project_id);
    let shelf = Shelf::of(store, project.ok_or(CoreError::NotFound { id: task.project_id.clone() })?)?;
    let mut detail = shelf.line(task, &store.blocked_task_ids(Some(task.project_id.clone()))?);
    detail["project"] = json!(shelf.project.name);
    detail["lanes"] = shelf.lanes.iter().map(|lane| lane.name.as_str()).collect();
    detail["notes"] = json!(task.notes);
    let mut links = Vec::new();
    for link in store.item_links(Some(task.id.clone()))? {
        let outgoing = link.source_item == task.id;
        let relation = match (link.kind, outgoing) {
            (LinkKind::Blocks, true) => "blocks",
            (LinkKind::Blocks, false) => "blocked by",
            (LinkKind::Relates, _) => "relates to",
            (LinkKind::Evidence, _) => "link",
        };
        let other = if outgoing { link.target_item } else { Some(link.source_item) };
        let to = match other.map(|id| store.task(id)).transpose()?.flatten() {
            Some(other) if other.project_id == task.project_id => format!("{} {}", shelf.key(&other), other.title),
            Some(other) => other.title,
            None => link.target_ref.unwrap_or_default(),
        };
        links.push(json!({ "relation": relation, "to": to }));
    }
    detail["links"] = json!(links);
    Ok(detail)
}

/// Runs `command` on `task`, under the board's lock. `ask` is the owner's
/// message when it still lets `caller` use this board.
pub fn on_task(
    board: &Board,
    store: &ProjectStore,
    caller: &Caller,
    ask: Option<&Ask>,
    task: TaskItem,
    command: OnTask,
    value: Value,
) -> Result<Value, Refusal> {
    let held = holds(&task, &caller.key);
    let name = display(store, &task)?;
    if command == OnTask::Show {
        return detail(store, &task);
    }
    if task.agent_session.holds() && !held {
        return Err(forbid(format!(
            "{0} holds {name}: only {0} and the board's owner change it. The owner can release it, and then you can \
             claim it.",
            task.agent
        )));
    }
    if matches!(command, OnTask::Wait | OnTask::Release) && !held {
        return Err(refuse(format!("You don't hold {name}. Claim it first.")));
    }
    let id = task.id.clone();
    let mut wait = None;
    match command {
        OnTask::Show => {}
        OnTask::Edit => {
            let fields: Fields = args(value)?;
            let shelf = shelf(store, &project_key(store, &task)?)?;
            let lane = fields.lane.as_deref().map(|lane| shelf.lane(lane)).transpose()?.map(|lane| lane.id.clone());
            let task = edit_task(store, task, shelf.changes(fields)?)?;
            if let Some(lane) = lane.filter(|lane| *lane != task.lane_id) {
                store.move_task(task.id, lane, 0)?;
            }
        }
        OnTask::Note => add_note(store, task, &caller.name, &args::<Text>(value)?.text)?,
        OnTask::Link => {
            store.create_item_link(id.clone(), LinkKind::Evidence, None, Some(args::<Address>(value)?.address))?;
        }
        OnTask::Claim => {
            // The core knows a holder by its name too, which may be new.
            let agent = if held { task.agent } else { caller.name.clone() };
            store.claim_task(id.clone(), agent, Some(caller.key.clone()), false)?;
        }
        OnTask::Wait => {
            let Wait { reason, on } = args(value)?;
            let (reason, helper) = (said(reason, MAX_REASON)?, said(on, MAX_HELPER)?);
            let session = match (&reason, &helper) {
                (Some(_), None) => AgentSession::Blocked,
                (None, Some(_)) => AgentSession::Working,
                _ => {
                    return Err(refuse(
                        "Say why with --reason when you need the board's owner, or who with --on when you wait for \
                         another agent.",
                    ));
                }
            };
            store.set_agent_session(id.clone(), session, None, Some(caller.key.clone()))?;
            wait = Some((reason, helper));
        }
        OnTask::Finish => {
            if let Some(note) = args::<Closing>(value)?.note {
                add_note(store, task, &caller.name, &note)?;
            }
            store.set_task_status(id.clone(), TaskStatus::Done)?;
        }
        OnTask::Release => {
            if let Some(note) = args::<Closing>(value)?.note {
                add_note(store, task, &caller.name, &note)?;
            }
            store.release_task(id.clone(), None, Some(caller.key.clone()))?;
        }
    }
    let saved = store.task(id.clone())?.ok_or(CoreError::NotFound { id: id.clone() })?;
    let finished = saved.status == TaskStatus::Done;
    let holding = holds(&saved, &caller.key);
    board.work.update(store, |works| {
        let known = works.remove(&id);
        // Another agent's work is kept: this one only edited the task.
        let mine = known.as_ref().is_some_and(|work| work.agent == caller.key);
        if !(mine || holding || command == OnTask::Finish) {
            if let Some(work) = known {
                works.insert(id, work);
            }
            return;
        }
        let known = known.filter(|_| mine);
        let asked = ask.filter(|_| known.is_none() || command == OnTask::Claim).cloned();
        let from = asked.map(|ask| (ask.message, ask.channel, ask.thread));
        let from = from
            .or_else(|| known.as_ref().map(|work| (work.message.clone(), work.channel.clone(), work.thread.clone())));
        let Some((message, channel, thread)) = from else { return };
        let (reason, helper) = match (wait, command) {
            (Some(wait), _) => wait,
            (None, OnTask::Claim) => (None, None),
            // Working on it again ends a wait for a helper; one for the
            // owner ends when the agent claims the task again.
            (None, _) => (known.and_then(|work| work.reason), None),
        };
        works.insert(
            id,
            Work {
                agent: caller.key.clone(),
                message,
                channel,
                thread,
                reason,
                helper,
                finished,
                at: now(),
                seen: false,
            },
        );
    })?;
    detail(store, &saved)
}

fn now() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

fn project_key(store: &ProjectStore, task: &TaskItem) -> Result<String, CoreError> {
    let project = store.projects(true)?.into_iter().find(|project| project.id == task.project_id);
    Ok(project.ok_or(CoreError::NotFound { id: task.project_id.clone() })?.key)
}

/// `WEB-4`.
pub fn display(store: &ProjectStore, task: &TaskItem) -> Result<String, CoreError> {
    Ok(format!("{}-{}", project_key(store, task)?, task.number))
}

/// Adds to the notes, which may have changed since the agent read them.
fn add_note(store: &ProjectStore, task: TaskItem, agent: &str, text: &str) -> Result<(), Refusal> {
    let text = text.trim();
    if text.is_empty() {
        return Err(refuse("The note is empty."));
    }
    let gap = if task.notes.is_empty() { "" } else { "\n\n" };
    let notes = format!("{}{gap}{NOTE_MARK}{agent}:** {text}", task.notes);
    edit_task(store, task, TaskChanges { notes: Some(notes), ..TaskChanges::default() })?;
    Ok(())
}

fn said(text: Option<String>, limit: usize) -> Result<Option<String>, Refusal> {
    let Some(text) = text.map(|text| text.split_whitespace().collect::<Vec<_>>().join(" ")) else { return Ok(None) };
    if text.chars().count() > limit {
        return Err(refuse(format!("Say it in {limit} characters or fewer.")));
    }
    Ok(Some(text).filter(|text| !text.is_empty()))
}
