pub mod clone;
mod closing;
mod files;
mod flow;
mod git;
mod ignored;
mod keys;
mod line;
mod search;
mod terminal;
mod turns;

pub use closing::finish as finish_closing;
pub(crate) use terminal::send_control;

use crate::error::ExeoraError;
use serde_json::Value;
use std::{path::Path, sync::Arc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub struct WorkspaceEngine {
    git: git::GitWorkspace,
    turns: turns::Turns,
    terminals: terminal::TerminalRegistry,
}

impl WorkspaceEngine {
    pub fn new() -> Self {
        Self::with_limits(None)
    }

    /// With a memory cap on every terminal shell; see `cgroup.rs`.
    pub fn with_limits(limits: Option<Arc<crate::cgroup::CommandLimits>>) -> Self {
        Self {
            git: git::GitWorkspace::new(),
            turns: turns::Turns::new(),
            terminals: terminal::TerminalRegistry::with_limits(limits),
        }
    }

    /// How many terminal sessions are open right now.
    pub async fn open_terminals(&self) -> usize {
        self.terminals.len().await
    }

    pub async fn execute(
        &self,
        root: &Path,
        action: Value,
        cancel: CancellationToken,
    ) -> Result<Value, ExeoraError> {
        self.execute_before(None, root, action, cancel).await
    }

    /// An action that changes nothing if its turn does not come before
    /// `expires_at`.
    pub async fn execute_before(
        &self,
        expires_at: Option<u64>,
        root: &Path,
        action: Value,
        cancel: CancellationToken,
    ) -> Result<Value, ExeoraError> {
        // The Explorer and search work on the same checkout and take the same
        // turns as git; they are only routed to their own code here.
        let name = action.get("action").and_then(Value::as_str).unwrap_or("");
        let reads =
            git::GitWorkspace::is_read(name) || matches!(name, "tree" | "file_read" | "search");
        let _turn = if reads {
            None
        } else {
            Some(self.turns.take(root, &action, expires_at, &cancel).await?)
        };
        if files::handles(name) {
            files::execute(&self.git, root, action, cancel).await
        } else if search::handles(name) {
            search::execute(root, action, cancel).await
        } else {
            self.git.execute(root, action, cancel).await
        }
    }

    pub async fn terminal_open(
        &self,
        session_id: String,
        root: &Path,
        cols: u16,
        rows: u16,
        flow: bool,
        outgoing: mpsc::Sender<Value>,
    ) -> Result<(), ExeoraError> {
        self.terminals
            .open(session_id, root, cols, rows, flow, outgoing)
            .await
    }

    pub async fn terminal_shown(&self, session_id: &str, position: Option<u64>) {
        self.terminals.shown(session_id, position).await;
    }

    pub async fn terminal_input(&self, session_id: &str, data: &[u8]) -> Result<(), ExeoraError> {
        self.terminals.input(session_id, data).await
    }

    pub async fn terminal_resize(
        &self,
        session_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), ExeoraError> {
        self.terminals.resize(session_id, cols, rows).await
    }

    pub async fn terminal_close(&self, session_id: &str) {
        self.terminals.close(session_id).await;
    }

    pub async fn kill_all(&self) {
        self.terminals.kill_all().await;
    }

    pub async fn kill_root(&self, root: &Path) {
        self.terminals.kill_root(root).await;
    }

    /// For at most two seconds: until the shells closed in this root ended.
    pub async fn wait_for_shells(&self, root: &Path) {
        self.terminals.wait_for_shells(root).await;
    }
}

impl Default for WorkspaceEngine {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedWorkspaceEngine = Arc<WorkspaceEngine>;
