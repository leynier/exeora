//! Ends the commands of a `connect` that is gone.
//!
//! A `connect` that is asked to stop ends what it started. One that is killed,
//! or that crashes, cannot, and on Unix its commands would go on with nobody
//! left who can stop them. So `connect` has a second process, the guard, which
//! only waits for the first one to be gone and then ends what is on its list.
//! After an ordinary stop that is nothing, unless a command left something
//! running when it ended by itself.
//!
//! The list comes through a pipe. Each command writes itself down there before
//! it becomes the command, so there is no moment in which one runs and is not
//! on the list. The system closes the pipe when `connect` ends, however it
//! ends. In case something else holds the pipe open, the guard also looks at
//! whether its parent is still there.
//!
//! It never ends what is not on its list. A process id is given again once its
//! process is gone, so the time a process started is part of the entry, and a
//! group is ended only while a process that was written down is still in it.
//! As long as it is, the id of the group cannot mean another one.
//!
//! The guard is a fork and does not load the program again, so an upgrade that
//! replaces the executable means nothing to it. It is not started again if it
//! ends: that would need the program as it was. `connect` says so instead.
//!
//! When macOS ends a group, it can miss a process that is being made at that
//! moment. So more than one look is needed there, and as long as somebody
//! looks, something holds the id of the group: see `clear_around` for a
//! `connect` that is gone, and `finish` for one that ends a command itself.
//!
//! Windows needs none of this. A command runs in a job object there, which the
//! system ends with the process that holds it.

use crate::print::err;
#[cfg(not(target_os = "macos"))]
use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::time::{Duration, Instant};
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

struct Guard {
    id: libc::pid_t,
    /// Nothing is read here. But as long as it could be, writing to a list
    /// whose guard is gone does not end the command that writes.
    _reading: OwnedFd,
    list: OwnedFd,
}

static GUARD: OnceLock<Guard> = OnceLock::new();

/// What commands left running when they ended by themselves.
static LEFT: Mutex<Vec<Vec<Entry>>> = Mutex::new(Vec::new());

/// A process, when it started, and the group it is in.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Entry {
    process: libc::pid_t,
    group: libc::pid_t,
    started: u64,
}

const ENTRY: usize = 16;

impl Entry {
    fn to_bytes(self) -> [u8; ENTRY] {
        let mut bytes = [0; ENTRY];
        bytes[..4].copy_from_slice(&self.process.to_ne_bytes());
        bytes[4..8].copy_from_slice(&self.group.to_ne_bytes());
        bytes[8..].copy_from_slice(&self.started.to_ne_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; ENTRY] = bytes.try_into().ok()?;
        let entry = Self {
            process: libc::pid_t::from_ne_bytes(bytes[..4].try_into().ok()?),
            group: libc::pid_t::from_ne_bytes(bytes[4..8].try_into().ok()?),
            started: u64::from_ne_bytes(bytes[8..].try_into().ok()?),
        };
        // 0, 1 and what is below mean more to `kill` than one group.
        (entry.process > 1 && entry.group > 1).then_some(entry)
    }

    fn state(self) -> State {
        match look(self.process) {
            Seen::Running(now) if now == self => State::Running,
            Seen::Running(now) if now.started != self.started => State::Over,
            Seen::Gone => State::Over,
            // It is there and in another group, or cannot be looked at.
            Seen::Running(_) | Seen::Unknown => State::Unsure,
        }
    }
}

/// What the system says about a process.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Seen {
    Running(Entry),
    /// There is none, or only what is left of one until it is collected.
    Gone,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Running,
    Over,
    Unsure,
}

/// Starts the guard of this process.
///
/// # Safety
///
/// Only one thread may run: the guard is a fork, and what another thread held
/// at that moment would be held in it for ever. No other process may have been
/// started, since it could hold the pipe.
pub unsafe fn start() -> io::Result<()> {
    let (reading, list) = pipe()?;
    let connect = unsafe { libc::getpid() };
    match unsafe { libc::fork() } {
        -1 => Err(io::Error::last_os_error()),
        0 => {
            drop(list);
            stand_guard(&reading, connect);
            // Nothing of the program it was forked from runs in it.
            unsafe { libc::_exit(0) }
        }
        id => {
            let _ = GUARD.set(Guard {
                id,
                _reading: reading,
                list,
            });
            Ok(())
        }
    }
}

