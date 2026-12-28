use super::keys::{Keys, Printed, Typed, mode_of};
use crate::{
    cgroup::{CommandLimits, Leaf, oom_notice},
    error::{ErrorCode, ExeoraError},
    workspace::closing::{Closing, Shell},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, mpsc as std_mpsc},
    time::{Duration, Instant},
};
use tokio::sync::{
    Mutex,
    mpsc::{self, error::TrySendError},
};

const OUTPUT_CHUNK_BYTES: usize = 16 * 1024;
/// A shell may save something before it ends, and one that wants no hangup may
/// never end.
const SHELLS_END_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the exit frame waits for the reader to drain the final output. A
/// background job can hold the PTY open past the shell, so this is bounded.
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

struct TerminalSession {
    id: Arc<StdMutex<String>>,
    root: PathBuf,
    master: StdMutex<Box<dyn MasterPty + Send>>,
    /// Keystrokes go to a writer thread. A shell that is not reading its input
    /// fills the PTY buffer, and writing inline would stall the relay loop.
    input: std_mpsc::Sender<Typed>,
    killer: StdMutex<Box<dyn ChildKiller + Send + Sync>>,
    shell: Shell,
    /// The cgroup leaf the shell runs in, when the machine caps memory.
    leaf: Option<Arc<Leaf>>,
}

/// Queues a control frame without waiting for room in the output channel.
///
/// The relay loop is the only thing that drains that channel, and it is also
/// the caller here. Awaiting a full channel from inside it, which one noisy
/// shell is enough to cause, would stop every socket read, heartbeat and tool
/// call on the machine. Returns false only when the relay connection is gone.
pub(crate) fn send_control(outgoing: &mpsc::Sender<Value>, message: Value) -> bool {
    match outgoing.try_send(message) {
        Ok(()) => true,
        Err(TrySendError::Full(message)) => {
            let outgoing = outgoing.clone();
            tokio::spawn(async move {
                let _ = outgoing.send(message).await;
            });
            true
        }
        Err(TrySendError::Closed(_)) => false,
    }
}

#[derive(Clone)]
pub struct TerminalRegistry {
    sessions: Arc<Mutex<HashMap<String, Arc<TerminalSession>>>>,
    opening: Arc<Mutex<()>>,
    limits: Option<Arc<CommandLimits>>,
    /// The shells that were closed and may still be there, with their root.
    ending: Arc<StdMutex<Vec<(PathBuf, Shell)>>>,
}

