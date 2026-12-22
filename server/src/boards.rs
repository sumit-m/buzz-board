//! Each owner's board in each community: one SQLite file,
//! `<community's host>/<owner's public key>.db`, made with the first project.
//! A read of a missing file never makes one.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use openboard_core::{CoreError, ProjectStore};

use crate::work::WorkFile;

/// An open board nobody used for this long is closed.
const IDLE: Duration = Duration::from_secs(10 * 60);
const IN_MEMORY: &str = ":memory:";
const WORK_SUFFIX: &str = ".agents.json";

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BoardId {
    /// The community's host, which the service is configured with.
    pub community: String,
    /// The public key that signed the request, in hex.
    pub owner: String,
}

pub struct Boards {
    dir: PathBuf,
    open: Mutex<HashMap<BoardId, Entry>>,
    /// Numbers every state of every board since this process started, so a
    /// board closed and opened again never repeats one.
    states: AtomicU64,
    started: u128,
}

struct Entry {
    board: Arc<Board>,
    used: Instant,
}

pub struct Board {
    /// One call at a time: a call may be several of the core's, and the name
    /// its changes are recorded under belongs to the store.
    store: Mutex<Arc<ProjectStore>>,
    pub work: WorkFile,
    state: AtomicU64,
}

impl Board {
    /// The board, with its owner making the changes.
    pub fn store(&self) -> MutexGuard<'_, Arc<ProjectStore>> {
        self.store_for("")
    }

    /// The board, with `actor` named in its history for what changes.
    pub fn store_for(&self, actor: &str) -> MutexGuard<'_, Arc<ProjectStore>> {
        let store = self.store.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        store.set_actor(actor);
        store
    }
}

impl Boards {
    pub fn new(dir: PathBuf) -> Self {
        let started = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
        Self { dir, open: Mutex::default(), states: AtomicU64::new(1), started }
    }

    /// The board at `id`, or `None` when it has no file yet and `create` is off.
    pub fn board(&self, id: &BoardId, create: bool) -> Result<Option<Arc<Board>>, CoreError> {
        let mut open = self.open.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        open.retain(|_, entry| now.duration_since(entry.used) < IDLE || Arc::strong_count(&entry.board) > 1);
        if let Some(entry) = open.get_mut(id) {
            entry.used = now;
            return Ok(Some(entry.board.clone()));
        }
        let community = self.dir.join(&id.community);
        let path = community.join(format!("{}.db", id.owner));
        if !create && !path.exists() {
            return Ok(None);
        }
        let store = ProjectStore::open(path.to_string_lossy().into_owned())?;
        let board = Arc::new(Board {
            store: Mutex::new(store),
            work: WorkFile(community.join(format!("{}{WORK_SUFFIX}", id.owner))),
            state: AtomicU64::new(self.next_state()),
        });
        open.insert(id.clone(), Entry { board: board.clone(), used: now });
        Ok(Some(board))
    }

    /// The boards of `community` on which `agent` has worked.
    pub fn worked_on_by(&self, community: &str, agent: &str) -> Result<Vec<BoardId>, CoreError> {
        let Ok(files) = std::fs::read_dir(self.dir.join(community)) else { return Ok(Vec::new()) };
        let mut boards = Vec::new();
        for file in files.flatten() {
            let name = file.file_name();
            let Some(owner) = name.to_str().and_then(|name| name.strip_suffix(WORK_SUFFIX)) else { continue };
            if WorkFile(file.path()).read()?.values().any(|work| work.agent == agent) {
                boards.push(BoardId { community: community.to_string(), owner: owner.to_string() });
            }
        }
        Ok(boards)
    }

    /// An empty board that is never kept: what a new owner's file will say.
    pub fn blank() -> Result<Arc<ProjectStore>, CoreError> {
        ProjectStore::open(IN_MEMORY.to_string())
    }

    pub fn changed(&self, board: &Board) {
        board.state.store(self.next_state(), Ordering::Release);
    }

    /// Names what `board` holds now: the same until something in it changes,
    /// through this service or not.
    pub fn version(&self, board: &Board, store: &ProjectStore) -> Result<String, CoreError> {
        Ok(format!("{}-{}-{}", self.started, board.state.load(Ordering::Acquire), store.data_version()?))
    }

    fn next_state(&self) -> u64 {
        self.states.fetch_add(1, Ordering::Relaxed)
    }
}
