use super::{
    flow::Flow,
    keys::{Keys, Printed, Typed, mode_of},
};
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
/// How far a frame of a busy shell is filled. The relay replays the last 32 kB
/// of frames, which two of these fill, so that opening a terminal again shows
/// as much of a busy one as of a quiet one.
#[cfg(target_os = "linux")]
const BUSY_CHUNK_BYTES: usize = 12 * 1024;
/// A shell that printed this much without a pause is busy. The echo of a key,
/// and most of what a person waits for, is less and goes out at once.
#[cfg(target_os = "linux")]
const BUSY_BYTES: usize = 4 * 1024;
/// How long a busy shell gets to print more for the same frame. A read that
/// had to wait for longer is the end of a pause.
#[cfg(target_os = "linux")]
const BUSY_WAIT: Duration = Duration::from_millis(2);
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
    /// Holds the reader back while the viewer is behind.
    flow: Arc<Flow>,
}

/// Fills the frames of a busy shell, which prints about a kilobyte at a time.
/// A frame costs the relay the same however little is in it, and a quick viewer
/// would wait for the relay.
#[cfg(target_os = "linux")]
struct FrameFiller {
    /// A descriptor of its own, since the session can be closed meanwhile.
    master: Option<std::os::fd::OwnedFd>,
    /// What was printed since the last pause.
    unbroken: usize,
}

#[cfg(target_os = "linux")]
impl FrameFiller {
    fn new(master: &(dyn MasterPty + Send)) -> Self {
        use std::os::fd::BorrowedFd;
        let master = master.as_raw_fd().and_then(|fd| {
            // SAFETY: `master` keeps the descriptor open during this call.
            unsafe { BorrowedFd::borrow_raw(fd) }
                .try_clone_to_owned()
                .ok()
        });
        Self {
            master,
            unbroken: 0,
        }
    }

    /// Reads on after `count` bytes for as long as the shell has more. Returns
    /// how many there are then.
    fn fill(
        &mut self,
        reader: &mut dyn Read,
        buffer: &mut [u8],
        mut count: usize,
        waited: Duration,
    ) -> usize {
        if waited > BUSY_WAIT {
            self.unbroken = 0;
        }
        self.unbroken += count;
        while count < BUSY_CHUNK_BYTES && self.more_comes() {
            let read = reader
                .read(&mut buffer[count..BUSY_CHUNK_BYTES])
                .unwrap_or(0);
            if read == 0 {
                break;
            }
            count += read;
            self.unbroken += read;
        }
        count
    }

