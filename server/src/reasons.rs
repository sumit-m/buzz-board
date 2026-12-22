//! Why an agent waits for the board's owner, in the agent's words. The core
//! has no field for it, so it is kept beside the board, in
//! `<owner's public key>.reasons.json`: a reason by task id, gone once the
//! task's agent no longer waits.

use std::collections::BTreeMap;
use std::path::PathBuf;

use openboard_core::{AgentSession, CoreError, ProjectStore};

pub type Reasons = BTreeMap<String, String>;

pub struct ReasonFile(pub PathBuf);

impl ReasonFile {
    /// The reasons of the tasks whose agent still waits.
    pub fn current(&self, store: &ProjectStore) -> Result<Reasons, CoreError> {
        let mut reasons = self.read()?;
        self.keep_waiting(store, &mut reasons)?;
        Ok(reasons)
    }

    /// Forgets the reasons of tasks whose agent no longer waits, so one never
    /// shows again when the task waits for something else.
    pub fn forget_settled(&self, store: &ProjectStore) -> Result<(), CoreError> {
        let mut reasons = self.read()?;
        let before = reasons.len();
        self.keep_waiting(store, &mut reasons)?;
        if reasons.len() == before { Ok(()) } else { self.write(&reasons) }
    }

    fn keep_waiting(&self, store: &ProjectStore, reasons: &mut Reasons) -> Result<(), CoreError> {
        if reasons.is_empty() {
            return Ok(());
        }
        let mut waiting = Vec::new();
        for project in store.projects(true)? {
            let tasks = store.tasks(project.id)?;
            waiting.extend(
                tasks.into_iter().filter(|task| task.agent_session == AgentSession::Blocked).map(|task| task.id),
            );
        }
        reasons.retain(|id, _| waiting.contains(id));
        Ok(())
    }

    fn read(&self) -> Result<Reasons, CoreError> {
        match std::fs::read(&self.0) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| storage(&error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Reasons::new()),
            Err(error) => Err(storage(&error)),
        }
    }

    fn write(&self, reasons: &Reasons) -> Result<(), CoreError> {
        let bytes = serde_json::to_vec(reasons).map_err(|error| storage(&error))?;
        let next = self.0.with_extension("new");
        std::fs::write(&next, bytes).and_then(|()| std::fs::rename(&next, &self.0)).map_err(|error| storage(&error))
    }
}

fn storage(error: &dyn std::fmt::Display) -> CoreError {
    CoreError::Storage { message: format!("reasons: {error}") }
}
