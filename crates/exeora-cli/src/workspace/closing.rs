//! Closing a terminal: the shell gets a hangup, as when a window is closed.
//!
//! The shell passes it on to its jobs, and when it ends the system sends one to
//! whatever has the terminal then. A command that has just begun is in neither
//! place for a moment: the shell does not know it as a job yet, and it does not
//! have the terminal yet. Closed at that moment, it would live on without
//! anybody to end it, and one that has only just got the terminal can still
//! miss the hangup. So it waits until the shell has handed the terminal over or
//! is back at its prompt, and nothing has changed for a moment.
//!
//! Nobody else is sent anything. What a person left running on purpose shares
//! its group with other processes in ways that only they know.

use portable_pty::{Child, ChildKiller, MasterPty};
use std::{
    any::Any,
    io::Result,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// A shell can be busy with something of its own for as long as it likes.
const AT_MOST: Duration = Duration::from_millis(200);
const LOOK_AGAIN: Duration = Duration::from_millis(1);

/// How many hangups still wait.
static WAITING: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
struct Waiting;

#[cfg(unix)]
impl Waiting {
    fn new() -> Self {
        WAITING.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

#[cfg(unix)]
impl Drop for Waiting {
    fn drop(&mut self) {
        WAITING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Before the process ends without a wait for its threads: until the hangups
/// are out, which is at once when no terminal was just closed.
pub fn finish() {
    let started = Instant::now();
    while WAITING.load(Ordering::Acquire) > 0 && started.elapsed() < 2 * AT_MOST {
        std::thread::sleep(LOOK_AGAIN);
    }
}

/// Hangs up the shell of a terminal.
pub(crate) struct Closing {
    shell: Shell,
    /// The keys end with the terminal, and their end ends a shell at its prompt
    /// as well. That must not come before the hangup, which its jobs get too.
    keys: Arc<dyn Any + Send + Sync>,
    /// Let go of with the hangup. While anybody has the terminal open and nobody
    /// reads it, a command that prints would wait for ever.
    #[cfg(unix)]
    terminal: Option<Arc<unix::Terminal>>,
}

/// Whether a terminal is over: closed, or without its shell.
#[derive(Clone, Default)]
pub(crate) struct Over(Arc<AtomicBool>);

impl Over {
    pub(crate) fn set(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(crate) fn is_set(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// A shell, for as long as its number is its own.
#[derive(Clone)]
pub(crate) struct Shell(Arc<Inner>);

struct Inner {
    /// Taken away before the number of the shell is given back to the system,
    /// which may give it to another process at once.
    killer: Mutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    /// Keys that still wait for a shell that is closed or gone go nowhere.
    over: Over,
    #[cfg(unix)]
    number: Option<libc::pid_t>,
}

fn main_rule() -> bool {
    std::env::var_os("CLOSE_RULE").is_some_and(|rule| rule == "main")
}

impl Closing {
    pub(crate) fn new(
        shell: &(dyn Child + Send + Sync),
        master: &(dyn MasterPty + Send),
        keys: impl Send + Sync + 'static,
        over: Over,
    ) -> Self {
        #[cfg(not(unix))]
        let _ = master;
        #[cfg(unix)]
        let number = shell.process_id().and_then(|number| number.try_into().ok());
        Self {
            shell: Shell(Arc::new(Inner {
                killer: Mutex::new(Some(shell.clone_killer())),
                over,
                #[cfg(unix)]
                number,
            })),
            keys: Arc::new(keys),
            #[cfg(unix)]
            terminal: number
                // Only in this probe: main keeps no copy of the terminal.
                .filter(|_| !main_rule())
                .and_then(|shell| unix::Terminal::of(shell, master))
                .map(Arc::new),
        }
    }

    pub(crate) fn shell(&self) -> Shell {
        self.shell.clone()
    }
}

impl Shell {
    /// Waits for the shell to end, without giving its number back. From here on
    /// it gets no hangup any more.
    pub(crate) fn wait(&self) {
        #[cfg(unix)]
        if let Some(number) = self.0.number {
            unix::wait_for(number);
            self.lock().take();
            if !main_rule() {
                self.0.over.set();
            }
        }
    }

    fn hang_up(&self) -> Result<()> {
        self.lock().as_mut().map_or(Ok(()), |killer| killer.kill())
    }

    fn lock(&self) -> MutexGuard<'_, Option<Box<dyn ChildKiller + Send + Sync>>> {
        self.0
            .killer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl std::fmt::Debug for Closing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Closing")
    }
}

impl ChildKiller for Closing {
    /// Whoever closes the terminal does not wait for any of this. No more keys
    /// are written from here on.
    fn kill(&mut self) -> Result<()> {
        // Only in this probe: main's rule.
        if main_rule() {
            return self.shell.hang_up();
        }
        self.shell.0.over.set();
        #[cfg(unix)]
        if let Some(terminal) = self.terminal.take() {
            let (shell, keys) = (self.shell(), self.keys.clone());
            let waiting = Waiting::new();
            let later = std::thread::Builder::new().spawn(move || {
                unix::wait_until_handed_over(|| terminal.foreground());
                drop(terminal);
                let _ = shell.hang_up();
                drop(keys);
                drop(waiting);
            });
            if later.is_ok() {
                return Ok(());
            }
        }
        self.shell.hang_up()
    }

    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(Self {
            shell: self.shell(),
            keys: self.keys.clone(),
            #[cfg(unix)]
            terminal: self.terminal.clone(),
        })
    }
}

#[cfg(unix)]
mod unix {
    use super::{AT_MOST, LOOK_AGAIN};
    use portable_pty::MasterPty;
    use std::{
        mem::MaybeUninit,
        os::fd::{AsRawFd, BorrowedFd, OwnedFd},
        time::{Duration, Instant},
    };

    /// Also for a key that the shell has not read yet.
    pub(super) const QUIET: Duration = Duration::from_millis(20);

    /// Until the same group has had the terminal for a moment.
    pub(super) fn wait_until_handed_over(foreground: impl Fn() -> Option<libc::pid_t>) {
        let started = Instant::now();
        let (mut since, mut last) = (started, foreground());
        while started.elapsed() < AT_MOST && since.elapsed() < QUIET {
            std::thread::sleep(LOOK_AGAIN);
            let now = foreground();
            if now.is_none() || now != last {
                (since, last) = (Instant::now(), now);
            }
        }
    }

    pub(super) struct Terminal {
        master: OwnedFd,
        shell: libc::pid_t,
    }

    impl Terminal {
        pub(super) fn of(shell: libc::pid_t, master: &(dyn MasterPty + Send)) -> Option<Self> {
            // SAFETY: `master` keeps the descriptor open during this call.
            let master = unsafe { BorrowedFd::borrow_raw(master.as_raw_fd()?) };
            let master = master.try_clone_to_owned().ok()?;
            Some(Self { master, shell })
        }

        /// The group that has the terminal. None while the shell has taken a
        /// line and has the terminal itself: it is about to start a command, or
        /// busy with something of its own. At its prompt it reads key by key.
        pub(super) fn foreground(&self) -> Option<libc::pid_t> {
            let terminal = self.master.as_raw_fd();
            let mut state = MaybeUninit::<libc::termios>::uninit();
            // SAFETY: the descriptor is open, there is room for the answer, and
            // it is only read when the call has filled it in.
            unsafe {
                let group = libc::tcgetpgrp(terminal);
                let between = group == self.shell
                    && libc::tcgetattr(terminal, state.as_mut_ptr()) == 0
                    && state.assume_init().c_lflag & libc::ICANON != 0;
                (!between).then_some(group)
            }
        }
    }

    /// Waits for the shell to end, and leaves its number taken.
    pub(super) fn wait_for(shell: libc::pid_t) {
        let mut state = MaybeUninit::<libc::siginfo_t>::uninit();
        let ended = libc::WEXITED | libc::WNOWAIT;
        // SAFETY: the shell is a child that nobody has waited for yet, and
        // there is room for the answer, which nobody reads.
        while unsafe { libc::waitid(libc::P_PID, shell as libc::id_t, state.as_mut_ptr(), ended) }
            == -1
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        AT_MOST, Closing, finish,
        unix::{QUIET, wait_until_handed_over},
    };
    use crate::workspace::keys::{Keys, Printed, Typed, mode_of};
    use portable_pty::{Child, ChildKiller, CommandBuilder, PtySize, native_pty_system};
    use std::{
        io::Read,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc::{Sender, channel},
        },
        time::{Duration, Instant},
    };
    use tempfile::tempdir;
    use tokio::sync::oneshot;

    /// What a test starts ends by itself after this, whatever goes wrong.
    const LIFETIME: Duration = Duration::from_secs(9);

    /// Closed right after a command was typed, which is when it is about to
    /// begin. Without the wait about one in eight lives on.
    #[tokio::test]
    async fn a_command_that_just_began_ends_with_its_terminal() {
        let mut terminals = tokio::task::JoinSet::new();
        for number in 0..48_u64 {
            terminals.spawn(async move {
                let directory = tempdir().unwrap();
                let shell = Terminal::open(directory.path());
                shell.type_line("echo > ready");
                wait_for(&directory.path().join("ready")).await;
                // Back at its prompt.
                tokio::time::sleep(Duration::from_millis(200)).await;
                let job = if number % 6 == 5 { " &" } else { "" };
                shell.type_line(&format!("sleep {}{job}", LIFETIME.as_secs()));
                let typed = Instant::now();
                while typed.elapsed() < Duration::from_micros(17 * number) {
                    std::hint::spin_loop();
                }
                let closed = Instant::now();
                // Nobody has the terminal open any more.
                let _ = shell.close().await;
                closed.elapsed()
            });
        }
        let left = terminals.join_all().await;
        let left: Vec<_> = left.iter().filter(|took| **took > LIFETIME / 2).collect();
        assert!(left.is_empty(), "{} of 48 lived on: {left:?}", left.len());
    }

    /// A program in front has the time it needs, and what is left running on
    /// purpose lives on, also in the group of a program in front.
    #[tokio::test]
    async fn closing_gives_time_and_ends_nothing_that_was_left_on_purpose() {
        let directory = tempdir().unwrap();
        std::fs::write(
            directory.path().join("front"),
            "nohup sh -c 'sleep 1; echo > left' > nohup.log 2>&1 &\n\
             trap 'sleep 1; echo > saved; exit' HUP\n\
             echo > ready\n\
             for i in 1 2 3 4 5 6 7 8 9; do sleep 1; done\n",
        )
        .unwrap();
        let shell = Terminal::open(directory.path());
        shell.type_line("sh ./front");
        wait_for(&directory.path().join("ready")).await;
        let keys_are_over = shell.closing.shell().0.over.clone();
        let started = Instant::now();
        shell.close();
        assert!(started.elapsed() < QUIET, "closing waited");
        assert!(keys_are_over.is_set());
        for file in ["left", "saved"] {
            wait_for(&directory.path().join(file)).await;
        }
    }

    /// A shell that wants no hangup still ends at the end of the keys.
    #[tokio::test]
    async fn the_keys_end_after_the_hangup() {
        let directory = tempdir().unwrap();
        let shell = Terminal::open(directory.path());
        shell.type_line("trap '' HUP; trap 'echo > over' EXIT; echo > ready");
        wait_for(&directory.path().join("ready")).await;
        assert!(!directory.path().join("over").exists());
        shell.close();
        wait_for(&directory.path().join("over")).await;
    }

    #[tokio::test]
    async fn a_shell_that_is_over_gets_no_hangup_and_keeps_its_number_until_then() {
        let directory = tempdir().unwrap();
        let mut shell = Terminal::open(directory.path());
        let number = shell.child.process_id().unwrap() as libc::pid_t;
        shell.type_line("exit");
        let over = shell.closing.shell();
        over.wait();
        assert!(over.lock().is_none());
        assert!(over.0.over.is_set());
        // SAFETY: signal 0 only asks whether there is such a process.
        assert_eq!(unsafe { libc::kill(number, 0) }, 0, "the number is free");
        shell.closing.kill().unwrap();
        shell.child.wait().unwrap();
    }

    #[test]
    fn the_hangup_waits_for_the_shell_but_not_for_ever() {
        let ms = Duration::from_millis;
        // Who has the terminal after how many milliseconds, and how long the
        // wait takes at least. A system can sleep longer than it was asked to.
        type Looks = fn(u128) -> Option<libc::pid_t>;
        let cases: [(Looks, Duration); 4] = [
            (|_| Some(1), QUIET),
            (|after| (after >= 30).then_some(2), ms(30) + QUIET),
            (
                |after| Some(if after >= 10 { 2 } else { 1 }),
                ms(10) + QUIET,
            ),
            (|after| (after >= 5000).then_some(2), AT_MOST),
        ];
        for (number, (foreground, at_least)) in cases.into_iter().enumerate() {
            let started = Instant::now();
            wait_until_handed_over(|| foreground(started.elapsed().as_millis()));
            let took = started.elapsed();
            assert!(took >= at_least, "{number} {took:?}");
            assert!(took < Duration::from_secs(3), "{number} {took:?}");
        }
    }

    #[tokio::test]
    async fn the_end_of_the_process_can_wait_for_the_hangup() {
        let directory = tempdir().unwrap();
        let shell = Terminal::open(directory.path());
        let started = Instant::now();
        shell.close();
        finish();
        let took = started.elapsed();
        assert!(took >= QUIET && took < Duration::from_secs(3), "{took:?}");
    }

    /// As when the connection is lost: nobody reads the terminal any more, and
    /// the command that prints into it wants no hangup.
    #[tokio::test]
    async fn a_command_that_prints_ends_when_nobody_reads_it_any_more() {
        let directory = tempdir().unwrap();
        let shell = Terminal::open(directory.path());
        shell.type_line("trap '' HUP; echo > ready; seq 1 1000000000; echo > over");
        wait_for(&directory.path().join("ready")).await;
        shell.reads.store(false, Ordering::Relaxed);
        shell.close();
        wait_for(&directory.path().join("over")).await;
    }

    /// What the registry has of a terminal.
    struct Terminal {
        child: Box<dyn Child + Send + Sync>,
        closing: Closing,
        keys: Sender<Typed>,
        over: oneshot::Receiver<()>,
        reads: Arc<AtomicBool>,
    }

    impl Terminal {
        /// Bash with a home of its own, and no settings of whoever runs this.
        fn open(home: &Path) -> Self {
            let pair = native_pty_system().openpty(PtySize::default()).unwrap();
            let mut command = CommandBuilder::new("bash");
            command.args(["--norc", "--noprofile", "-i"]);
            command.cwd(home);
            command.env("HOME", home);
            command.env("HISTFILE", "/dev/null");
            let child = pair.slave.spawn_command(command).unwrap();
            let mut output = pair.master.try_clone_reader().unwrap();
            let (ended, over) = oneshot::channel();
            let reads = Arc::new(AtomicBool::new(true));
            let reads_on = reads.clone();
            std::thread::spawn(move || {
                let mut buffer = [0; 4096];
                while output.read(&mut buffer).is_ok_and(|count| count > 0)
                    && reads_on.load(Ordering::Relaxed)
                {}
                let _ = ended.send(());
            });
            let input = pair.master.take_writer().unwrap();
            let mode = mode_of(pair.master.as_ref());
            let mut writer = Keys::new(input, mode, Printed::default());
            let gone = writer.over();
            let (keys, typed) = channel();
            std::thread::spawn(move || writer.run(&typed));
            Self {
                closing: Closing::new(child.as_ref(), pair.master.as_ref(), keys.clone(), gone),
                child,
                keys,
                over,
                reads,
            }
        }

        fn type_line(&self, line: &str) {
            let line = format!("{line}\n").into_bytes();
            self.keys.send((Instant::now(), line)).unwrap();
        }

        /// As the registry does it: the hangup, and then everything goes. Tells
        /// when the terminal is not open anywhere any more.
        fn close(mut self) -> oneshot::Receiver<()> {
            self.closing.kill().unwrap();
            let shell = self.closing.shell();
            let mut child = self.child;
            std::thread::spawn(move || {
                shell.wait();
                let _ = child.wait();
            });
            self.over
        }
    }

    async fn wait_for(file: &Path) {
        let there = tokio::time::timeout(LIFETIME, async {
            while !file.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        there.await.unwrap_or_else(|_| panic!("no {file:?}"));
    }
}