impl TerminalRegistry {
    pub fn with_limits(limits: Option<Arc<CommandLimits>>) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            opening: Arc::new(Mutex::new(())),
            limits,
            ending: Arc::default(),
        }
    }

    pub async fn len(&self) -> usize {
        self.sessions.lock().await.len()
    }

    pub async fn open(
        &self,
        session_id: String,
        root: &Path,
        cols: u16,
        rows: u16,
        outgoing: mpsc::Sender<Value>,
    ) -> Result<(), ExeoraError> {
        let _opening = self.opening.lock().await;
        validate_size(cols, rows)?;
        let root = std::fs::canonicalize(root).map_err(|_| {
            ExeoraError::new(ErrorCode::PathNotFound, "Project root was not found.")
        })?;
        if self
            .attach(&session_id, &root, cols, rows, outgoing.clone())
            .await?
        {
            return Ok(());
        }

        let leaf = match &self.limits {
            Some(limits) => Some(Arc::new(limits.leaf("term").map_err(|error| {
                ExeoraError::tool(format!("Could not apply the memory limit: {error}"))
            })?)),
            None => None,
        };
        let open_root = root.clone();
        let spawn_leaf = leaf.clone();
        let printed = Printed::default();
        let read_printed = printed.clone();
        let opened = tokio::task::spawn_blocking(move || {
            let pair = native_pty_system()
                .openpty(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|error| ExeoraError::tool(format!("Could not open a PTY: {error}")))?;
            // A PTY spawn has no pre-exec hook, so the shell moves itself into
            // its leaf: a wrapper shell writes the pid and execs the real one.
            let mut command = match &spawn_leaf {
                Some(leaf) => {
                    let (program, args) = leaf.shell_wrapper(&default_shell());
                    let mut command = CommandBuilder::new(program);
                    command.args(args);
                    command
                }
                None => CommandBuilder::new_default_prog(),
            };
            command.cwd(&open_root);
            command.env("TERM", "xterm-256color");
            command.env("COLORTERM", "truecolor");
            #[cfg(all(test, unix))]
            tests::live_in(&mut command, &open_root);
            let child = pair.slave.spawn_command(command).map_err(|error| {
                ExeoraError::tool(format!("Could not start the shell: {error}"))
            })?;
            drop(pair.slave);
            let reader = pair.master.try_clone_reader().map_err(|error| {
                ExeoraError::tool(format!("Could not read from the PTY: {error}"))
            })?;
            let writer = pair.master.take_writer().map_err(|error| {
                ExeoraError::tool(format!("Could not write to the PTY: {error}"))
            })?;
            let (input, keystrokes) = std_mpsc::channel::<Typed>();
            let mut keys = Keys::new(writer, mode_of(pair.master.as_ref()), printed)
                .with_room(super::line::room_of(pair.master.as_ref()));
            let over = keys.over();
            std::thread::spawn(move || {
                let _ = keys.run(&keystrokes);
            });
            let killer = Closing::new(child.as_ref(), pair.master.as_ref(), input.clone(), over);
            Ok::<_, ExeoraError>((pair.master, reader, input, killer, child))
        })
        .await
        .map_err(|error| ExeoraError::tool(format!("PTY startup failed: {error}")))??;

        let (master, mut reader, input, killer, mut child) = opened;
        let session_key = Arc::new(StdMutex::new(session_id.clone()));
        let shell = killer.shell();
        let wait_id = session_key.clone();
        let session = Arc::new(TerminalSession {
            id: session_key.clone(),
            root,
            master: StdMutex::new(master),
            input,
            killer: StdMutex::new(Box::new(killer)),
            shell: shell.clone(),
            leaf: leaf.clone(),
        });
        self.sessions
            .lock()
            .await
            .insert(session_id.clone(), session);

        if !send_control(
            &outgoing,
            json!({ "type": "terminal.opened", "sessionId": session_id }),
        ) {
            self.close(&session_id).await;
            return Err(ExeoraError::tool(
                "Relay connection closed while opening the terminal.",
            ));
        }

        let read_outgoing = outgoing.clone();
        let (drained, reader_done) = std_mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _drained = drained;
            let mut buffer = vec![0_u8; OUTPUT_CHUNK_BYTES];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        read_printed.add();
                        let id = session_key.lock().map(|id| id.clone()).unwrap_or_default();
                        if read_outgoing
                            .blocking_send(json!({
                                "type": "terminal.output",
                                "sessionId": id,
                                "data": STANDARD.encode(&buffer[..count]),
                            }))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        let wait_outgoing = outgoing;
        let sessions = self.sessions.clone();
        let wait_leaf = leaf;
        tokio::task::spawn_blocking(move || {
            shell.wait();
            let exit_code = child.wait().ok().map(|status| status.exit_code());
            // The reader and this thread race. Without the wait, the exit frame
            // can overtake the last chunk and the browser drops the tail.
            let _ = reader_done.recv_timeout(OUTPUT_DRAIN_TIMEOUT);
            let session_id = wait_id.lock().map(|id| id.clone()).unwrap_or_default();
            if let Some(leaf) = wait_leaf {
                if leaf.oom_killed() {
                    let _ = wait_outgoing.blocking_send(json!({
                        "type": "terminal.error",
                        "sessionId": session_id,
                        "message": oom_notice(leaf.limit()).trim(),
                    }));
                }
                leaf.release();
            }
            let _ = wait_outgoing.blocking_send(json!({
                "type": "terminal.exit",
                "sessionId": session_id,
                "exitCode": exit_code,
            }));
            tokio::runtime::Handle::current().spawn(async move {
                sessions.lock().await.remove(&session_id);
            });
        });
        Ok(())
    }

    async fn attach(
        &self,
        session_id: &str,
        root: &Path,
        cols: u16,
        rows: u16,
        outgoing: mpsc::Sender<Value>,
    ) -> Result<bool, ExeoraError> {
        let mut sessions = self.sessions.lock().await;
        let existing_id = sessions
            .iter()
            .find(|(_, session)| session.root == root)
            .map(|(id, _)| id.clone());
        let Some(existing_id) = existing_id else {
            if sessions.contains_key(session_id) {
                return Err(invalid("That terminal session is already open."));
            }
            return Ok(false);
        };
        let session = sessions
            .remove(&existing_id)
            .expect("the matched terminal session exists");
        if existing_id != session_id
            && let Ok(mut id) = session.id.lock()
        {
            *id = session_id.to_owned();
        }
        sessions.insert(session_id.to_owned(), session);
        drop(sessions);
        let _ = self.resize(session_id, cols, rows).await;
        send_control(
            &outgoing,
            json!({ "type": "terminal.opened", "sessionId": session_id }),
        );
        Ok(true)
    }

    pub async fn input(&self, session_id: &str, data: &[u8]) -> Result<(), ExeoraError> {
        if data.len() > 96_000 {
            return Err(invalid("Terminal input is too large."));
        }
        let session = self.session(session_id).await?;
        session
            .input
            .send((Instant::now(), data.to_vec()))
            .map_err(|_| ExeoraError::tool("Could not write to the terminal."))
    }

    pub async fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<(), ExeoraError> {
        validate_size(cols, rows)?;
        let session = self.session(session_id).await?;
        session
            .master
            .lock()
            .map_err(|_| ExeoraError::tool("Terminal PTY is unavailable."))?
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|error| ExeoraError::tool(format!("Could not resize the terminal: {error}")))
    }

    pub async fn close(&self, session_id: &str) {
        let session = self.sessions.lock().await.remove(session_id);
        if let Some(session) = session {
            self.end(&session);
        }
    }

    pub async fn kill_all(&self) {
        let sessions = {
            let mut sessions = self.sessions.lock().await;
            sessions
                .drain()
                .map(|(_, session)| session)
                .collect::<Vec<_>>()
        };
        for session in sessions {
            self.end(&session);
        }
    }

    pub async fn kill_root(&self, root: &Path) {
        let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let sessions = {
            let mut sessions = self.sessions.lock().await;
            let ids = sessions
                .iter()
                .filter(|(_, session)| session.root == canonical)
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            ids.into_iter()
                .filter_map(|id| sessions.remove(&id))
                .collect::<Vec<_>>()
        };
        for session in sessions {
            self.end(&session);
        }
    }

    /// Ends a session, and remembers its shell until that has ended.
    fn end(&self, session: &TerminalSession) {
        if let Ok(mut ending) = self.ending.lock() {
            ending.retain(|(_, shell)| !shell.is_over());
            ending.push((session.root.clone(), session.shell.clone()));
        }
        end(session);
    }

    /// Before the folder of a workspace is removed: until the shells that were
    /// closed in it have ended, so that they do not go on writing into it.
    pub async fn wait_for_shells(&self, root: &Path) {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let still = || {
            self.ending.lock().is_ok_and(|ending| {
                let mut there = ending.iter();
                there.any(|(of, shell)| *of == root && !shell.is_over())
            })
        };
        let started = Instant::now();
        while still() && started.elapsed() < SHELLS_END_TIMEOUT {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn session(&self, session_id: &str) -> Result<Arc<TerminalSession>, ExeoraError> {
        self.sessions
            .lock()
            .await
            .get(session_id)
            .cloned()
            .ok_or_else(|| invalid("Terminal session was not found."))
    }
}

/// Ends a session: the whole leaf first, which also reaches jobs the shell
/// put in the background, then the shell itself.
fn end(session: &TerminalSession) {
    if let Some(leaf) = &session.leaf {
        leaf.kill();
    }
    if let Ok(mut killer) = session.killer.lock() {
        let _ = killer.kill();
    }
}

/// The shell a wrapped terminal execs into: the user's, or the best one here.
fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|shell| Path::new(shell).exists())
        .unwrap_or_else(|| {
            if Path::new("/bin/bash").exists() {
                "/bin/bash".to_owned()
            } else {
                "/bin/sh".to_owned()
            }
        })
}