    /// Whether a read would return at once: now or, for a shell that is busy,
    /// in a moment. Unsure is no.
    fn more_comes(&self) -> bool {
        use std::os::fd::AsRawFd;
        let Some(master) = &self.master else {
            return false;
        };
        let wait = if self.unbroken >= BUSY_BYTES {
            BUSY_WAIT
        } else {
            Duration::ZERO
        };
        let mut poll = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one entry, which outlives the call, for an open descriptor.
        let ready = unsafe { libc::poll(&raw mut poll, 1, wait.as_millis() as libc::c_int) };
        ready == 1 && poll.revents & libc::POLLIN != 0
    }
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
        flow: bool,
        outgoing: mpsc::Sender<Value>,
    ) -> Result<(), ExeoraError> {
        let _opening = self.opening.lock().await;
        validate_size(cols, rows)?;
        let root = std::fs::canonicalize(root).map_err(|_| {
            ExeoraError::new(ErrorCode::PathNotFound, "Project root was not found.")
        })?;
        if self
            .attach(&session_id, &root, cols, rows, flow, outgoing.clone())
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
        let flow = Arc::new(Flow::new(flow));
        let printed = Printed::held_by(flow.clone());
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
            let reader = printed.counting(reader);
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
        #[cfg(target_os = "linux")]
        let mut filler = FrameFiller::new(master.as_ref());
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
            flow: flow.clone(),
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
        let read_flow = flow.clone();
        let (drained, reader_done) = std_mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let _drained = drained;
            let mut buffer = vec![0_u8; OUTPUT_CHUNK_BYTES];
            loop {
                read_flow.wait_for_room();
                #[cfg(target_os = "linux")]
                let paced = read_flow.is_on().then(std::time::Instant::now);
                #[cfg(target_os = "linux")]
                let most = if paced.is_some() {
                    BUSY_CHUNK_BYTES
                } else {
                    OUTPUT_CHUNK_BYTES
                };
                #[cfg(not(target_os = "linux"))]
                let most = OUTPUT_CHUNK_BYTES;
                match reader.read(&mut buffer[..most]) {
                    Ok(0) | Err(_) => break,
                    // Nobody at the other end any more: the CLI stops.
                    Ok(_) if read_flow.is_closed() && read_outgoing.is_closed() => break,
                    Ok(_) if read_flow.is_closed() => {}
                    Ok(count) => {
                        #[cfg(target_os = "linux")]
                        let count = match paced {
                            Some(started) => {
                                filler.fill(&mut reader, &mut buffer, count, started.elapsed())
                            }
                            None => count,
                        };
                        let id = session_key.lock().map(|id| id.clone()).unwrap_or_default();
                        let data = STANDARD.encode(&buffer[..count]);
                        let position = read_flow.send(data.len());
                        let mut frame = json!({
                            "type": "terminal.output",
                            "sessionId": id,
                            "data": data,
                        });
                        if let Some(position) = position {
                            frame["position"] = position.into();
                        }
                        if read_outgoing.blocking_send(frame).is_err() {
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
            flow.end();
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
        flow: bool,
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
        session.flow.watch(flow);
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

    /// The viewer has shown the output up to `position`; without one, nobody
    /// is watching. Never an error: the terminal may be over by now.
    pub async fn shown(&self, session_id: &str, position: Option<u64>) {
        let session = self.sessions.lock().await.get(session_id).cloned();
        match (session, position) {
            (Some(session), Some(position)) => session.flow.shown(position),
            (Some(session), None) => session.flow.leave(),
            (None, _) => {}
        }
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
    session.flow.close();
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
    use super::{TerminalRegistry, end};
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
        text_of(&frames_until_exit(registry, session, incoming).await)
    }

    fn text_of(frames: &[serde_json::Value]) -> String {
        let mut output = Vec::new();
        for frame in frames {
            output.extend(STANDARD.decode(frame["data"].as_str().unwrap()).unwrap());
        }
        String::from_utf8_lossy(&output).into_owned()
    }

    /// The same as the frames that carry it. The shell's exit is the end, since
    /// on Windows its terminal can stay open for longer.
    async fn frames_until_exit(
        registry: &TerminalRegistry,
        session: &str,
        incoming: &mut mpsc::Receiver<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        let mut frames = Vec::new();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while let Some(message) = incoming.recv().await {
                if message["type"] == "terminal.output" {
                    let chunk = STANDARD.decode(message["data"].as_str().unwrap()).unwrap();
                    // Windows asks where the cursor is and waits for the
                    // answer, which a real terminal gives.
                    if String::from_utf8_lossy(&chunk).contains("\u{1b}[6n") {
                        registry.input(session, b"\x1b[1;1R").await.unwrap();
                    }
                    frames.push(message);
                } else if message["type"] == "terminal.exit" {
                    break;
                }
            }
        })
        .await;
        if ended.is_err() {
            // A test waits for the threads that serve its shells, so with one
            // that goes on it would never end, and never say why.
            registry.kill_all().await;
            panic!("the terminal did not end: {:?}", text_of(&frames));
        }
        frames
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
                false,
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
            .open(
                "home".to_owned(),
                directory.path(),
                200,
                24,
                false,
                outgoing,
            )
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
            .open(
                "first".to_owned(),
                first.path(),
                80,
                24,
                false,
                outgoing.clone(),
            )
            .await
            .unwrap();
        registry
            .open("second".to_owned(), second.path(), 80, 24, false, outgoing)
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
                    .open(session.clone(), &root, 80, 24, number % 2 == 0, outgoing)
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
            .open(
                "saves".to_owned(),
                directory.path(),
                80,
                24,
                false,
                outgoing,
            )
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
            registry.open("full".to_owned(), directory.path(), 80, 24, false, outgoing),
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
            .open("tail".to_owned(), directory.path(), 80, 24, false, outgoing)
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
                false,
                outgoing.clone(),
            )
            .await
            .unwrap();
        registry
            .open(
                "second".to_owned(),
                directory.path(),
                100,
                30,
                false,
                outgoing,
            )
            .await
            .unwrap();
        assert_eq!(incoming.recv().await.unwrap()["type"], "terminal.opened");
        assert_eq!(incoming.recv().await.unwrap()["type"], "terminal.opened");
        assert!(registry.input("first", b"pwd\n").await.is_err());
        assert!(registry.input("second", b"printf ok\n").await.is_ok());
        registry.kill_all().await;
    }

    /// Reads what the terminal prints until nothing came for a while, once it
    /// is past a position. The raw output, and the last position.
    #[cfg(unix)]
    async fn output_until_quiet(
        incoming: &mut mpsc::Receiver<serde_json::Value>,
        past: u64,
    ) -> (Vec<u8>, u64) {
        let (mut output, mut last) = (Vec::new(), 0);
        let started = std::time::Instant::now();
        loop {
            // Longer than any window takes: nothing holds this output.
            assert!(started.elapsed() < 120 * QUIET, "it never stops");
            // A login shell can take seconds to start on a busy machine.
            let limit = if last > past { QUIET } else { 40 * QUIET };
            let Ok(Some(message)) = tokio::time::timeout(limit, incoming.recv()).await else {
                return (output, last);
            };
            if message["type"] == "terminal.output" {
                output.extend(STANDARD.decode(message["data"].as_str().unwrap()).unwrap());
                let position = message["position"].as_u64().unwrap_or_default();
                if position <= last {
                    return (output, 0);
                }
                last = position;
            }
        }
    }

    #[cfg(unix)]
    const QUIET: std::time::Duration = std::time::Duration::from_millis(500);

    /// Less than any window, and more than a shell says when it starts.
    #[cfg(unix)]
    const FLOWING: u64 = 100_000;

    /// Kills the shells of a test that fails, which it would wait for.
    struct Ended(TerminalRegistry);

    impl Drop for Ended {
        fn drop(&mut self) {
            if let Ok(mut sessions) = self.0.sessions.try_lock() {
                sessions.drain().for_each(|(_, session)| end(&session));
            }
        }
    }

    /// A shell that never stops printing numbered lines, open and held.
    #[cfg(unix)]
    async fn held_terminal(
        registry: &TerminalRegistry,
        root: &std::path::Path,
    ) -> (mpsc::Receiver<serde_json::Value>, Vec<u8>, u64) {
        let (outgoing, mut incoming) = mpsc::channel(4096);
        registry
            .open("held".to_owned(), root, 80, 24, true, outgoing)
            .await
            .unwrap();
        registry
            .input("held", b"stty -echo; echo; seq 1 100000000\n")
            .await
            .unwrap();
        let (output, last) = output_until_quiet(&mut incoming, FLOWING).await;
        assert!((500_000..2_000_000).contains(&last), "{last}");
        (incoming, output, last)
    }

    /// The numbers from the first line that `seq` printed on, one a line.
    #[cfg(unix)]
    fn assert_counts_up(output: &[u8]) {
        let text = String::from_utf8_lossy(output);
        let start = text.find("\n1\r\n2\r\n").expect("the first lines") + 1;
        let lines: Vec<&str> = text[start..].split("\r\n").collect();
        assert!(lines.len() > 1_000);
        let is_number = |line: &str| line.chars().all(|digit| digit.is_ascii_digit());
        for (at, line) in lines.iter().enumerate() {
            let number = (at + 1).to_string();
            let is_last = !lines.get(at + 1).is_some_and(|next| is_number(next));
            if is_last {
                // Cut by the window, or by the key: the terminal itself drops
                // what a command it interrupts had not printed yet.
                assert!(number.starts_with(line) || !is_number(line), "{line}");
                break;
            }
            assert_eq!(*line, number);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keys_reach_a_shell_whose_output_is_held() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let _ended = Ended(registry.clone());
        let (mut incoming, mut output, last) = held_terminal(&registry, directory.path()).await;

        registry.resize("held", 100, 30).await.unwrap();
        registry.input("held", b"\x03").await.unwrap();
        tokio::time::sleep(QUIET).await;
        registry
            .input("held", b"printf 'EXEORA_%s\\n' stopped\n")
            .await
            .unwrap();
        // Still held: the viewer has shown nothing.
        assert!(incoming.try_recv().is_err());
        registry.shown("held", Some(last)).await;
        let (rest, _) = output_until_quiet(&mut incoming, last).await;
        // The shell stopped where it was: little came after what was held.
        assert!(rest.len() < 100_000, "{}", rest.len());
        output.extend(rest);
        assert_counts_up(&output);
        assert!(String::from_utf8_lossy(&output).contains("EXEORA_stopped"));
        registry.kill_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_held_terminal_ends_when_it_is_closed_and_frees_its_reader() {
        for all in [false, true] {
            let directory = tempdir().unwrap();
            let registry = TerminalRegistry::with_limits(None);
            let _ended = Ended(registry.clone());
            let (mut incoming, _, _) = held_terminal(&registry, directory.path()).await;
            if all {
                registry.kill_all().await;
            } else {
                registry.close("held").await;
            }
            // The channel ends once the reader and the waiter let go of it.
            let ended = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while incoming.recv().await.is_some() {}
            });
            ended.await.expect("both threads end");
            assert_eq!(registry.len().await, 0);
        }
    }

    /// However it is closed: nothing of what it held or still prints goes out,
    /// and the shell is over soon, also when it prints by itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_held_terminal_that_is_closed_sends_only_its_exit() {
        for (way, typed) in [
            ("close", "yes"),
            ("all", "while :; do echo again; done"),
            ("root", "yes"),
        ] {
            let directory = tempdir().unwrap();
            let registry = TerminalRegistry::with_limits(None);
            let _ended = Ended(registry.clone());
            let mut incoming = held_by(&registry, directory.path(), typed).await;
            match way {
                "close" => registry.close("held").await,
                "all" => registry.kill_all().await,
                _ => {
                    registry.kill_root(directory.path()).await;
                    // Its folder goes next, and must not wait for a viewer.
                    let started = std::time::Instant::now();
                    registry.wait_for_shells(directory.path()).await;
                    assert!(started.elapsed() < super::SHELLS_END_TIMEOUT);
                }
            }
            let rest = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let mut rest = Vec::new();
                while let Some(message) = incoming.recv().await {
                    rest.push(message["type"].as_str().unwrap().to_owned());
                }
                rest
            });
            let rest = rest.await.expect("the shell and both threads end");
            assert_eq!(rest, ["terminal.exit"], "{way}");
        }
    }

    /// A program in front may print a lot while it saves, more than a terminal
    /// takes when nobody reads it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_can_print_and_save_after_its_held_terminal_is_closed() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let _ended = Ended(registry.clone());
        let front =
            "trap 'yes | head -200000; echo > saved; exit' HUP\nwhile :; do echo again; done\n";
        std::fs::write(directory.path().join("front"), front).unwrap();
        let _incoming = held_by(&registry, directory.path(), "sh ./front").await;
        registry.close("held").await;
        let saved = directory.path().join("saved");
        for _ in 0..500 {
            if saved.exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("it could not save");
    }

    /// The CLI stops: nobody takes any output any more, and a command that wants
    /// no hangup must not hold up the end.
    #[cfg(unix)]
    #[test]
    fn a_held_terminal_does_not_hold_up_the_end_of_the_cli() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let directory = tempdir().unwrap();
        runtime.block_on(async {
            let registry = TerminalRegistry::with_limits(None);
            let typed = "trap '' HUP; yes";
            let _incoming = held_by(&registry, directory.path(), typed).await;
            registry.kill_all().await;
        });
        let (ended, end) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(runtime);
            let _ = ended.send(());
        });
        // Not joined, so that a fault fails here instead of waiting for ever.
        end.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the threads of the terminal end");
    }

    /// A terminal whose viewer shows nothing, held behind what this prints.
    #[cfg(unix)]
    async fn held_by(
        registry: &TerminalRegistry,
        root: &std::path::Path,
        typed: &str,
    ) -> mpsc::Receiver<serde_json::Value> {
        let (outgoing, mut incoming) = mpsc::channel(4096);
        registry
            .open("held".to_owned(), root, 80, 24, true, outgoing)
            .await
            .unwrap();
        let typed = format!("{typed}\n");
        registry.input("held", typed.as_bytes()).await.unwrap();
        output_until_quiet(&mut incoming, FLOWING).await;
        incoming
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_output_goes_on_once_the_viewer_left() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let _ended = Ended(registry.clone());
        let (mut incoming, mut output, last) = held_terminal(&registry, directory.path()).await;

        registry.shown("held", None).await;
        // Long before the reader would give up on a viewer that is only silent.
        let more = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut position = last;
            while position < last + 1_000_000 {
                let message = incoming.recv().await.unwrap();
                output.extend(STANDARD.decode(message["data"].as_str().unwrap()).unwrap());
                position = message["position"].as_u64().unwrap();
            }
        });
        more.await.expect("the shell goes on");
        assert_counts_up(&output);
        registry.kill_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_output_goes_on_after_a_takeover() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let _ended = Ended(registry.clone());
        let (mut incoming, mut output, last) = held_terminal(&registry, directory.path()).await;

        // One that answers, under the same or another session.
        let (outgoing, _unused) = mpsc::channel(8);
        registry
            .open("next".to_owned(), directory.path(), 80, 24, true, outgoing)
            .await
            .unwrap();
        // The first viewer's late answer is not for this session any more.
        registry.shown("held", Some(last)).await;
        let (more, second) = output_until_quiet(&mut incoming, last + FLOWING).await;
        assert!(second > last && second - last < 2_000_000, "{second}");
        output.extend(more);
        assert_counts_up(&output);

        // One that does not: the output is not numbered and waits for nobody.
        let (outgoing, _unused) = mpsc::channel(8);
        registry
            .open("old".to_owned(), directory.path(), 80, 24, false, outgoing)
            .await
            .unwrap();
        let on = tokio::time::timeout(120 * QUIET, async {
            let mut bytes = 0;
            while bytes < 3_000_000 {
                let message = incoming.recv().await.unwrap();
                bytes += message["data"].as_str().map_or(0, str::len);
                if message["type"] == "terminal.output" && bytes > 100_000 {
                    assert!(message.get("position").is_none());
                }
            }
        });
        on.await.expect("the output goes on");
        registry.kill_all().await;
    }

    /// A gateway or a page that does not know the pace gets what it always got.
    #[tokio::test]
    async fn output_that_nobody_paces_is_framed_as_ever() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let _ended = Ended(registry.clone());
        let (outgoing, mut incoming) = mpsc::channel(256);
        registry
            .open(
                "plain".to_owned(),
                directory.path(),
                80,
                24,
                false,
                outgoing,
            )
            .await
            .unwrap();
        // Answers nobody asked for, and the word that the viewer left.
        for position in [Some(1), Some(u64::MAX), None] {
            registry.shown("plain", position).await;
        }
        #[cfg(target_os = "linux")]
        registry.input("plain", b"seq 1 20000\n").await.unwrap();
        registry.input("plain", PRINT_AND_LEAVE).await.unwrap();
        let frames = frames_until_exit(&registry, "plain", &mut incoming).await;
        assert!(!frames.is_empty());
        for frame in frames {
            let data = frame["data"].as_str().unwrap();
            let before =
                format!(r#"{{"data":"{data}","sessionId":"plain","type":"terminal.output"}}"#);
            assert_eq!(frame.to_string(), before);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_busy_shell_fills_its_frames_and_loses_nothing() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let _ended = Ended(registry.clone());
        let (outgoing, mut incoming) = mpsc::channel(8);
        registry
            .open("busy".to_owned(), directory.path(), 80, 24, true, outgoing)
            .await
            .unwrap();
        registry
            .input(
                "busy",
                b"stty -echo; echo; seq 1 100000; printf 'EXEORA_%s\\n' done\n",
            )
            .await
            .unwrap();
        let (mut output, mut largest, mut frames) = (Vec::new(), 0, 0);
        // The prompt that follows can be in the same frame, however long it is.
        let tail = super::BUSY_CHUNK_BYTES + 100;
        while !String::from_utf8_lossy(&output[output.len().saturating_sub(tail)..])
            .contains("EXEORA_done")
        {
            let message = tokio::time::timeout(40 * QUIET, incoming.recv())
                .await
                .expect("more output")
                .unwrap();
            if message["type"] == "terminal.output" {
                registry.shown("busy", message["position"].as_u64()).await;
                let chunk = STANDARD.decode(message["data"].as_str().unwrap()).unwrap();
                largest = largest.max(chunk.len());
                frames += 1;
                output.extend(chunk);
            }
        }
        assert!(largest <= super::BUSY_CHUNK_BYTES);
        // A terminal hands its output over in pieces of about a kilobyte.
        assert!(output.len() / frames > 3_000, "{frames}");
        assert_counts_up(&output);
        assert!(String::from_utf8_lossy(&output).contains("\n100000\r\n"));
    }

    /// Nothing is held back for a frame that could be fuller.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn what_a_quiet_shell_prints_goes_out_at_once() {
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let _ended = Ended(registry.clone());
        let (outgoing, mut incoming) = mpsc::channel(256);
        registry
            .open("quiet".to_owned(), directory.path(), 80, 24, true, outgoing)
            .await
            .unwrap();
        registry
            .input("quiet", b"stty -echo; printf 'EXEORA_%s' ready; cat\n")
            .await
            .unwrap();
        let mut output = Vec::new();
        for ending in ["EXEORA_ready", "one\r\n", "two\r\n"] {
            if !ending.starts_with("EXEORA") {
                registry
                    .input("quiet", ending.trim_end().as_bytes())
                    .await
                    .unwrap();
                registry.input("quiet", b"\n").await.unwrap();
            }
            // No more output follows, so a reader that waited for some would
            // never hand this on.
            while !String::from_utf8_lossy(&output).ends_with(ending) {
                let message = tokio::time::timeout(40 * QUIET, incoming.recv());
                let message = message.await.expect("the output").unwrap();
                if message["type"] == "terminal.output" {
                    output.extend(STANDARD.decode(message["data"].as_str().unwrap()).unwrap());
                }
            }
        }
        registry.kill_all().await;
    }

    /// Until it goes well once. A shell that stands still for longer than a key
    /// is held, on a machine that is busy enough, does lose keys. One whose keys
    /// are not kept apart loses some every time.
    #[cfg(unix)]
    async fn once_in_a_few_tries(once: impl AsyncFn() -> Result<(), String>) {
        let mut lost = Vec::new();
        while lost.len() < 4 {
            match once().await {
                Ok(()) => return,
                Err(what) => lost.push(what),
            }
        }
        panic!("every time: {lost:#?}");
    }

    /// Keys that were typed one after another can arrive together, and a shell
    /// at its prompt must not lose the one that comes behind a Ctrl+C.
    #[cfg(unix)]
    async fn runs_what_is_typed_right_after_an_interrupt(shell: &str) -> Result<(), String> {
        const ROUNDS: usize = 10;
        let directory = tempdir().unwrap();
        let registry = TerminalRegistry::with_limits(None);
        let (outgoing, mut incoming) = mpsc::channel(4096);
        registry
            .open("keys".to_owned(), directory.path(), 80, 24, false, outgoing)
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
                    if !there {
                        registry.kill_all().await;
                        return Err(format!("round {round} was lost: {output:?}"));
                    }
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
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_runs_what_is_typed_right_after_an_interrupt() {
        let shell = "bash --norc --noprofile -i";
        once_in_a_few_tries(async || runs_what_is_typed_right_after_an_interrupt(shell).await)
            .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn zsh_runs_what_is_typed_right_after_an_interrupt() {
        // Not every machine has it; macOS does.
        let known = std::process::Command::new("zsh").arg("--version").output();
        if known.is_ok_and(|output| output.status.success()) {
            let shell = "zsh -f -i";
            once_in_a_few_tries(async || runs_what_is_typed_right_after_an_interrupt(shell).await)
                .await;
        }
    }

    /// The same while the output is held for a viewer that is behind, and only
    /// what the shell answers to a key is read: first with a command that never stops
    /// printing, then at the prompt behind its output. What ran is in a file,
    /// since a Ctrl+C throws away what was printed and not read.
    #[cfg(unix)]
    async fn a_held_terminal_loses_no_key(shell: &str) -> Result<(), String> {
        let directory = tempdir().unwrap();
        let ran = directory.path().join("ran");
        let registry = TerminalRegistry::with_limits(None);
        let _ended = Ended(registry.clone());
        let (outgoing, mut incoming) = mpsc::channel(4096);
        registry
            .open("held".to_owned(), directory.path(), 80, 24, true, outgoing)
            .await
            .unwrap();
        let note = |round: usize| format!("echo {round} >> ran\n");
        let until_noted = async |rounds: usize| {
            let expected: String = (0..=rounds).map(|round| format!("{round}\n")).collect();
            for _ in 0..1_000 {
                let noted = std::fs::read_to_string(&ran).unwrap_or_default();
                if noted == expected {
                    return Ok(());
                }
                if !expected.starts_with(&noted) {
                    return Err(format!("a round was lost: {noted:?}"));
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            Err(format!("round {rounds} was lost"))
        };
        for keys in [format!("exec {shell}\n"), note(0)] {
            registry.input("held", keys.as_bytes()).await.unwrap();
        }
        until_noted(0).await?;
        registry.input("held", b"seq 1 100000000\n").await.unwrap();
        let (_, last) = output_until_quiet(&mut incoming, FLOWING).await;
        for round in 1..=5 {
            registry
                .input("held", format!("\x03{}", note(round)).as_bytes())
                .await
                .unwrap();
            until_noted(round).await?;
            // Back at the prompt.
            tokio::time::sleep(QUIET).await;
        }
        // A Ctrl+C that is held down arrives faster than a held terminal can
        // answer, and what is typed behind it must not wait for all of them.
        for _ in 0..60 {
            registry.input("held", b"\x03").await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let typed = std::time::Instant::now();
        registry.input("held", note(6).as_bytes()).await.unwrap();
        until_noted(6).await?;
        // One after another they would take about five seconds.
        let waited = typed.elapsed();
        if waited >= std::time::Duration::from_secs(2) {
            return Err(format!("it waited for {waited:?}"));
        }
        // Commands with a Ctrl+C behind each, all at once and one key a message
        // as a page sends them. Any that waits for too long would be left out.
        for round in 7..=17 {
            let typed = note(round).replace('\n', if round < 17 { "\r\x03" } else { "\r" });
            for key in typed.as_bytes().chunks(1) {
                registry.input("held", key).await.unwrap();
            }
        }
        until_noted(17).await?;
        // Hardly anything went out: the terminal was held all the time.
        let mut bytes = 0;
        while let Ok(message) = incoming.try_recv() {
            bytes += message["data"].as_str().unwrap().len();
        }
        assert!(bytes < 200_000, "{bytes}");
        registry.shown("held", Some(last)).await;
        registry
            .input("held", format!("\x03{}", note(18)).as_bytes())
            .await
            .unwrap();
        until_noted(18).await?;
        registry.kill_all().await;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_loses_no_key_while_its_output_is_held() {
        let shell = "bash --norc --noprofile -i";
        once_in_a_few_tries(async || a_held_terminal_loses_no_key(shell).await).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn zsh_loses_no_key_while_its_output_is_held() {
        let known = std::process::Command::new("zsh").arg("--version").output();
        if known.is_ok_and(|output| output.status.success()) {
            once_in_a_few_tries(async || a_held_terminal_loses_no_key("zsh -f -i").await).await;
        }
    }
}