/// Has a command that leads a process group of its own write itself down
/// before it becomes the command. Without a guard it does nothing.
pub fn watch(command: &mut tokio::process::Command) {
    let Some(guard) = GUARD.get() else {
        return;
    };
    let list = guard.list.as_raw_fd();
    // SAFETY: the hook makes a few raw calls on memory of its own stack; it
    // takes no locks and allocates nothing. The pipe is never closed.
    unsafe {
        command.pre_exec(move || {
            // A command is not refused because it could not be written down:
            // it is then as it was before there was a guard.
            if let Seen::Running(entry) = look(libc::getpid()) {
                write_down(list, entry);
            }
            Ok(())
        });
    }
}

/// Writes down a process that was just started and leads a group of its own.
/// For the short ones that Exeora runs itself, many at a time, where the hook
/// of `watch` would make each start slower. It has to be before the process is
/// waited for, or its id may be another's.
pub fn note(id: Option<u32>) {
    if let (Some(guard), Some(id)) = (GUARD.get(), id)
        && let Seen::Running(entry) = look(id as libc::pid_t)
    {
        write_down(guard.list.as_raw_fd(), entry);
    }
}

/// Writes down what a command left running in its group. To be called when the
/// command, which led the group, has just been waited for.
pub fn left_by(id: Option<u32>) {
    let (Some(guard), Some(id)) = (GUARD.get(), id) else {
        return;
    };
    let group = id as libc::pid_t;
    // SAFETY: signal 0 only asks whether there is such a group.
    if group <= 1 || unsafe { libc::kill(-group, 0) } != 0 {
        return;
    }
    let left = Look::new().members(group);
    for entry in &left {
        write_down(guard.list.as_raw_fd(), *entry);
    }
    if !left.is_empty()
        && let Ok(mut all) = LEFT.lock()
    {
        all.push(left);
    }
}

/// To be called now and then: writes down the processes that joined what
/// commands left running, before the ones that are known there are gone. Says
/// once, with false, that the guard has ended.
pub fn tend() -> bool {
    static OVER: AtomicBool = AtomicBool::new(false);
    let Some(guard) = GUARD.get() else {
        return true;
    };
    if let Ok(mut all) = LEFT.lock()
        && !all.is_empty()
    {
        let look = Look::new();
        all.retain_mut(|left| {
            let now = look.members(left[0].group);
            // Without one that is known, it is another group with that id.
            if !now.iter().any(|entry| left.contains(entry)) {
                return false;
            }
            for entry in now.iter().filter(|entry| !left.contains(entry)) {
                write_down(guard.list.as_raw_fd(), *entry);
            }
            *left = now;
            true
        });
    }
    if OVER.load(Ordering::Relaxed) {
        return true;
    }
    // SAFETY: the guard is a child of this process, and nobody else waits for it.
    let ended = unsafe { libc::waitpid(guard.id, std::ptr::null_mut(), libc::WNOHANG) } == guard.id;
    if ended {
        OVER.store(true, Ordering::Relaxed);
    }
    !ended
}

fn write_down(list: RawFd, entry: Entry) {
    let entry = entry.to_bytes();
    // So short a write goes into a pipe whole or not at all, and never waits.
    unsafe { libc::write(list, entry.as_ptr().cast(), ENTRY) };
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut ends = [0; 2];
    if unsafe { libc::pipe(ends.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call has just made both, and nobody else has them.
    let ends = unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) };
    for end in [&ends.0, &ends.1] {
        let end = end.as_raw_fd();
        // Nobody waits here: not a command for a guard that does not read any
        // more, and the guard waits in `poll`.
        if unsafe { libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC) } == -1
            || unsafe { libc::fcntl(end, libc::F_SETFL, libc::O_NONBLOCK) } == -1
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(ends)
}

