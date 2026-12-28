//! What a person types, on its way to the shell.
//!
//! A shell that edits a line loses a key beside a Ctrl+C when both are there at
//! the same moment. Bash and zsh read the key that comes after it first, then
//! see the signal, and throw away the line that they had just put it in. And
//! while bash still takes in the keys that came before, it can miss the signal
//! until the next key, and throws that one away. Nobody types that fast, but
//! keys that waited together somewhere on their way arrive together. So a
//! Ctrl+C and the keys around it are written one after another, each once the
//! shell is done with the one before.

use super::{closing::Over, flow::Flow, line::Line};
use std::{
    collections::VecDeque,
    io::{Read, Result, Write},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::Receiver,
    },
    time::{Duration, Instant},
};

/// How far apart they are at least. Output sooner than this may be from before,
/// on a busy machine, and a command that has just begun may not have come to
/// the point where a Ctrl+C ends it. Nobody types one this close to another key.
const ANSWER_MIN: Duration = Duration::from_millis(20);
/// A shell that says nothing is not waited for any longer.
const ANSWER_MAX: Duration = Duration::from_millis(100);
/// How long keys may pile up behind each other. After that everything before the
/// last Ctrl+C goes out at once, since that one ends it anyway, but only when it
/// cannot run a command: a shell that gets many keys at once can miss some, and
/// would run something else than was typed. That is a Ctrl+C held down in a
/// program that does not answer, or a pasted text that is full of them.
const PILE_MAX: Duration = Duration::from_millis(200);
/// Commands go on one after another. After this long the ones that still wait
/// before the last Ctrl+C are left out: none of them would be there any more
/// once that one is, and not to run is better than to run changed. What comes
/// behind it is never left out, and neither is a pasted text without a Ctrl+C.
/// So this and three times `ANSWER_MAX` is the longest that a typed key waits.
const COMMANDS_MAX: Duration = Duration::from_secs(1);
const LOOK_AGAIN: Duration = Duration::from_micros(500);

/// How often the terminal was read, counted by its reader.
#[derive(Clone, Default)]
pub(crate) struct Printed {
    count: Arc<AtomicU64>,
    /// What can hold the reader back.
    flow: Option<Arc<Flow>>,
}

impl Printed {
    pub(crate) fn held_by(flow: Arc<Flow>) -> Self {
        Self {
            flow: Some(flow),
            ..Self::default()
        }
    }

    /// An answer is waited for: one read goes ahead, also while the output is
    /// held back for a viewer that is behind.
    fn ask(&self) {
        if let Some(flow) = &self.flow {
            flow.let_one_through();
        }
    }

    /// The reader of the terminal, with each of its reads counted, however
    /// many of them go into one frame.
    pub(crate) fn counting<R: Read>(&self, terminal: R) -> impl Read + use<R> {
        Counting {
            terminal,
            printed: self.clone(),
        }
    }

    fn add(&self) {
        self.count.fetch_add(1, Ordering::Release);
    }

    fn count(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }
}

struct Counting<R> {
    terminal: R,
    printed: Printed,
}

impl<R: Read> Read for Counting<R> {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let count = self.terminal.read(buffer)?;
        self.printed.add();
        Ok(count)
    }
}

/// What the terminal does with the keys right now.
#[derive(Clone, Copy)]
pub(crate) struct Mode {
    /// The key that interrupts, while there is one.
    interrupt: Option<u8>,
    /// A shell, or another program, edits a line and reads key by key.
    edits: bool,
    /// The process group that a Ctrl+C reaches.
    foreground: i32,
}

/// The last keys that a terminal got.
struct Written {
    since: Instant,
    /// How often the terminal had been read by then.
    printed: u64,
    interrupts: bool,
    /// Keys that had piled up, so that an answer does not say to which.
    pile: bool,
    edits: bool,
    foreground: i32,
}

/// Keys, and when they arrived.
pub(crate) type Typed = (Instant, Vec<u8>);

/// Writes keys to a terminal, once each and in their order: all of them, but for
/// commands that would have waited for longer than `COMMANDS_MAX`.
pub(crate) struct Keys<W, M> {
    terminal: W,
    mode: M,
    printed: Printed,
    last: Option<Written>,
    waiting: VecDeque<Typed>,
    over: Over,
    line: Line,
    /// Whether the terminal takes a key at once.
    room: Box<dyn Fn() -> bool + Send>,
}