fn validate_size(cols: u16, rows: u16) -> Result<(), ExeoraError> {
    if !(20..=500).contains(&cols) || !(5..=300).contains(&rows) {
        return Err(invalid("Terminal size is outside the supported range."));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> ExeoraError {
    ExeoraError::new(ErrorCode::InvalidArguments, message)
}

#[cfg(test)]
mod tests {
    use super::TerminalRegistry;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use tempfile::tempdir;
    use tokio::sync::mpsc;

    /// Gives the shell of a test its temporary project as its home. In the real
    /// one it would write every line that a test types to the history of whoever
    /// runs the tests, and push out their own.
    #[cfg(unix)]
    pub(super) fn live_in(command: &mut portable_pty::CommandBuilder, root: &std::path::Path) {
        for name in [
            "HISTFILE",
            "ZDOTDIR",
            "ENV",
            "BASH_ENV",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ] {
            command.env_remove(name);
        }
        command.env("HOME", root);
        // Without any settings zsh asks which ones to make.
        std::fs::write(root.join(".zshrc"), "").expect("the settings of the shell");
    }

    /// Prints `PRINTED` and leaves, in the shell a terminal opens. What is
    /// typed is echoed as well, so the two are not the same text.
    #[cfg(not(windows))]
    const PRINT_AND_LEAVE: &[u8] = b"printf 'EXEORA_%s\\n' done; exit\n";
    #[cfg(not(windows))]
    const PRINTED: &str = "EXEORA_done";
    #[cfg(windows)]
    const PRINT_AND_LEAVE: &[u8] = b"echo EXEORA_%OS%\r\nexit\r\n";
    #[cfg(windows)]
    const PRINTED: &str = "EXEORA_Windows_NT";

    /// Everything the terminal prints until it ends.
    async fn output_until_exit(
        registry: &TerminalRegistry,
        session: &str,
        incoming: &mut mpsc::Receiver<serde_json::Value>,
    ) -> String {
        let mut output = Vec::new();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while let Some(message) = incoming.recv().await {
                if message["type"] == "terminal.output" {
                    let chunk = STANDARD.decode(message["data"].as_str().unwrap()).unwrap();
                    // Windows asks where the cursor is and waits for the
                    // answer, which a real terminal gives.
                    if String::from_utf8_lossy(&chunk).contains("\u{1b}[6n") {
                        registry.input(session, b"\x1b[1;1R").await.unwrap();
                    }
                    output.extend(chunk);
                }
                if message["type"] == "terminal.exit" {
                    break;
                }
            }
        })
        .await;
        let output = String::from_utf8_lossy(&output).into_owned();
        if ended.is_err() {
            // A test waits for the threads that serve its shells, so with one
            // that goes on it would never end, and never say why.
            registry.kill_all().await;
            panic!("the terminal did not end: {output:?}");
        }
        output
    }

    #[tokio::test]
    async fn opens_an_interactive_pty_at_the_project_root() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let (outgoing, mut incoming) = mpsc::channel(32);
        registry
            .open(
                "session_test".to_owned(),
                directory.path(),
                80,
                24,
                outgoing,
            )
            .await
            .unwrap();
        assert_eq!(incoming.recv().await.unwrap()["type"], "terminal.opened");

        registry
            .input("session_test", PRINT_AND_LEAVE)
            .await
            .unwrap();
        let output = output_until_exit(&registry, "session_test", &mut incoming).await;
        assert!(output.contains(PRINTED), "{output:?}");
        registry.kill_all().await;
    }

    /// Whoever runs the tests keeps their own shell history.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_test_shell_lives_in_its_temporary_project() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let (outgoing, mut incoming) = mpsc::channel(256);
        registry
            .open("home".to_owned(), directory.path(), 200, 24, outgoing)
            .await
            .unwrap();
        let ask = b"printf 'EXEORA_%s_' \"$HOME\" \"$HISTFILE\"; exit\n";
        registry.input("home", ask).await.unwrap();
        let output = output_until_exit(&registry, "home", &mut incoming).await;
        let home = std::fs::canonicalize(directory.path()).unwrap();
        let home = home.to_str().unwrap();
        assert!(output.contains(&format!("EXEORA_{home}_")), "{output:?}");
        // Named by the shell itself or by the settings of the machine.
        let own = format!("EXEORA_{home}/.");
        assert!(
            output.contains("EXEORA__") || output.contains(&own),
            "{output:?}"
        );
        registry.kill_all().await;
    }

    #[tokio::test]
    async fn kills_only_sessions_attached_to_a_removed_root() {
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let (outgoing, mut incoming) = mpsc::channel(32);
        registry
            .open("first".to_owned(), first.path(), 80, 24, outgoing.clone())
            .await
            .unwrap();
        registry
            .open("second".to_owned(), second.path(), 80, 24, outgoing)
            .await
            .unwrap();
        // The first may print before the second is open.
        for _ in 0..2 {
            while incoming.recv().await.unwrap()["type"] != "terminal.opened" {}
        }

        registry.kill_root(first.path()).await;
        assert!(registry.input("first", b"pwd\n").await.is_err());
        assert!(registry.input("second", b"printf ok\n").await.is_ok());
        registry.kill_all().await;
    }

    /// A folder that a shell goes on writing into cannot be removed whole.
    #[cfg(unix)]
    #[tokio::test]
    async fn nothing_is_written_into_a_removed_root_any_more() {
        let registry = TerminalRegistry::with_limits(None);
        let mut terminals = tokio::task::JoinSet::new();
        for number in 0..24 {
            let registry = registry.clone();
            terminals.spawn(async move {
                let directory = tempdir().unwrap();
                let root = directory.path().join("root");
                std::fs::create_dir(&root).unwrap();
                let (outgoing, mut incoming) = mpsc::channel(4096);
                let session = format!("writes{number}");
                registry
                    .open(session.clone(), &root, 80, 24, outgoing)
                    .await
                    .unwrap();
                tokio::spawn(async move { while incoming.recv().await.is_some() {} });
                // Always the same few names, or a slow machine gets a million files.
                let line = b"while :; do i=$(((i+1)%200)); echo > file$i; done\n";
                registry.input(&session, line).await.unwrap();
                while !root.join("file50").exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                registry.kill_root(&root).await;
                registry.wait_for_shells(&root).await;
                std::fs::remove_dir_all(&root).map_err(|error| error.to_string())
            });
        }
        let removed = terminals.join_all().await;
        let failed: Vec<_> = removed
            .iter()
            .filter_map(|one| one.as_ref().err())
            .collect();
        assert!(failed.is_empty(), "{} of 24: {failed:?}", failed.len());
    }

    /// Whoever stops a workspace is the loop that every other terminal waits for,
    /// so only the removal of the folder waits for a shell that is still busy.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_removal_of_a_root_waits_for_its_shells() {
        let directory = tempdir().unwrap();
        let other = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let (outgoing, mut incoming) = mpsc::channel(4096);
        registry
            .open("saves".to_owned(), directory.path(), 80, 24, outgoing)
            .await
            .unwrap();
        tokio::spawn(async move { while incoming.recv().await.is_some() {} });
        // It ends when it may, and says so with its last breath.
        let line =
            b"trap 'while [ ! -e go ]; do sleep 0.05; done; echo > saved' EXIT; echo > ready\n";
        registry.input("saves", line).await.unwrap();
        let file = |name: &str| directory.path().join(name);
        let pause = std::time::Duration::from_millis(5);
        while !file("ready").exists() {
            tokio::time::sleep(pause).await;
        }
        // It cannot end yet, so whoever waits for it waits for all of the time.
        let started = std::time::Instant::now();
        registry.kill_root(directory.path()).await;
        registry.wait_for_shells(other.path()).await;
        let (waited, saved) = (started.elapsed(), file("saved").exists());
        let waiting = registry.clone();
        let root = directory.path().to_owned();
        let removal = tokio::spawn(async move { waiting.wait_for_shells(&root).await });
        std::fs::write(file("go"), "").unwrap();
        removal.await.unwrap();
        // Only now, since a panic waits for the shell to end.
        assert!(waited < super::SHELLS_END_TIMEOUT);
        assert!(!saved);
        assert!(file("saved").exists());
    }

    #[tokio::test]
    async fn opening_does_not_wait_for_a_full_output_channel() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let (outgoing, mut incoming) = mpsc::channel(1);
        outgoing
            .send(serde_json::json!({ "type": "terminal.output" }))
            .await
            .unwrap();
        // The relay loop drains this channel and is also the caller, so an
        // open that awaited room here would never return.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            registry.open("full".to_owned(), directory.path(), 80, 24, outgoing),
        )
        .await
        .expect("open must not block on a full channel")
        .unwrap();
        assert_eq!(incoming.recv().await.unwrap()["type"], "terminal.output");
        assert_eq!(incoming.recv().await.unwrap()["type"], "terminal.opened");
        registry.kill_all().await;
    }

    #[tokio::test]
    async fn sends_the_final_output_before_the_exit() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let (outgoing, mut incoming) = mpsc::channel(256);
        registry
            .open("tail".to_owned(), directory.path(), 80, 24, outgoing)
            .await
            .unwrap();
        registry.input("tail", PRINT_AND_LEAVE).await.unwrap();
        let output = output_until_exit(&registry, "tail", &mut incoming).await;
        assert!(output.contains(PRINTED), "{output:?}");
    }

    #[tokio::test]
    async fn attaches_a_second_open_for_the_same_root() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let (outgoing, mut incoming) = mpsc::channel(32);
        registry
            .open(
                "first".to_owned(),
                directory.path(),
                80,
                24,
                outgoing.clone(),
            )
            .await
            .unwrap();
        registry
            .open("second".to_owned(), directory.path(), 100, 30, outgoing)
            .await
            .unwrap();
        assert_eq!(incoming.recv().await.unwrap()["type"], "terminal.opened");
        assert_eq!(incoming.recv().await.unwrap()["type"], "terminal.opened");
        assert!(registry.input("first", b"pwd\n").await.is_err());
        assert!(registry.input("second", b"printf ok\n").await.is_ok());
        registry.kill_all().await;
    }

    /// Keys that were typed one after another can arrive together, and a shell
    /// at its prompt must not lose the one that comes behind a Ctrl+C.
    #[cfg(unix)]
    async fn runs_what_is_typed_right_after_an_interrupt(shell: &str) {
        const ROUNDS: usize = 10;
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let (outgoing, mut incoming) = mpsc::channel(4096);
        registry
            .open("keys".to_owned(), directory.path(), 80, 24, outgoing)
            .await
            .unwrap();
        let print = |round: usize| format!("printf 'EXEORA_%s_\\n' {round}\n");
        // Without the files of whoever runs this.
        for keys in [format!("exec {shell}\n"), print(0)] {
            registry.input("keys", keys.as_bytes()).await.unwrap();
        }
        for round in 0..=ROUNDS {
            // Until the command before has run, and then to the next prompt,
            // which is there once nothing was printed for a while.
            let ran = format!("EXEORA_{round}_");
            let mut output = String::new();
            loop {
                let there = output.contains(&ran);
                let quiet = std::time::Duration::from_millis(if there { 400 } else { 10_000 });
                let Ok(message) = tokio::time::timeout(quiet, incoming.recv()).await else {
                    // Before a panic, which would wait for the shell to end.
                    if !there {
                        registry.kill_all().await;
                    }
                    assert!(there, "round {round} was lost: {output:?}");
                    break;
                };
                let message = message.expect("the shell is still there");
                if message["type"] == "terminal.output" {
                    let chunk = STANDARD.decode(message["data"].as_str().unwrap()).unwrap();
                    output.push_str(&String::from_utf8_lossy(&chunk));
                }
            }
            // Also behind a command that has to be stopped, and many of them.
            let before: &[u8] = [b"", &b"sleep 30\n"[..], &[3; 60]][round % 3];
            for keys in [before, b"\x03", print(round + 1).as_bytes()] {
                registry.input("keys", keys).await.unwrap();
            }
        }
        registry.kill_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_runs_what_is_typed_right_after_an_interrupt() {
        runs_what_is_typed_right_after_an_interrupt("bash --norc --noprofile -i").await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn zsh_runs_what_is_typed_right_after_an_interrupt() {
        // Not every machine has it; macOS does.
        let known = std::process::Command::new("zsh").arg("--version").output();
        if known.is_ok_and(|output| output.status.success()) {
            runs_what_is_typed_right_after_an_interrupt("zsh -f -i").await;
        }
    }
}
