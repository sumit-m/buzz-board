//! What a board's owner can ask of it (an agent's commands are in `agents.rs`). Only these methods are answered: the
//! core also reads and writes server paths (repositories, imports, exports,
//! connectors), which nobody reaches from here.

use openboard_core::{
    CoreError, Lane, LinkKind, NewProject, Priority, ProjectStore, TaskItem, TaskKind, TaskStatus, ThemeMode,
};
use serde::de::{DeserializeOwned, Deserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Methods that change nothing.
const READS: [&str; 4] = ["suggest_project_key", "archived_tasks", "task_history", "search"];

pub fn is_read(method: &str) -> bool {
    READS.contains(&method)
}

/// How an agent's note begins, below what was there (`**opus:** …`).
pub const NOTE_MARK: &str = "**";

pub enum Failure {
    /// The call names no method here, or its arguments don't fit.
    BadCall(String),
    Core(CoreError),
}

impl From<CoreError> for Failure {
    fn from(error: CoreError) -> Self {
        Self::Core(error)
    }
}

type Answer = Result<Value, Failure>;

#[derive(Deserialize)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
struct InProject {
    project_id: String,
}

#[derive(Deserialize)]
struct CreateProject {
    name: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    icon: String,
    #[serde(default)]
    color: String,
    #[serde(default)]
    notes: String,
}

#[derive(Deserialize)]
struct EditProject {
    id: String,
    name: Option<String>,
    key: Option<String>,
    icon: Option<String>,
    color: Option<String>,
    notes: Option<String>,
}

#[derive(Deserialize)]
struct Archive {
    id: String,
    archived: bool,
}

#[derive(Deserialize)]
struct CreateLabel {
    project_id: String,
    name: String,
    color: String,
}

#[derive(Deserialize)]
struct EditLabel {
    project_id: String,
    id: String,
    name: Option<String>,
    color: Option<String>,
}

#[derive(Deserialize)]
struct CreateModule {
    project_id: String,
    name: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
struct EditModule {
    project_id: String,
    id: String,
    name: Option<String>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct CreateLane {
    project_id: String,
    name: String,
    status: TaskStatus,
}

#[derive(Deserialize)]
struct RenameLane {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct SetLaneStatus {
    id: String,
    status: TaskStatus,
}

#[derive(Deserialize)]
struct MoveLane {
    id: String,
    index: u32,
}

#[derive(Deserialize)]
struct DeleteLane {
    id: String,
    move_tasks_to: String,
}

/// The fields of a task that are edited; one left out stays as it is.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TaskChanges {
    pub title: Option<String>,
    pub notes: Option<String>,
    /// The notes the new ones were typed over. What an agent added below
    /// them since is kept.
    pub notes_before: Option<String>,
    pub kind: Option<TaskKind>,
    pub priority: Option<Priority>,
    #[serde(default, deserialize_with = "given")]
    pub due_date: Option<Option<String>>,
    #[serde(default, deserialize_with = "given")]
    pub module_id: Option<Option<String>>,
    pub label_ids: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct CreateTask {
    lane_id: String,
    title: String,
    #[serde(default)]
    at_top: bool,
    #[serde(default)]
    changes: TaskChanges,
}

#[derive(Deserialize)]
struct EditTask {
    id: String,
    changes: TaskChanges,
}

#[derive(Deserialize)]
struct MoveTask {
    id: String,
    lane_id: String,
    /// The task it lands above or below; at the lane's top without either.
    before: Option<String>,
    after: Option<String>,
    /// What the swimlane it lands in stands for.
    #[serde(default)]
    changes: TaskChanges,
}

#[derive(Deserialize)]
struct CreateLink {
    source_item: String,
    kind: LinkKind,
    target_item: Option<String>,
    target_ref: Option<String>,
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Deserialize)]
struct Search {
    query: String,
    limit: u32,
}

#[derive(Deserialize)]
struct RestoreChange {
    /// The `seq` of an entry in a task's history; projects have theirs too.
    change: u64,
}

/// Tells a field given as null (clear it) from one left out (keep it).
pub fn given<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}

pub fn args<T: DeserializeOwned>(value: Value) -> Result<T, Failure> {
    serde_json::from_value(value).map_err(|error| Failure::BadCall(error.to_string()))
}

fn json_of(value: impl Serialize) -> Answer {
    serde_json::to_value(value).map_err(|error| Failure::Core(CoreError::Storage { message: error.to_string() }))
}

pub fn call(store: &ProjectStore, method: &str, value: Value) -> Answer {
    match method {
        "suggest_project_key" => json_of(store.suggest_project_key(args::<Name>(value)?.name)?),
        "create_project" => json_of(create_project(store, args(value)?)?),
        "update_project" => update_project(store, args(value)?),
        "set_project_archived" => {
            let Archive { id, archived } = args(value)?;
            json_of(store.set_project_archived(id, archived)?)
        }
        "delete_project" => json_of(store.delete_project(args::<Id>(value)?.id)?),

        "create_label" => {
            let CreateLabel { project_id, name, color } = args(value)?;
            json_of(store.create_label(project_id, name, color)?)
        }
        "update_label" => update_label(store, args(value)?),
        "delete_label" => json_of(store.delete_label(args::<Id>(value)?.id)?),

        "create_module" => {
            let CreateModule { project_id, name, description } = args(value)?;
            json_of(store.create_module(project_id, name, description)?)
        }
        "update_module" => update_module(store, args(value)?),
        "set_module_archived" => {
            let Archive { id, archived } = args(value)?;
            json_of(store.set_module_archived(id, archived)?)
        }
        "delete_module" => json_of(store.delete_module(args::<Id>(value)?.id)?),

        "create_lane" => {
            let CreateLane { project_id, name, status } = args(value)?;
            json_of(store.create_lane(project_id, name, status)?)
        }
        "rename_lane" => {
            let RenameLane { id, name } = args(value)?;
            json_of(store.rename_lane(id, name)?)
        }
        "set_lane_status" => {
            let SetLaneStatus { id, status } = args(value)?;
            json_of(store.set_lane_status(id, status)?)
        }
        "move_lane" => {
            let MoveLane { id, index } = args(value)?;
            json_of(store.move_lane(id, index)?)
        }
        "delete_lane" => {
            let DeleteLane { id, move_tasks_to } = args(value)?;
            json_of(store.delete_lane(id, move_tasks_to)?)
        }

        "create_task" => {
            let CreateTask { lane_id, title, at_top, changes } = args(value)?;
            let task = store.create_task(lane_id, title, at_top)?;
            json_of(edit_task(store, task, changes)?)
        }
        "update_task" => {
            let EditTask { id, changes } = args(value)?;
            json_of(edit_task(store, task(store, id)?, changes)?)
        }
        "move_task" => {
            let MoveTask { id, lane_id, before, after, changes } = args(value)?;
            let index = landing(store, &id, &lane_id, before.as_deref(), after.as_deref())?;
            json_of(edit_task(store, store.move_task(id, lane_id, index)?, changes)?)
        }
        "archive_task" => json_of(store.archive_task(args::<Id>(value)?.id)?),
        "restore_task" => json_of(store.restore_task(args::<Id>(value)?.id)?),
        "delete_task" => json_of(store.delete_task(args::<Id>(value)?.id)?),
        "release_task" => json_of(store.release_task(args::<Id>(value)?.id, None, None)?),
        "archived_tasks" => json_of(store.archived_tasks(args::<InProject>(value)?.project_id)?),
        "task_history" => json_of(store.task_history(args::<Id>(value)?.id)?),
        "restore_change" => {
            let RestoreChange { change } = args(value)?;
            json_of(store.restore_change(format!("t{change}"))?)
        }

        "create_item_link" => {
            let CreateLink { source_item, kind, target_item, target_ref } = args(value)?;
            json_of(store.create_item_link(source_item, kind, target_item, target_ref)?)
        }
        "delete_item_link" => json_of(store.delete_item_link(args::<Id>(value)?.id)?),

        "search" => {
            let Search { query, limit } = args(value)?;
            json_of(store.search(query, limit.min(100))?)
        }
        _ => Err(Failure::BadCall(format!("Unknown method '{method}'"))),
    }
}

/// Everything the pages show, in one read. An archived project is only listed.
pub fn state(store: &ProjectStore) -> Answer {
    let projects = store.projects(true)?;
    let (mut lanes, mut labels, mut modules, mut tasks) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for project in projects.iter().filter(|project| !project.archived) {
        lanes.extend(store.lanes(project.id.clone())?);
        labels.extend(store.labels(project.id.clone())?);
        modules.extend(store.modules(project.id.clone())?);
        tasks.extend(store.tasks(project.id.clone())?);
    }
    Ok(json!({
        "projects": projects,
        "lanes": lanes,
        "labels": labels,
        "modules": modules,
        "tasks": tasks,
        "links": store.item_links(None)?,
        "blocked": store.blocked_task_ids(None)?,
    }))
}

pub fn empty_state() -> Value {
    json!({ "projects": [], "lanes": [], "labels": [], "modules": [], "tasks": [], "links": [], "blocked": [], "work": {} })
}

fn create_project(store: &ProjectStore, new: CreateProject) -> Result<openboard_core::Project, Failure> {
    let project = store.create_project_from(NewProject {
        name: new.name,
        key: new.key,
        icon: new.icon,
        color: new.color,
        theme_colors: Vec::new(),
        theme_mode: ThemeMode::Auto,
        theme_intensity: 50,
        theme_grain: 0,
    })?;
    for Lane { id, name, .. } in store.lanes(project.id.clone())? {
        let in_sentence_case = match name.as_str() {
            "To Do" => "To do",
            "In Progress" => "In progress",
            _ => continue,
        };
        store.rename_lane(id, in_sentence_case.into())?;
    }
    if new.notes.trim().is_empty() {
        return Ok(project);
    }
    Ok(store.update_project(openboard_core::Project { notes: new.notes, ..project })?)
}

fn update_project(store: &ProjectStore, edit: EditProject) -> Answer {
    let saved = store.projects(true)?.into_iter().find(|project| project.id == edit.id);
    let saved = saved.ok_or(CoreError::NotFound { id: edit.id })?;
    json_of(store.update_project(openboard_core::Project {
        name: edit.name.unwrap_or(saved.name),
        key: edit.key.unwrap_or(saved.key),
        icon: edit.icon.unwrap_or(saved.icon),
        color: edit.color.unwrap_or(saved.color),
        notes: edit.notes.unwrap_or(saved.notes),
        ..saved
    })?)
}

fn update_label(store: &ProjectStore, edit: EditLabel) -> Answer {
    let saved = store.labels(edit.project_id)?.into_iter().find(|label| label.id == edit.id);
    let saved = saved.ok_or(CoreError::NotFound { id: edit.id })?;
    json_of(store.update_label(openboard_core::TaskLabel {
        name: edit.name.unwrap_or(saved.name),
        color: edit.color.unwrap_or(saved.color),
        ..saved
    })?)
}

fn update_module(store: &ProjectStore, edit: EditModule) -> Answer {
    let saved = store.modules(edit.project_id)?.into_iter().find(|module| module.id == edit.id);
    let saved = saved.ok_or(CoreError::NotFound { id: edit.id })?;
    json_of(store.update_module(openboard_core::Module {
        name: edit.name.unwrap_or(saved.name),
        description: edit.description.unwrap_or(saved.description),
        ..saved
    })?)
}

fn task(store: &ProjectStore, id: String) -> Result<TaskItem, CoreError> {
    store.task(id.clone())?.ok_or(CoreError::NotFound { id })
}

/// Where in `lane_id` a move lands. The core counts a lane's archived tasks
/// too, which no page shows.
fn landing(
    store: &ProjectStore,
    id: &str,
    lane_id: &str,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<u32, CoreError> {
    let Some(anchor) = before.or(after) else { return Ok(0) };
    let project_id = task(store, id.to_string())?.project_id;
    let mut lane = store.tasks(project_id.clone())?;
    lane.extend(store.archived_tasks(project_id)?);
    lane.retain(|other| other.lane_id == lane_id && other.id != id);
    lane.sort_by_key(|other| other.sort_order);
    let at = lane.iter().position(|other| other.id == anchor);
    let at = at.map_or(lane.len(), |at| if before.is_some() { at } else { at + 1 });
    Ok(u32::try_from(at).unwrap_or(u32::MAX))
}

pub fn edit_task(store: &ProjectStore, saved: TaskItem, changes: TaskChanges) -> Result<TaskItem, CoreError> {
    let added = changes.notes_before.as_deref().and_then(|before| saved.notes.strip_prefix(before));
    let added = added.filter(|added| added.trim_start().starts_with(NOTE_MARK)).unwrap_or_default();
    let edited = TaskItem {
        title: changes.title.unwrap_or_else(|| saved.title.clone()),
        notes: changes.notes.map_or_else(|| saved.notes.clone(), |notes| notes + added),
        kind: changes.kind.unwrap_or(saved.kind),
        priority: changes.priority.unwrap_or(saved.priority),
        due_date: changes.due_date.unwrap_or_else(|| saved.due_date.clone()),
        module_id: changes.module_id.unwrap_or_else(|| saved.module_id.clone()),
        ..saved.clone()
    };
    let mut task = if edited == saved { saved } else { store.update_task_from(saved, edited)? };
    if let Some(label_ids) = changes.label_ids.filter(|ids| *ids != task.label_ids) {
        task = store.set_task_labels(task.id, label_ids)?;
    }
    Ok(task)
}