impl<W: Write, M: Fn() -> Mode> Keys<W, M> {
    pub(crate) fn new(terminal: W, mode: M, printed: Printed) -> Self {
        Self {
            terminal,
            mode,
            printed,
            last: None,
            waiting: VecDeque::new(),
            over: Over::default(),
            line: Line::default(),
            room: Box::new(|| true),
        }
    }

    pub(crate) fn with_room(mut self, room: impl Fn() -> bool + Send + 'static) -> Self {
        self.room = Box::new(room);
        self
    }

    /// Once this is set the line that has begun is written to its end and
    /// nothing behind it, and nothing is waited for.
    pub(crate) fn over(&self) -> Over {
        self.over.clone()
    }

    /// Writes what is typed until nobody can type any more.
    pub(crate) fn run(&mut self, typed: &Receiver<Typed>) -> Result<()> {
        while let Ok(keys) = typed.recv() {
            self.waiting.push_back(keys);
            while !self.waiting.is_empty() {
                self.waiting.extend(typed.try_iter());
                self.write_next()?;
            }
        }
        Ok(())
    }

    /// Writes the first of the waiting keys, as many as can go out together.
    fn write_next(&mut self) -> Result<()> {
        let Some((arrived, first)) = self.waiting.front() else {
            return Ok(());
        };
        let interrupt = (self.mode)().interrupt;
        let position = interrupt.and_then(|key| first.iter().position(|other| *other == key));
        let mut interrupts = position == Some(0);
        let mut count = match position {
            Some(0) => 1,
            Some(at) => at,
            None => first.len(),
        };
        let mut pile = false;
        let mut waited = false;
        if let Some(last) = &self.last
            && last.edits
            && (last.interrupts || interrupts)
        {
            let held = arrived.elapsed();
            match self.before_the_last(interrupt) {
                Some(all) if held >= PILE_MAX && self.is_only_text(all, interrupt) => {
                    (count, interrupts, pile, waited) = (all, false, true, true);
                }
                Some(all) if held >= COMMANDS_MAX => {
                    self.take(all);
                    return Ok(());
                }
                _ => waited = self.wait_for_answer(last),
            }
        }
        if self.over.is_set() {
            return self.finish_line(interrupt);
        }
        let now = self.take(count);
        if now.is_empty() {
            return Ok(());
        }
        for key in &now {
            self.line.add(*key, interrupt);
        }
        let before = (self.mode)();
        let printed = self.printed.count();
        self.terminal.write_all(&now)?;
        self.terminal.flush()?;
        self.last = Some(Written {
            since: Instant::now(),
            printed,
            interrupts,
            pile,
            // Looked at twice, since the shell may just be taking over from a
            // command that ended. One that has only just begun counts as well,
            // since the shell is still busy with it.
            edits: waited || before.edits || (self.mode)().edits,
            foreground: before.foreground,
        });
        Ok(())
    }

    /// How many of the waiting keys there are before the last Ctrl+C, if any. A
    /// pasted text without one is kept, and so is all that is behind it.
    fn before_the_last(&self, interrupt: Option<u8>) -> Option<usize> {
        let interrupt = interrupt?;
        let (mut before, mut count) = (0, 0);
        for (_, keys) in &self.waiting {
            if let Some(at) = keys.iter().rposition(|key| *key == interrupt) {
                count = before + at;
            } else if !is_one_key(keys) {
                break;
            }
            before += keys.len();
        }
        (count > 0).then_some(count)
    }

    /// Whether the first waiting keys are only letters and Ctrl+C. Anything else,
    /// like Enter, may run a command.
    fn is_only_text(&self, count: usize, interrupt: Option<u8>) -> bool {
        let mut keys = self.waiting.iter().flat_map(|(_, keys)| keys).take(count);
        keys.all(|key| *key >= b' ' || Some(*key) == interrupt)
    }

    /// Takes that many of the waiting keys. For none, an empty message goes.
    fn take(&mut self, count: usize) -> Vec<u8> {
        let mut taken = Vec::new();
        while let Some((arrived, mut keys)) = self.waiting.pop_front() {
            let rest = keys.split_off(keys.len().min(count - taken.len()));
            taken.append(&mut keys);
            if !rest.is_empty() {
                self.waiting.push_front((arrived, rest));
            }
            if taken.len() == count {
                break;
            }
        }
        taken
    }