/// The whole life of the guard.
fn stand_guard(list: &OwnedFd, connect: libc::pid_t) {
    unsafe {
        // Ctrl+C and a closed terminal do not reach a session of its own. What
        // asks everything of a service to stop does, and is ignored: the guard
        // is over anyway as soon as `connect` is.
        libc::setsid();
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::signal(signal, libc::SIG_IGN);
        }
        // It keeps no folder in use, and only its errors, to say what it did.
        libc::chdir(c"/".as_ptr());
        let nowhere = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if nowhere != -1 {
            libc::dup2(nowhere, 0);
            libc::dup2(nowhere, 1);
        }
        // Not taken for `connect` by whoever ends it by its name.
        #[cfg(target_os = "linux")]
        libc::prctl(libc::PR_SET_NAME, c"command-guard".as_ptr());
    }
    let mut entries = Vec::new();
    while let Some(entry) = next(list, connect) {
        entries.push(entry);
        // What is over is not worth remembering.
        if entries.len() >= 64 && entries.len().is_power_of_two() {
            entries.retain(|entry| entry.state() != State::Over);
        }
    }
    #[cfg(target_os = "macos")]
    wait_until_gone(connect);
    end(&entries);
}

/// The next entry, or none once `connect` is gone.
fn next(list: &OwnedFd, connect: libc::pid_t) -> Option<Entry> {
    let list = list.as_raw_fd();
    loop {
        let mut entry = [0_u8; ENTRY];
        match unsafe { libc::read(list, entry.as_mut_ptr().cast(), ENTRY) } {
            0 => return None,
            -1 => match io::Error::last_os_error().kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock => {
                    // SAFETY: only asks for the id of the parent.
                    if unsafe { libc::getppid() } != connect {
                        return None;
                    }
                    let mut waiting = libc::pollfd {
                        fd: list,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    unsafe { libc::poll(&mut waiting, 1, 2_000) };
                }
                _ => return None,
            },
            read => {
                if let Some(entry) = Entry::from_bytes(&entry[..read as usize]) {
                    return Some(entry);
                }
            }
        }
    }
}

fn end(entries: &[Entry]) {
    let mut found: Vec<&Entry> = Vec::new();
    let mut unsure = Vec::new();
    for entry in entries {
        if found.iter().any(|known| known.group == entry.group) {
            continue;
        }
        match entry.state() {
            State::Running => found.push(entry),
            State::Over => {}
            State::Unsure => unsure.push(entry),
        }
    }
    #[cfg(target_os = "macos")]
    clear_around(&mut found);
    let mut ended = 0;
    for entry in found {
        if unsafe { libc::kill(-entry.group, libc::SIGKILL) } == 0 {
            ended += 1;
        } else if io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            unsure.push(entry);
        }
    }
    if ended > 0 {
        err!("exeora: connect has ended. Stopped what was left of its commands: {ended}.");
    }
    for entry in unsure {
        err!(
            "exeora: connect has ended, and process {} may still be one of its commands. It was left alone.",
            entry.process
        );
    }
}

