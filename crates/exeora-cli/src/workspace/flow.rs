//! The pace of a terminal: a shell prints as fast as its viewer shows it.
//!
//! A local terminal makes a program wait while it draws. Here the viewer is a
//! browser somewhere else, which says how far it has drawn. Past a window of
//! output that it has not shown yet the CLI stops reading the shell, which
//! then waits the way it does for a terminal on the same machine. Keys never
//! come through here, so they reach the shell at any time.

use std::{
    sync::{Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// What a frame takes beside its data, so that many small ones count too.
const FRAME_BYTES: u64 = 128;

const WINDOW_MIN: u64 = 128 * 1024;
const WINDOW_START: u64 = 512 * 1024;
/// Below the relay's own limit for output that waits.
const WINDOW_MAX: u64 = 3 * 1024 * 1024;

/// A viewer answers in steps, so this much may stay without an answer.
const ANSWER_SLACK: u64 = 64 * 1024;

/// The window follows the viewer: it grows to what the viewer shows in the
/// first of these times, so that distance does not slow a quick one down, and
/// shrinks when it takes longer than the second to be shown, so that a key
/// takes effect on the screen in about a second at most.
const QUICK: Duration = Duration::from_millis(400);
const SLOW: Duration = Duration::from_millis(800);

/// How much a viewer shows before its speed is known. Half of the first window,
/// so that the rest of a large output leaves after one round trip, and enough
/// for answers that arrive together not to look like a quick viewer.
const SPEED_STEP: u64 = 256 * 1024;

/// How long the shell waits for a viewer that says nothing. The slowest link
/// anybody works on shows the next piece in a fraction of it, and a command
/// must not hang on a laptop that was closed. From here on the shell goes on
/// without the viewer, until it has caught up.
const VIEWER_SILENCE: Duration = Duration::from_secs(10);

/// The pause after each window for a viewer that is silent or gone, the smallest
/// one. It leaves a command megabytes a second.
const SILENT_PAUSE: Duration = Duration::from_millis(50);

pub(crate) struct Flow {
    state: Mutex<State>,
    changed: Condvar,
    silence: Duration,
}

struct State {
    /// The viewer says what it shows, so the shell keeps to its pace.
    on: bool,
    /// The shell is over: nothing waits any more, whoever comes.
    over: bool,
    /// The terminal was closed, so nobody sees what is still printed.
    closed: bool,
    /// One more read goes ahead, however far behind the viewer is.
    asked: bool,
    /// The viewer was silent for too long. Holds until it has caught up.
    silent: bool,
    sent: u64,
    /// What the viewer said it has shown.
    shown: u64,
    /// What is not waited for any more, shown or not.
    done: u64,
    window: u64,
    /// Output whose way to the viewer is timed: up to where, and since when.
    timed: Option<(u64, Instant)>,
    /// Up to where the viewer was when its speed began to be taken, and when.
    speed: Option<(u64, Instant)>,
}

impl State {
    fn is_full(&self) -> bool {
        self.sent - self.done >= self.window
    }

    /// Waits for nothing that was sent until now.
    fn start(&mut self, silent: bool, window: u64) {
        self.silent = silent;
        self.window = window;
        self.shown = self.sent;
        self.done = self.sent;
        self.timed = None;
        self.speed = None;
    }

    /// Fits the window to a viewer that has just shown up to `position`.
    fn follow(&mut self, position: u64) {
        if let Some((sent, since)) = self.timed
            && position + ANSWER_SLACK >= sent
        {
            if since.elapsed() > SLOW {
                self.window = (self.window / 2).max(WINDOW_MIN);
                self.speed = None;
            }
            self.timed = None;
        }
        // From one answer to another, so the way there and back does not count.
        let (from, since) = *self.speed.get_or_insert((position, Instant::now()));
        if position - from >= SPEED_STEP {
            let took = since.elapsed().as_millis().max(1) as u64;
            let shows = (position - from) * QUICK.as_millis() as u64 / took;
            self.window = self.window.max(shows.min(WINDOW_MAX));
            self.speed = Some((position, Instant::now()));
        }
    }
}

impl Flow {
    pub(crate) fn new(on: bool) -> Self {
        Self::with_silence(on, VIEWER_SILENCE)
    }

    fn with_silence(on: bool, silence: Duration) -> Self {
        Self {
            state: Mutex::new(State {
                on,
                over: false,
                closed: false,
                asked: false,
                silent: false,
                sent: 0,
                shown: 0,
                done: 0,
                window: WINDOW_START,
                timed: None,
                speed: None,
            }),
            changed: Condvar::new(),
            silence,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Nobody is watching any more. The shell goes on as with a silent viewer:
    /// it waits for nobody, and leaves the relay time to take its output in, so
    /// that whoever comes next gets in at once.
    pub(crate) fn leave(&self) {
        let mut state = self.state();
        if state.on {
            state.start(true, WINDOW_MIN);
            self.changed.notify_all();
        }
    }

    /// Another viewer took the terminal over. What was on its way is not waited
    /// for.
    pub(crate) fn watch(&self, on: bool) {
        let mut state = self.state();
        state.on = on;
        state.start(false, WINDOW_START);
        self.changed.notify_all();
    }

    /// Whether somebody asked for a pace.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn is_on(&self) -> bool {
        self.state().on
    }

    /// The shell is over, or about to be: what it still prints goes out.
    pub(crate) fn end(&self) {
        self.state().over = true;
        self.changed.notify_all();
    }

    /// The terminal is closed: what it still prints goes nowhere. It is read all
    /// the same, since a shell that waits for its terminal could not end.
    pub(crate) fn close(&self) {
        self.state().closed = true;
        self.end();
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state().closed
    }

    /// The viewer has shown everything up to `position`. One that was never
    /// sent, or that it had shown before, says nothing.
    pub(crate) fn shown(&self, position: u64) {
        let mut state = self.state();
        if !state.on || position <= state.shown || position > state.sent {
            return;
        }
        state.shown = position;
        state.done = state.done.max(position);
        state.follow(position);
        if state.sent - position < state.window {
            state.silent = false;
        }
        self.changed.notify_all();
    }

    /// Lets the reader go ahead once. What a shell says to a key can be waited
    /// for, and is little.
    pub(crate) fn let_one_through(&self) {
        self.state().asked = true;
        self.changed.notify_all();
    }

    /// Waits until the viewer is close enough behind for more output.
    pub(crate) fn wait_for_room(&self) {
        let mut state = self.state();
        let mut heard = (state.shown, Instant::now());
        while state.on && !state.over && state.is_full() && !state.asked {
            if state.silent {
                state.done = state.sent;
                drop(state);
                std::thread::sleep(SILENT_PAUSE);
                return;
            }
            let Some(left) = self.silence.checked_sub(heard.1.elapsed()) else {
                state.silent = true;
                state.window = WINDOW_MIN;
                continue;
            };
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(|poison| poison.into_inner())
                .0;
            if state.shown != heard.0 {
                heard = (state.shown, Instant::now());
            }
        }
        state.asked = false;
    }

    /// Counts a frame that is about to go out. Its position, when the viewer
    /// is one that answers with it.
    pub(crate) fn send(&self, data: usize) -> Option<u64> {
        let mut state = self.state();
        let waiting = state.sent - state.done;
        state.sent += data as u64 + FRAME_BYTES;
        // What a person types is answered for much later, so the time counts
        // from the last output before there is enough of it for an answer.
        if state.timed.is_none() || waiting < ANSWER_SLACK {
            state.timed = Some((state.sent, Instant::now()));
        }
        if waiting < ANSWER_SLACK {
            state.speed = None;
        }
        state.on.then_some(state.sent)
    }
}

#[cfg(test)]
mod tests {
    use super::{Flow, SILENT_PAUSE, SPEED_STEP, WINDOW_MAX, WINDOW_MIN, WINDOW_START};
    use std::{
        sync::{Arc, mpsc},
        thread,
        time::{Duration, Instant},
    };

    const FRAME: usize = 16 * 1024;

    /// Sends until the window is full and returns the last position.
    fn fill(flow: &Flow) -> u64 {
        for _ in 0..1_000 {
            let last = flow.send(FRAME).expect("a position");
            if flow.state().is_full() {
                return last;
            }
        }
        panic!("the window never fills");
    }

    /// Whether a reader that starts to wait now is let go within the time.
    fn goes_on(flow: &Arc<Flow>, within: Duration) -> bool {
        let (done, waited) = mpsc::channel();
        let flow = flow.clone();
        thread::spawn(move || {
            flow.wait_for_room();
            let _ = done.send(());
        });
        waited.recv_timeout(within).is_ok()
    }

    /// A reader that waits already.
    fn waiting(flow: &Arc<Flow>) -> thread::JoinHandle<()> {
        let flow = flow.clone();
        let reader = thread::spawn(move || flow.wait_for_room());
        thread::sleep(SOON);
        assert!(!reader.is_finished());
        reader
    }

    /// Long before the reader would look again by itself.
    fn goes_on_now(reader: thread::JoinHandle<()>) {
        let started = Instant::now();
        while !reader.is_finished() {
            assert!(started.elapsed() < LATER, "nobody told the reader");
            thread::sleep(Duration::from_millis(1));
        }
        reader.join().expect("the reader");
    }

    const SOON: Duration = Duration::from_millis(100);
    const LATER: Duration = Duration::from_secs(5);

    #[test]
    fn without_a_viewer_that_answers_nothing_waits_or_is_numbered() {
        let flow = Arc::new(Flow::new(false));
        flow.leave();
        for _ in 0..1_000 {
            flow.wait_for_room();
            assert_eq!(flow.send(FRAME), None);
        }
    }

    #[test]
    fn a_full_window_waits_for_the_viewer() {
        let flow = Arc::new(Flow::new(true));
        let last = fill(&flow);
        assert!(last >= WINDOW_START && last < WINDOW_START + 2 * FRAME as u64);
        let reader = waiting(&flow);
        flow.shown(last);
        goes_on_now(reader);
    }

    #[test]
    fn a_reader_that_is_asked_goes_ahead_once() {
        let flow = Arc::new(Flow::new(true));
        fill(&flow);
        let reader = waiting(&flow);
        flow.let_one_through();
        goes_on_now(reader);
        assert!(!goes_on(&flow, SOON));
    }

    #[test]
    fn positions_that_mean_nothing_change_nothing() {
        let flow = Arc::new(Flow::new(true));
        let last = fill(&flow);
        for position in [0, last + 1, u64::MAX] {
            flow.shown(position);
            assert_eq!(flow.state().shown, 0, "{position}");
        }
        assert!(!goes_on(&flow, SOON));
        flow.shown(last);
        flow.shown(1);
        assert_eq!(flow.state().shown, last);
    }

    #[test]
    fn a_silent_viewer_is_waited_for_once_until_it_has_caught_up() {
        let flow = Arc::new(Flow::with_silence(true, Duration::from_millis(200)));
        let started = Instant::now();
        fill(&flow);
        assert!(goes_on(&flow, LATER));
        assert!(started.elapsed() >= Duration::from_millis(200));
        // From here on it goes on, a window at a time.
        let started = Instant::now();
        for _ in 0..200 {
            flow.wait_for_room();
            flow.send(FRAME);
        }
        assert!(started.elapsed() >= 5 * SILENT_PAUSE);
        assert!(started.elapsed() < LATER);
        // An answer that is still far behind changes nothing.
        flow.shown(1);
        assert!(flow.state().silent);
        // Once it is close again the shell keeps to its pace again.
        let sent = flow.state().sent;
        flow.shown(sent);
        assert!(!flow.state().silent);
        fill(&flow);
        assert!(!goes_on(&flow, SOON));
    }

    #[test]
    fn a_takeover_and_the_end_let_the_reader_go() {
        for let_go in [
            (|flow| flow.watch(false)) as fn(&Flow),
            |flow| flow.leave(),
            |flow| flow.watch(true),
            |flow| flow.end(),
        ] {
            let flow = Arc::new(Flow::new(true));
            fill(&flow);
            let reader = waiting(&flow);
            let_go(&flow);
            goes_on_now(reader);
        }
        // Whoever comes after the end, nothing waits again.
        let flow = Arc::new(Flow::new(true));
        flow.end();
        flow.watch(true);
        fill(&flow);
        assert!(goes_on(&flow, LATER));
    }

    #[test]
    fn typing_does_not_count_as_a_slow_viewer() {
        let flow = Flow::new(true);
        let mut last = 0;
        for _ in 0..300 {
            last = flow.send(1).expect("a position");
            flow.state().timed.as_mut().expect("a time").1 -= Duration::from_secs(5);
        }
        last = flow.send(1).unwrap_or(last);
        flow.shown(last);
        assert!(flow.state().window >= WINDOW_START);
    }

    /// A first answer, and the rest of the window in the given time after it.
    fn show_in(flow: &Flow, time: Duration) {
        let last = fill(flow);
        flow.shown(last - SPEED_STEP);
        flow.state().speed.as_mut().expect("a time").1 -= time;
        flow.shown(last);
    }

    #[test]
    fn the_window_grows_with_the_first_answers_to_what_the_viewer_shows() {
        // 256 kB in 100 ms are 1 MB in the time that the window is for.
        let flow = Flow::new(true);
        show_in(&flow, Duration::from_millis(100));
        let window = flow.state().window;
        assert!(
            window > WINDOW_START && window <= 4 * SPEED_STEP,
            "{window}"
        );
        // One that is no quicker than the first window stays with it.
        let flow = Flow::new(true);
        show_in(&flow, Duration::from_millis(250));
        assert_eq!(flow.state().window, WINDOW_START);
        // However quick, there is an end to it.
        let flow = Flow::new(true);
        show_in(&flow, Duration::ZERO);
        assert_eq!(flow.state().window, WINDOW_MAX);
    }

    #[test]
    fn a_pause_of_the_shell_does_not_count_for_the_speed() {
        let flow = Flow::new(true);
        let last = fill(&flow);
        flow.shown(last);
        assert!(flow.state().speed.is_some());
        flow.send(FRAME);
        assert!(flow.state().speed.is_none());
    }

    #[test]
    fn the_window_shrinks_for_a_slow_viewer_down_to_its_bound() {
        let flow = Flow::new(true);
        for _ in 0..5 {
            let last = fill(&flow);
            flow.state().timed = Some((last, Instant::now() - Duration::from_secs(1)));
            flow.shown(last);
        }
        assert_eq!(flow.state().window, WINDOW_MIN);
    }

    /// Mulberry32: the same play on every run.
    fn random(state: &mut u32) -> u32 {
        *state = state.wrapping_add(0x6d2b_79f5);
        let mut t = (*state ^ (*state >> 15)).wrapping_mul(1 | *state);
        t = t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t)) ^ t;
        t ^ (t >> 14)
    }

    /// Answers that are lost, late, repeated, out of order or invented, viewers
    /// that vanish, leave and take over: a shell may wait, and never for ever.
    #[test]
    fn whatever_a_viewer_does_the_shell_reaches_its_end() {
        const SILENCE: Duration = Duration::from_millis(20);
        const FRAMES: u64 = 1_500;
        let play = |seed: u32| {
            let flow = Arc::new(Flow::with_silence(true, SILENCE));
            let reader = {
                let flow = flow.clone();
                thread::spawn(move || {
                    for _ in 0..FRAMES {
                        flow.wait_for_room();
                        let state = flow.state();
                        // What waits for a viewer has an end, whatever it said.
                        assert!(!state.on || state.sent - state.done < state.window);
                        drop(state);
                        flow.send(FRAME);
                    }
                })
            };
            let mut state = seed;
            let started = Instant::now();
            while !reader.is_finished() {
                assert!(started.elapsed() < 6 * LATER, "seed {seed} waits for ever");
                let (roll, value) = (random(&mut state) % 100, u64::from(random(&mut state)));
                let (sent, shown) = {
                    let state = flow.state();
                    (state.sent, state.shown)
                };
                match roll {
                    0..60 => flow.shown(shown + value % (sent - shown + 1)),
                    60..75 => flow.shown(shown.saturating_sub(value % 100_000)),
                    75..80 => flow.shown(sent + 1 + value),
                    80..82 => flow.watch(true),
                    82 if value % 2 == 0 => flow.watch(false),
                    82 => flow.leave(),
                    // Says nothing, sometimes for longer than is waited for.
                    83..85 => thread::sleep(2 * SILENCE),
                    _ => thread::sleep(Duration::from_micros(value % 500)),
                }
                if roll == 82 {
                    thread::sleep(Duration::from_micros(value % 500));
                    flow.watch(true);
                }
            }
            reader.join().expect("the reader");
            assert_eq!(flow.state().sent, FRAMES * (FRAME as u64 + 128));
        };
        // At once, since most of the time is waiting.
        thread::scope(|scope| {
            for seed in 1..=8 {
                scope.spawn(move || play(seed));
            }
        });
    }

    #[test]
    fn a_viewer_that_vanished_is_waited_for_once() {
        const SILENCE: Duration = Duration::from_millis(200);
        let flow = Arc::new(Flow::with_silence(true, SILENCE));
        let (done, went) = mpsc::channel();
        let shell = flow.clone();
        let started = Instant::now();
        thread::spawn(move || {
            for _ in 0..100 {
                shell.wait_for_room();
                shell.send(FRAME);
            }
            let _ = done.send(());
        });
        // One wait, and then a pause for each of its smallest windows.
        went.recv_timeout(LATER).expect("the shell goes on");
        assert!(started.elapsed() >= SILENCE);
        assert!(flow.state().silent);
    }

    #[test]
    fn a_viewer_that_does_not_answer_is_not_waited_for() {
        let flow = Arc::new(Flow::new(true));
        fill(&flow);
        flow.watch(false);
        let started = Instant::now();
        for _ in 0..1_000 {
            flow.wait_for_room();
            assert_eq!(flow.send(FRAME), None);
            assert!(started.elapsed() < LATER);
        }
        // Whoever comes next waits for nothing that was sent before.
        flow.watch(true);
        assert!(goes_on(&flow, LATER));
        fill(&flow);
        assert!(!goes_on(&flow, SOON));
    }

    #[test]
    fn with_nobody_watching_the_shell_goes_on_at_a_bounded_rate() {
        const WINDOWS: u32 = 20;
        let flow = Arc::new(Flow::new(true));
        flow.leave();
        let started = Instant::now();
        let mut sent = 0;
        while sent < u64::from(WINDOWS) * WINDOW_MIN {
            flow.wait_for_room();
            flow.send(FRAME);
            sent += FRAME as u64;
        }
        let took = started.elapsed();
        // Pauses, and not one wait for an answer.
        assert!(took >= (WINDOWS - 2) * SILENT_PAUSE, "{took:?}");
        assert!(took < LATER, "{took:?}");
        // Whoever comes next is waited for again.
        flow.watch(true);
        fill(&flow);
        assert!(!goes_on(&flow, SOON));
    }
}