    /// Drops the waiting keys of a terminal that is over, but for the rest of a
    /// line that has begun. The end of the keys comes with an Enter, and a shell
    /// that wants no hangup would run half of that line. A program that reads
    /// nothing gets no more than there is room for: nobody waits for it here.
    fn finish_line(&mut self, interrupt: Option<u8>) -> Result<()> {
        let mut waited = Duration::ZERO;
        for key in std::mem::take(&mut self.waiting)
            .into_iter()
            .flat_map(|(_, keys)| keys)
        {
            if !self.line.begun {
                break;
            }
            while !(self.room)() {
                // One that does read may only need a moment.
                if waited >= ANSWER_MAX {
                    return Ok(());
                }
                std::thread::sleep(LOOK_AGAIN);
                waited += LOOK_AGAIN;
            }
            self.terminal.write_all(&[key])?;
            self.line.add(key, interrupt);
        }
        self.terminal.flush()
    }

    /// Until the shell has dealt with the last keys and edits a line again. Or
    /// they started a command, and it has the terminal by now: a Ctrl+C before
    /// that would miss it. Whether there was anything to wait for.
    fn wait_for_answer(&self, last: &Written) -> bool {
        let waits = last.since.elapsed() < ANSWER_MAX;
        if waits {
            self.printed.ask();
        }
        while last.since.elapsed() < ANSWER_MAX && !self.over.is_set() {
            let mode = (self.mode)();
            let started = !last.interrupts && mode.foreground != last.foreground;
            let answered = mode.edits && self.printed.count() != last.printed;
            if !last.pile && (started || answered) && last.since.elapsed() >= ANSWER_MIN {
                break;
            }
            std::thread::sleep(LOOK_AGAIN);
        }
        waits
    }
}

/// Whether this is one key: a character, also with Alt, or a key like an arrow.
/// A page sends each key by itself, and a pasted text as a whole. What the
/// terminal answers by itself is no key, since a program may wait for it.
fn is_one_key(keys: &[u8]) -> bool {
    match keys {
        [0x1b, b'O', key] => b"ABCDEFHPQRS".contains(key),
        // `R` is Shift and F3, but also where the cursor is. A number of three
        // digits marks an end of a pasted text.
        [0x1b, b'[', numbers @ .., key] => {
            let mut numbers = numbers.split(|byte| *byte == b';');
            b"ABCDEFHPQSZ~".contains(key)
                && numbers.all(|one| one.len() <= 2 && one.iter().all(u8::is_ascii_digit))
        }
        [0x1b, character @ ..] | character => {
            std::str::from_utf8(character).is_ok_and(|text| text.chars().count() <= 1)
        }
    }
}

/// Asks the terminal behind `master` for its mode, every time anew.
#[cfg(unix)]
pub(crate) fn mode_of(master: &dyn portable_pty::MasterPty) -> impl Fn() -> Mode + Send + use<> {
    use std::os::fd::{AsRawFd, BorrowedFd};
    // A descriptor of its own, since the session can be closed meanwhile.
    let terminal = master.as_raw_fd().and_then(|fd| {
        // SAFETY: `master` keeps the descriptor open during this call.
        unsafe { BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .ok()
    });
    move || {
        let mut state = std::mem::MaybeUninit::<libc::termios>::uninit();
        let known = terminal.as_ref().is_some_and(|terminal| {
            // SAFETY: the descriptor is open, and there is room for the answer.
            unsafe { libc::tcgetattr(terminal.as_raw_fd(), state.as_mut_ptr()) == 0 }
        });
        if !known {
            return Mode {
                interrupt: None,
                edits: false,
                foreground: 0,
            };
        }
        // SAFETY: filled in by the call that succeeded.
        let state = unsafe { state.assume_init() };
        let foreground = terminal.as_ref().map_or(0, |terminal| {
            // SAFETY: the descriptor is open.
            unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) }
        });
        let key = state.c_cc[libc::VINTR];
        let signals = state.c_lflag & libc::ISIG != 0 && key != libc::_POSIX_VDISABLE;
        Mode {
            interrupt: signals.then_some(key),
            edits: signals && state.c_lflag & libc::ICANON == 0,
            foreground,
        }
    }
}