/// The pipe is closed while `connect` still ends. When macOS then finds a
/// process that stands still in one of its groups, it hangs all of the group up
/// and lets it go on. That is over once the guard has another parent.
#[cfg(target_os = "macos")]
fn wait_until_gone(connect: libc::pid_t) {
    const AT_MOST: Duration = Duration::from_secs(1);
    let started = Instant::now();
    // SAFETY: only asks for the id of the parent.
    while unsafe { libc::getppid() } == connect && started.elapsed() < AT_MOST {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Ends everything in these groups but the one process of each that is known,
/// until nothing new has come for a while. That one stands still meanwhile: it
/// makes no more processes, and as long as it is there, the id of its group
/// cannot be given to another one.
#[cfg(target_os = "macos")]
fn clear_around(known: &mut Vec<&Entry>) {
    const QUIET: Duration = Duration::from_millis(50);
    const AT_MOST: Duration = Duration::from_secs(2);
    let started = Instant::now();
    let mut last_seen = started;
    while !known.is_empty() && last_seen.elapsed() < QUIET && started.elapsed() < AT_MOST {
        known.retain(|entry| {
            let state = entry.state();
            if state == State::Unsure {
                // Nobody ends it from here on, so it must not stand still.
                unsafe { libc::kill(entry.process, libc::SIGCONT) };
            }
            state == State::Running
        });
        for entry in known.iter() {
            // Before the others are ended, or it might notice and end as well.
            // The system forgets a stop that comes while a process becomes
            // another program.
            if !stands_still(entry.process) {
                unsafe { libc::kill(entry.process, libc::SIGSTOP) };
                last_seen = Instant::now();
                continue;
            }
            for other in Look::new().members(entry.group) {
                if other.process != entry.process {
                    unsafe { libc::kill(other.process, libc::SIGKILL) };
                    last_seen = Instant::now();
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Ends what was missed in groups that were just told to end. To be called
/// before their leaders are waited for: until then the id of each group is its
/// own, whatever still runs in it.
pub async fn finish(leaders: impl IntoIterator<Item = Option<u32>>) {
    #[cfg(not(target_os = "macos"))]
    drop(leaders);
    #[cfg(target_os = "macos")]
    {
        const QUIET: Duration = Duration::from_millis(10);
        const AT_MOST: Duration = Duration::from_millis(500);
        let groups = leaders.into_iter().flatten().map(|id| id as libc::pid_t);
        let groups: Vec<_> = groups.filter(|group| *group > 1).collect();
        let started = Instant::now();
        let mut last_seen = started;
        while !groups.is_empty() && last_seen.elapsed() < QUIET && started.elapsed() < AT_MOST {
            for group in &groups {
                if !Look::new().members(*group).is_empty() {
                    unsafe { libc::kill(-group, libc::SIGKILL) };
                    last_seen = Instant::now();
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

/// Looks at a process. Safe to call in a hook between fork and exec.
#[cfg(target_os = "linux")]
fn look(id: libc::pid_t) -> Seen {
    let mut path = [0_u8; 32];
    {
        use std::io::Write;
        if write!(&mut path[..31], "/proc/{id}/stat").is_err() {
            return Seen::Unknown;
        }
    }
    let mut stat = [0_u8; 1024];
    let read = unsafe {
        let file = libc::open(path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC);
        if file == -1 {
            return gone_or_unknown();
        }
        let read = libc::read(file, stat.as_mut_ptr().cast(), stat.len());
        if read == -1 {
            let seen = gone_or_unknown();
            libc::close(file);
            return seen;
        }
        libc::close(file);
        read
    };
    seen_in(id, &stat[..read as usize])
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn gone_or_unknown() -> Seen {
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH | libc::ENOENT) => Seen::Gone,
        _ => Seen::Unknown,
    }
}

/// Reads `/proc/<id>/stat`: the group is its 5th field and the start its 22nd.
/// The second one is the name of the program, in brackets, and may hold
/// anything, so the fields are counted from the last bracket.
#[cfg(target_os = "linux")]
fn seen_in(process: libc::pid_t, stat: &[u8]) -> Seen {
    let read = || {
        let name_ends = stat.iter().rposition(|byte| *byte == b')')?;
        let mut fields = stat
            .get(name_ends + 2..)?
            .split(|byte| byte.is_ascii_whitespace())
            .map(|field| std::str::from_utf8(field).unwrap_or_default());
        if matches!(fields.next()?, "Z" | "X") {
            return Some(Seen::Gone);
        }
        Some(Seen::Running(Entry {
            process,
            group: fields.nth(1)?.parse().ok()?,
            started: fields.nth(16)?.parse().ok()?,
        }))
    };
    read().unwrap_or(Seen::Unknown)
}

#[cfg(target_os = "macos")]
fn look(id: libc::pid_t) -> Seen {
    let info = match about(id) {
        Ok(info) => info,
        Err(seen) => return seen,
    };
    if info.pbi_status == libc::SZOMB {
        return Seen::Gone;
    }
    Seen::Running(Entry {
        process: id,
        group: info.pbi_pgid as libc::pid_t,
        started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
    })
}

#[cfg(target_os = "macos")]
fn stands_still(id: libc::pid_t) -> bool {
    about(id).is_ok_and(|info| info.pbi_status == libc::SSTOP)
}

#[cfg(target_os = "macos")]
fn about(id: libc::pid_t) -> Result<libc::proc_bsdinfo, Seen> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the call writes at most `size` bytes to memory of that size, and
    // all zeros is a value of the type.
    unsafe {
        let read = libc::proc_pidinfo(
            id,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        if read != size {
            return Err(gone_or_unknown());
        }
        Ok(info.assume_init())
    }
}

/// Elsewhere nothing is known, so nothing is written down and nothing ended.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn look(_id: libc::pid_t) -> Seen {
    Seen::Unknown
}

/// The running processes, by their groups. Linux only tells them all, so they
/// are looked at once for all the groups that are asked about. macOS tells the
/// ones of a group.
struct Look {
    #[cfg(not(target_os = "macos"))]
    groups: HashMap<libc::pid_t, Vec<Entry>>,
}

#[cfg(not(target_os = "macos"))]
impl Look {
    fn new() -> Self {
        let mut groups: HashMap<_, Vec<_>> = HashMap::new();
        let ids = std::fs::read_dir("/proc").into_iter().flatten();
        let ids = ids.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok());
        for entry in ids.filter_map(running) {
            groups.entry(entry.group).or_default().push(entry);
        }
        Self { groups }
    }

    fn members(&self, group: libc::pid_t) -> Vec<Entry> {
        self.groups.get(&group).cloned().unwrap_or_default()
    }
}

#[cfg(target_os = "macos")]
impl Look {
    fn new() -> Self {
        Self {}
    }

    fn members(&self, group: libc::pid_t) -> Vec<Entry> {
        let mut ids = vec![0; 1024];
        let size = size_of_val(ids.as_slice()) as libc::c_int;
        // SAFETY: the call writes at most `size` bytes to memory of that size.
        // What it answers is counted in ids or in bytes, so the zeros are taken
        // out.
        unsafe { libc::proc_listpgrppids(group, ids.as_mut_ptr().cast(), size) };
        ids.into_iter()
            .filter(|id| *id > 0)
            .filter_map(running)
            .filter(|entry| entry.group == group)
            .collect()
    }
}

fn running(id: libc::pid_t) -> Option<Entry> {
    match look(id) {
        Seen::Running(entry) => Some(entry),
        Seen::Gone | Seen::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{Entry, Look, Seen, State, end, finish, look, next, pipe};
    use std::{
        io::{BufRead, BufReader},
        os::{
            fd::AsRawFd,
            unix::process::{CommandExt, ExitStatusExt},
        },
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    struct Ended(Child);
    impl Drop for Ended {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn command(own_group: bool) -> Ended {
        let mut command = Command::new("sleep");
        command.arg("60").stdin(Stdio::null());
        if own_group {
            command.process_group(0);
        }
        Ended(command.spawn().unwrap())
    }

    fn seen(id: libc::pid_t) -> Entry {
        let Seen::Running(entry) = look(id) else {
            panic!("{id} is not there");
        };
        entry
    }

    fn written_down(child: &Ended) -> Entry {
        seen(child.0.id() as libc::pid_t)
    }

    #[test]
    fn an_entry_reads_as_it_was_written() {
        let entry = Entry {
            process: 4_194_303,
            group: 77,
            started: u64::MAX - 1,
        };
        assert_eq!(Entry::from_bytes(&entry.to_bytes()), Some(entry));
        assert_eq!(Entry::from_bytes(&entry.to_bytes()[..12]), None);
    }

    #[test]
    fn an_entry_that_means_more_than_one_group_is_not_read() {
        for id in [-1, 0, 1] {
            for (process, group) in [(id, 77), (77, id)] {
                let entry = Entry {
                    process,
                    group,
                    started: 7,
                };
                assert_eq!(Entry::from_bytes(&entry.to_bytes()), None, "{entry:?}");
            }
        }
    }

    #[test]
    fn only_the_process_that_was_written_down_is_ended() {
        let (ours, reused, moved) = (command(true), command(true), command(true));
        let mut entries = [&ours, &reused, &moved].map(written_down);
        assert_eq!(entries[0].group, entries[0].process);
        // The id of a command that is over, given to somebody else.
        entries[1].started -= 1;
        // One that is in another group by now.
        entries[2].group = entries[0].process + 1;
        assert_eq!(entries[0].state(), State::Running);
        assert_eq!(entries[1].state(), State::Over);
        assert_eq!(entries[2].state(), State::Unsure);

        end(&entries);

        let [mut ours, mut reused, mut moved] = [ours, reused, moved];
        assert_eq!(ours.0.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(reused.0.try_wait().unwrap().is_none());
        assert!(moved.0.try_wait().unwrap().is_none());
        assert_eq!(entries[0].state(), State::Over);
    }

    #[test]
    fn what_a_command_left_in_its_group_is_found_and_ended() {
        let mut leader = Command::new("sh")
            .args(["-c", "sleep 60 & echo $!"])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let group = leader.id() as libc::pid_t;
        let mut said = String::new();
        let output = leader.stdout.take().unwrap();
        BufReader::new(output).read_line(&mut said).unwrap();
        leader.wait().unwrap();

        let left = Look::new().members(group);
        assert_eq!(left, [seen(said.trim().parse().unwrap())]);
        assert_eq!(left[0].group, group);
        end(&left);

        let since = Instant::now();
        while left[0].state() != State::Over {
            assert!(since.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(Look::new().members(group), []);
    }

    /// Groups that are ended while they still start processes, each at another
    /// moment. One in twenty kept a process on macOS when it was ended once.
    #[tokio::test]
    async fn nothing_is_missed_that_starts_at_that_moment() {
        const TRIES: u64 = 240;
        for number in 0..TRIES {
            let busy = "sleep 5 & sleep 5 & sleep 5 & sleep 5 & sleep 5";
            let mut leader = Ended(
                Command::new("sh")
                    .args(["-c", busy])
                    .stdout(Stdio::null())
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            );
            let known = written_down(&leader);
            std::thread::sleep(Duration::from_micros(number * 50));
            let by_the_guard = number % 2 == 0;
            if by_the_guard {
                end(&[known]);
            } else {
                unsafe { libc::kill(-known.group, libc::SIGKILL) };
                finish([Some(leader.0.id())]).await;
            }
            // Longer than it takes to make a process.
            std::thread::sleep(Duration::from_millis(15));
            // On a busy machine one that was ended is there for a moment, and
            // one that was missed for 5 seconds.
            let since = Instant::now();
            let mut left = Look::new().members(known.group);
            while !left.is_empty() && since.elapsed() < Duration::from_secs(2) {
                std::thread::sleep(Duration::from_millis(5));
                left = Look::new().members(known.group);
            }
            unsafe { libc::kill(-known.group, libc::SIGKILL) };
            assert_eq!(left, [], "{number}, by the guard: {by_the_guard}");
            leader.0.wait().unwrap();
        }
    }

    /// Also one that becomes another program at the moment it is told to.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_known_process_stands_still_until_the_end() {
        for number in 0..100 {
            let mut command = Command::new("sh");
            command.args(["-c", "exec sh -c 'exec sh -c \"exec sleep 5\"'"]);
            let leader = Ended(command.process_group(0).spawn().unwrap());
            let entry = written_down(&leader);
            std::thread::sleep(Duration::from_micros(number * 80));
            let mut known = vec![&entry];
            super::clear_around(&mut known);
            assert_eq!(known, [&entry], "{number}");
            assert!(super::stands_still(entry.process), "{number}");
        }
    }

    /// While `connect` still ends, macOS hangs up a group in which something
    /// stands still. A guard that is too early loses the process it knows, and
    /// with it the one that ignores the hangup.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_command_that_ignores_a_hangup_is_ended_too() {
        const STAND_IN: &str = "EXEORA_TEST_CONNECT";
        if std::env::var_os(STAND_IN).is_some() {
            return connect_until_it_is_killed();
        }
        for number in 0..8 {
            // Without other tests beside it: its guard is a fork.
            let mut connect = Ended(
                Command::new(std::env::current_exe().unwrap())
                    .args(["a_command_that_ignores_a_hangup_is_ended_too"])
                    .args(["--nocapture", "--test-threads=1"])
                    .env(STAND_IN, "1")
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let said = BufReader::new(connect.0.stdout.take().unwrap()).lines();
            let group = said
                .map_while(Result::ok)
                .find_map(|line| line.split_once("group ")?.1.parse().ok())
                .expect("a command");
            std::thread::sleep(Duration::from_millis(200));
            assert!(Look::new().members(group).len() > 1, "{number}");
            connect.0.kill().unwrap();
            connect.0.wait().unwrap();

            let since = Instant::now();
            let mut left = Look::new().members(group);
            while !left.is_empty() && since.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(5));
                left = Look::new().members(group);
            }
            unsafe { libc::kill(-group, libc::SIGKILL) };
            assert_eq!(left, [], "{number}");
        }
    }

    /// With files that are closed after the pipe of the guard, so that it takes
    /// a moment to end.
    #[cfg(target_os = "macos")]
    fn connect_until_it_is_killed() {
        let limit = libc::rlimit {
            rlim_cur: 2_000,
            rlim_max: libc::RLIM_INFINITY,
        };
        unsafe {
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
        }
        let files: Vec<_> = (0..1_000)
            .map_while(|_| std::net::UdpSocket::bind("127.0.0.1:0").ok())
            .collect();
        unsafe { super::start().unwrap() };
        let leader = Command::new("sh")
            .args(["-c", "(trap '' HUP; exec sleep 8) & sleep 8"])
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        super::note(Some(leader.id()));
        println!("\ngroup {}", leader.id());
        std::thread::sleep(Duration::from_secs(8));
        drop(files);
    }

    #[test]
    fn a_command_that_ended_and_was_not_collected_is_over() {
        let mut child = Ended(Command::new("true").process_group(0).spawn().unwrap());
        let id = child.0.id() as libc::pid_t;
        let since = Instant::now();
        while look(id) != Seen::Gone {
            assert!(since.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(5));
        }
        child.0.wait().unwrap();
        assert_eq!(look(id), Seen::Gone);
    }

    #[test]
    fn a_pipe_that_somebody_holds_does_not_keep_the_guard() {
        let (reading, writing) = pipe().unwrap();
        let entry = seen(unsafe { libc::getpid() });
        super::write_down(writing.as_raw_fd(), entry);
        // Not the parent of this process, as after `connect` is gone.
        let connect = -1;
        assert_eq!(next(&reading, connect), Some(entry));
        assert_eq!(next(&reading, connect), None);
        drop(writing);
        let parent = unsafe { libc::getppid() };
        assert_eq!(next(&reading, parent), None);
    }

    #[test]
    fn a_list_that_nobody_reads_makes_nobody_wait() {
        let (_reading, writing) = pipe().unwrap();
        let entry = seen(unsafe { libc::getpid() });
        for _ in 0..100_000 {
            super::write_down(writing.as_raw_fd(), entry);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_name_of_a_program_does_not_move_the_fields() {
        let after = "S 1 88 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 4242 20 21";
        let entry = Entry {
            process: 77,
            group: 88,
            started: 4242,
        };
        for name in ["sleep", "a b", ") S 9 9", "(("] {
            let stat = format!("77 ({name}) {after}");
            assert_eq!(
                super::seen_in(77, stat.as_bytes()),
                Seen::Running(entry),
                "{name}"
            );
        }
        let zombie = format!("77 (sleep) {}", after.replacen('S', "Z", 1));
        assert_eq!(super::seen_in(77, zombie.as_bytes()), Seen::Gone);
        assert_eq!(super::seen_in(77, b"77 (sleep) S 1 2"), Seen::Unknown);
    }
}
