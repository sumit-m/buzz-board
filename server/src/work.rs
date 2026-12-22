//! What an agent does with a task, beyond what the core keeps: which agent it
//! is by public key, where it was asked, why it waits, and whether the owner
//! has looked since. Beside the board, in `<owner's public key>.agents.json`,
//! by task id. Read and written only under the board's lock.

use std::collections::BTreeMap;
use std::path::PathBuf;

use openboard_core::{AgentSession, CoreError, ProjectStore, TaskItem, TaskStatus};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    /// The agent's public key.
    pub agent: String,
    /// The message that asked it, and where that is.
    pub message: String,
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    /// What it needs from the board's owner, while it waits for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who it waits for otherwise: a label, which gives them no access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper: Option<String>,
    /// The agent finished the task, rather than its owner.
    #[serde(default)]
    pub finished: bool,
    /// When the agent last changed something here, in milliseconds.
    pub at: i64,
    /// The owner has looked at it since.
    #[serde(default)]
    pub seen: bool,
}

pub type Works = BTreeMap<String, Work>;

/// Whether the agent with the public key `agent` holds `task`. The core would
/// take any key for a claim without one, so this compares it here.
pub fn holds(task: &TaskItem, agent: &str) -> bool {
    task.agent_session.holds() && task.agent_claim == agent
}

pub struct WorkFile(pub PathBuf);

impl WorkFile {
    pub fn read(&self) -> Result<Works, CoreError> {
        match std::fs::read(&self.0) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| storage(&error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Works::new()),
            Err(error) => Err(storage(&error)),
        }
    }

    /// Changes the notes, and drops what the board no longer bears out: a
    /// reason goes with the wait it was for, a deleted task's work with it.
    pub fn update(&self, store: &ProjectStore, change: impl FnOnce(&mut Works)) -> Result<(), CoreError> {
        let before = self.read()?;
        let mut works = before.clone();
        change(&mut works);
        for (id, mut work) in std::mem::take(&mut works) {
            let Some(task) = store.task(id.clone())? else { continue };
            let session = if holds(&task, &work.agent) { task.agent_session } else { AgentSession::None };
            work.reason = work.reason.filter(|_| session == AgentSession::Blocked);
            work.helper = work.helper.filter(|_| session == AgentSession::Working);
            work.finished &= task.status == TaskStatus::Done;
            works.insert(id, work);
        }
        if works == before { Ok(()) } else { self.write(&works) }
    }

    fn write(&self, works: &Works) -> Result<(), CoreError> {
        let bytes = serde_json::to_vec(works).map_err(|error| storage(&error))?;
        let next = self.0.with_extension("new");
        std::fs::write(&next, bytes).and_then(|()| std::fs::rename(&next, &self.0)).map_err(|error| storage(&error))
    }
}

fn storage(error: &dyn std::fmt::Display) -> CoreError {
    CoreError::Storage { message: format!("agents' work: {error}") }
}