/// Windows has no signal that overtakes the keys behind it.
#[cfg(not(unix))]
pub(crate) fn mode_of(_master: &dyn portable_pty::MasterPty) -> impl Fn() -> Mode + Send + use<> {
    || Mode {
        interrupt: None,
        edits: false,
        foreground: 0,
    }
}

#[cfg(test)]
mod pile_tests;

#[cfg(test)]
mod tests {
    use super::{ANSWER_MAX, ANSWER_MIN, Keys, Mode, PILE_MAX, Printed};
    use std::{
        io::{Result, Write},
        sync::{
            Arc, Mutex,
            atomic::{AtomicI32, Ordering},
        },
        time::{Duration, Instant},
    };

    pub(super) const EDITS: Mode = Mode {
        interrupt: Some(3),
        edits: true,
        foreground: 1,
    };

    /// Far less than if every key waited, and enough for a busy machine.
    pub(super) const AT_ONCE: Duration = Duration::from_secs(1);

    /// Whether it is quick once in a few tries, since a busy machine can hold
    /// any single one up.
    fn is_quick(once: impl Fn() -> Duration) -> bool {
        (0..10).any(|_| once() < ANSWER_MAX)
    }

    pub(super) type Written = (Instant, Vec<u8>);

    impl<W: Write, M: Fn() -> Mode> Keys<W, M> {
        /// Keys that arrive now, with nothing behind them.
        fn write(&mut self, keys: &[u8]) -> Result<()> {
            self.waiting.push_back((Instant::now(), keys.to_vec()));
            while !self.waiting.is_empty() {
                self.write_next()?;
            }
            Ok(())
        }
    }

    /// A terminal that notes what it gets and when, and may answer.
    #[derive(Clone, Default)]
    pub(super) struct Terminal {
        pub(super) got: Arc<Mutex<Vec<Written>>>,
        pub(super) answers: Option<Printed>,
    }

    impl Write for Terminal {
        fn write(&mut self, keys: &[u8]) -> Result<usize> {
            let mut got = self.got.lock().unwrap();
            got.push((Instant::now(), keys.to_vec()));
            if let Some(printed) = &self.answers {
                printed.add();
            }
            Ok(keys.len())
        }

        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    impl Terminal {
        pub(super) fn bytes(&self) -> Vec<u8> {
            let got = self.got.lock().unwrap();
            got.iter().flat_map(|(_, keys)| keys.clone()).collect()
        }

        /// From one write to the next.
        fn gaps(&self) -> Vec<Duration> {
            let got = self.got.lock().unwrap();
            got.windows(2).map(|two| two[1].0 - two[0].0).collect()
        }
    }

    #[test]
    fn every_key_is_written_once_and_in_its_order() {
        let printed = Printed::default();
        let terminal = Terminal {
            answers: Some(printed.clone()),
            ..Terminal::default()
        };
        let mut keys = Keys::new(terminal.clone(), || EDITS, printed);
        let (queue, waiting) = std::sync::mpsc::channel();
        let mut typed = Vec::new();
        let mut state = 7_u32;
        for _ in 0..100 {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let length = (state >> 16) as usize % 6;
            // One key in four interrupts, also at both ends and in a row.
            let chunk: Vec<u8> = (0..length)
                .map(|at| match (state >> (at * 3)) % 4 {
                    0 => 3,
                    other => b'a' + other as u8 + at as u8,
                })
                .collect();
            keys.write(&chunk).unwrap();
            queue.send((Instant::now(), chunk.clone())).unwrap();
            typed.extend(chunk);
        }
        assert!(typed.iter().filter(|key| **key == 3).count() > 25);
        assert_eq!(terminal.bytes(), typed);
        // And all of them once more, piled up.
        drop(queue);
        keys.run(&waiting).unwrap();
        assert_eq!(terminal.bytes(), typed.repeat(2));
    }

    #[test]
    fn every_read_of_the_terminal_counts() {
        let printed = Printed::default();
        let mut terminal = printed.counting(&b"four"[..]);
        let mut buffer = [0; 2];
        for reads in 1..=3 {
            // Several of them can go into one frame.
            std::io::Read::read(&mut terminal, &mut buffer).unwrap();
            assert_eq!(printed.count(), reads);
        }
    }

    #[test]
    fn an_interrupt_and_the_keys_around_it_arrive_apart() {
        for _ in 0..50 {
            let printed = Printed::default();
            let terminal = Terminal {
                answers: Some(printed.clone()),
                ..Terminal::default()
            };
            let mut keys = Keys::new(terminal.clone(), || EDITS, printed);
            let started = Instant::now();
            keys.write(b"ls\r\x03\x03pwd\r").unwrap();
            assert_eq!(terminal.bytes(), b"ls\r\x03\x03pwd\r");
            // On a machine that stood still for so long they are a pile.
            if started.elapsed() >= PILE_MAX {
                continue;
            }
            let gaps = terminal.gaps();
            assert_eq!(gaps.len(), 3);
            for gap in gaps {
                assert!(gap >= ANSWER_MIN, "{gap:?}");
            }
            return;
        }
        panic!("the machine stands still every time");
    }

    #[test]
    fn other_keys_never_wait_and_nobody_waits_for_long() {
        let terminal = Terminal::default();
        let mut keys = Keys::new(terminal.clone(), || EDITS, Printed::default());
        let started = Instant::now();
        for _ in 0..1_000 {
            keys.write(b"typed").unwrap();
        }
        assert!(started.elapsed() < AT_ONCE);

        // This terminal never answers, and the keys go on all the same.
        std::thread::sleep(ANSWER_MAX);
        keys.write(b"\x03").unwrap();
        keys.write(b"l").unwrap();
        assert!(*terminal.gaps().last().unwrap() >= ANSWER_MAX);
        assert!(terminal.bytes().ends_with(b"typed\x03l"));
        // A person takes longer than that, and then nothing waits.
        let keys = std::cell::RefCell::new(keys);
        assert!(is_quick(|| {
            std::thread::sleep(ANSWER_MAX);
            let typed = Instant::now();
            keys.borrow_mut().write(b"\x03").unwrap();
            typed.elapsed()
        }));
    }

    #[test]
    fn an_interrupt_goes_out_once_the_command_has_the_terminal() {
        assert!(is_quick(|| {
            let started = Arc::new(AtomicI32::new(1));
            let foreground = started.clone();
            let has_terminal = started.clone();
            let mode = move || Mode {
                foreground: foreground.load(Ordering::SeqCst),
                ..EDITS
            };
            let terminal = Terminal::default();
            let mut keys = Keys::new(terminal.clone(), mode, Printed::default());
            let shell = std::thread::spawn(move || {
                std::thread::sleep(2 * ANSWER_MIN);
                started.store(2, Ordering::SeqCst);
            });
            keys.write(b"sleep 9\r\x03").unwrap();
            let in_time = has_terminal.load(Ordering::SeqCst) == 2;
            shell.join().unwrap();
            let gap = terminal.gaps()[0];
            assert!(in_time || gap >= ANSWER_MAX, "{gap:?}");
            gap
        }));
    }

    #[test]
    fn nothing_waits_when_a_command_or_a_full_screen_program_has_the_keys() {
        for mode in [
            Mode {
                interrupt: Some(3),
                edits: false,
                foreground: 1,
            },
            Mode {
                interrupt: None,
                edits: false,
                foreground: 1,
            },
        ] {
            let terminal = Terminal::default();
            let mut keys = Keys::new(terminal.clone(), move || mode, Printed::default());
            let started = Instant::now();
            for _ in 0..20 {
                keys.write(b"\x03q").unwrap();
            }
            assert!(started.elapsed() < AT_ONCE);
            assert_eq!(terminal.bytes(), b"\x03q".repeat(20));
        }
    }

    #[test]
    fn no_new_line_is_written_once_the_terminal_is_over() {
        let terminal = Terminal::default();
        let mut keys = Keys::new(terminal.clone(), || EDITS, Printed::default());
        let over = keys.over();
        let (queue, waiting) = std::sync::mpsc::channel();
        // Commands that are each cut off, sent at once.
        for number in 0..600 {
            let keys: &[u8] = if number % 2 == 0 { b"ls\r" } else { b"\x03" };
            queue.send((Instant::now(), keys.to_vec())).unwrap();
        }
        let writer = std::thread::spawn(move || keys.run(&waiting));
        while terminal.bytes().is_empty() {
            std::thread::sleep(super::LOOK_AGAIN);
        }
        over.set();
        let written = terminal.bytes().len();
        std::thread::sleep(3 * ANSWER_MAX);
        // But for one that was on its way.
        assert!(terminal.bytes().len() <= written + 3);
        // The terminal gets the end of the keys only when nobody can type any
        // more, and that is after the hangup.
        assert!(!writer.is_finished());
        drop(queue);
        writer.join().unwrap().unwrap();
        assert!(terminal.bytes().len() <= written + 3);
    }

    #[test]
    fn a_line_that_has_begun_is_written_to_its_end() {
        let paste = ["\x1b[200~ls\rpw", "d\r\x1b[201~", "\r"];
        let cases: [(&str, &[&str], &str); 8] = [
            ("ec", &["h", "o\r", "ls\r"], "ho\r"),
            ("ec", &["ho a\rls\r"], "ho a\r"),
            // Never ended, so all of it.
            ("ec", &["h", "o"], "ho"),
            // Ended, or never begun.
            ("ls\r", &["pwd\r"], ""),
            ("", &["ls\r"], ""),
            // Whatever is behind a Ctrl+C is another line.
            ("ec", &["\x03", "ls\r"], "\x03"),
            // An Enter in a pasted text ends nothing.
            (
                "ec",
                &[paste[0], paste[1], paste[2], "ls\r"],
                "\x1b[200~ls\rpwd\r\x1b[201~\r",
            ),
            (paste[0], &[paste[1], paste[2], "ls\r"], "d\r\x1b[201~\r"),
        ];
        for (before, waiting, rest) in cases {
            let terminal = Terminal::default();
            let mut keys = Keys::new(terminal.clone(), || EDITS, Printed::default());
            keys.write(before.as_bytes()).unwrap();
            let (queue, typed) = std::sync::mpsc::channel();
            for keys in waiting {
                let keys = keys.as_bytes().to_vec();
                queue.send((Instant::now(), keys)).unwrap();
            }
            drop(queue);
            keys.over().set();
            keys.run(&typed).unwrap();
            let expected = [before, rest].concat();
            assert_eq!(terminal.bytes(), expected.as_bytes(), "{before:?}");
        }
    }

    #[test]
    fn the_rest_of_a_line_never_waits_for_a_program_that_reads_nothing() {
        for (room, expected) in [(0, "ec"), (3, "echo ")] {
            let terminal = Terminal::default();
            let left = Arc::new(AtomicI32::new(room));
            let has_room = move || left.fetch_sub(1, Ordering::SeqCst) > 0;
            let mut keys =
                Keys::new(terminal.clone(), || EDITS, Printed::default()).with_room(has_room);
            keys.write(b"ec").unwrap();
            let (queue, typed) = std::sync::mpsc::channel();
            let rest = format!("ho {}", "x".repeat(90_000)).into_bytes();
            queue.send((Instant::now(), rest)).unwrap();
            drop(queue);
            keys.over().set();
            keys.run(&typed).unwrap();
            assert_eq!(terminal.bytes(), expected.as_bytes());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_terminal_that_nobody_reads_runs_out_of_room() {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize::default())
            .unwrap();
        let mut state = std::mem::MaybeUninit::<libc::termios>::uninit();
        let terminal = pair.master.as_raw_fd().unwrap();
        // SAFETY: the descriptor is open, and `state` is filled in before it is
        // read. Every key counts then, not only whole lines.
        unsafe {
            assert_eq!(libc::tcgetattr(terminal, state.as_mut_ptr()), 0);
            libc::cfmakeraw(state.as_mut_ptr());
            assert_eq!(libc::tcsetattr(terminal, libc::TCSANOW, state.as_ptr()), 0);
        }
        let room = crate::workspace::line::room_of(pair.master.as_ref());
        let mut writer = pair.master.take_writer().unwrap();
        assert!(room());
        let mut written = 0;
        while room() {
            writer.write_all(b"x").unwrap();
            written += 1;
            assert!(written < 1_000_000);
        }
        // Its end would wait for room.
        std::mem::forget(writer);
    }

    #[test]
    fn a_wait_for_the_shell_ends_with_the_terminal() {
        assert!(is_quick(|| {
            let mut keys = Keys::new(Terminal::default(), || EDITS, Printed::default());
            let over = keys.over();
            let started = Instant::now();
            keys.write(b"\x03").unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(ANSWER_MIN);
                over.set();
            });
            keys.write(b"ls\r").unwrap();
            started.elapsed()
        }));
    }
}
