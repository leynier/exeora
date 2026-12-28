//! The minute that background commands live on after the connection is lost.
//!
//! A connection drops for a second or two whenever the network changes, and a
//! dev server should not end for that. So what `start_command` started goes on
//! for up to 60 seconds, and is ended when the connection is not back by then.
//! Nobody can reach it during that time, so it ends at once when there is no
//! longer a right to it: the machine was refused, the person signed out, or
//! its project was taken off this machine.
//!
//! Only a command that a later call has asked about goes on. Of any other it
//! is not known whether the agent ever got its handle. It would start the
//! command again, and there would be two.
//!
//! This watches the clock in a task of its own. The loop that connects can be
//! held up for longer than a minute by a request that nobody answers.

use super::{mcp_notice, served_roots};
use crate::{auth::AuthManager, protocol::RESUME_GAP_MS, tools::ToolEngine};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tokio_util::task::AbortOnDropHandle;

const MINUTE_MS: u64 = 60_000;
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// A keychain that did not answer may have asked a person, who does not want to
/// be asked every second.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(10);
/// How long after waking a lost connection is one that the sleep took.
const JUST_WOKEN_MS: u64 = 10_000;

/// Milliseconds since some moment, of a clock that goes on during sleep.
type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub(super) struct Minute {
    engine: Arc<ToolEngine>,
    auth: Arc<AuthManager>,
    config_path: PathBuf,
    json_output: bool,
    clock: Clock,
    state: Mutex<State>,
}

struct State {
    /// When the connection was lost, for as long as it is and something may
    /// still run.
    cut_at: Option<u64>,
    looked_at: u64,
    /// The last look before a sleep, and the first one after it.
    slept: Option<(u64, u64)>,
}

impl Minute {
    pub(super) fn new(
        engine: Arc<ToolEngine>,
        auth: Arc<AuthManager>,
        config_path: PathBuf,
        json_output: bool,
    ) -> Self {
        Self::with_clock(engine, auth, config_path, json_output, Arc::new(now))
    }

    fn with_clock(
        engine: Arc<ToolEngine>,
        auth: Arc<AuthManager>,
        config_path: PathBuf,
        json_output: bool,
        clock: Clock,
    ) -> Self {
        let looked_at = clock();
        Self {
            engine,
            auth,
            config_path,
            json_output,
            clock,
            state: Mutex::new(State {
                cut_at: None,
                looked_at,
                slept: None,
            }),
        }
    }

    pub(super) fn watch(self: &Arc<Self>) -> AbortOnDropHandle<()> {
        let minute = self.clone();
        AbortOnDropHandle::new(tokio::spawn(async move {
            let clock = async {
                let mut tick = every_second();
                loop {
                    tick.tick().await;
                    minute.look().await;
                }
            };
            // Beside the clock, which must not wait for the keychain.
            let sign_in = async {
                let mut tick = every_second();
                loop {
                    tick.tick().await;
                    if !minute.look_who_is_signed_in().await {
                        tokio::time::sleep(ASK_AGAIN_AFTER).await;
                    }
                }
            };
            tokio::join!(clock, sign_in);
        }))
    }

    /// The connection is lost, or could not be made again. The minute counts
    /// from the first of these calls, and time asleep is part of it.
    pub(super) async fn cut(&self) {
        let mut state = self.state.lock().await;
        if state.cut_at.is_none() {
            let now = (self.clock)();
            let before_sleep = state
                .slept
                .filter(|(_, woke)| now.saturating_sub(*woke) < JUST_WOKEN_MS)
                .map(|(before, _)| before);
            state.cut_at = Some(before_sleep.unwrap_or_else(|| {
                // The sleep that nobody has noticed yet, or a moment ago.
                state.looked_at.min(now)
            }));
            let left = self.engine.keep_known().await;
            if left > 0 && !self.is_over(&state) {
                mcp_notice(self.json_output, &going_on(left));
            }
        }
        self.end_if_over(&mut state).await;
    }

    /// The gateway has let this machine in again. Too late is too late, also
    /// when nobody has looked at the clock since.
    pub(super) async fn connected(&self) {
        let mut state = self.state.lock().await;
        self.end_if_over(&mut state).await;
        if state.cut_at.take().is_some() {
            self.engine
                .keep_roots(&served_roots(&self.config_path))
                .await;
        }
        state.slept = None;
        state.looked_at = (self.clock)();
    }

    /// There is no right to what still runs.
    pub(super) async fn end(&self) {
        let mut state = self.state.lock().await;
        state.cut_at = None;
        self.engine.kill_all().await;
    }

    async fn look(&self) {
        let mut state = self.state.lock().await;
        let now = (self.clock)();
        if now.saturating_sub(state.looked_at) > RESUME_GAP_MS {
            state.slept = Some((state.looked_at, now));
        }
        state.looked_at = now;
        self.end_if_over(&mut state).await;
        if state.cut_at.is_some() {
            self.engine
                .keep_roots(&served_roots(&self.config_path))
                .await;
        }
    }

    /// Answers whether that could be seen.
    async fn look_who_is_signed_in(&self) -> bool {
        if self.state.lock().await.cut_at.is_none() {
            return true;
        }
        // Not under the lock: the keychain can take its time, and the way
        // back must not wait for it.
        let same = self.auth.is_same_sign_in().await;
        if same == Some(false) {
            let mut state = self.state.lock().await;
            if state.cut_at.take().is_some() {
                self.engine.kill_all().await;
            }
        }
        same.is_some()
    }

    fn is_over(&self, state: &State) -> bool {
        state
            .cut_at
            .is_some_and(|cut| (self.clock)().saturating_sub(cut) >= MINUTE_MS)
    }

    async fn end_if_over(&self, state: &mut State) {
        if self.is_over(state) {
            state.cut_at = None;
            self.engine.kill_all().await;
        }
    }
}

fn every_second() -> tokio::time::Interval {
    let mut tick = tokio::time::interval(LOOK_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick
}

fn going_on(left: usize) -> String {
    let what = match left {
        1 => "1 background command goes on".to_owned(),
        _ => format!("{left} background commands go on"),
    };
    format!(
        "{what} without a connection, for up to {} seconds.",
        MINUTE_MS / 1000
    )
}

#[cfg(unix)]
fn now() -> u64 {
    // The one that does not stand still while the machine sleeps.
    #[cfg(target_os = "linux")]
    const CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
    #[cfg(not(target_os = "linux"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the call writes the time to memory of that type.
    unsafe { libc::clock_gettime(CLOCK, &mut time) };
    time.tv_sec as u64 * 1000 + time.tv_nsec as u64 / 1_000_000
}

#[cfg(windows)]
fn now() -> u64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        // Counts the time asleep as well.
        safe fn GetTickCount64() -> u64;
    }
    GetTickCount64()
}

#[cfg(all(test, unix))]
mod tests {
    use super::{MINUTE_MS, Minute};
    use crate::{
        auth::stand_in::{Mode, Ring},
        config::ConfigStore,
        protocol::ToolName,
        tools::ToolEngine,
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    struct Fixture {
        minute: Arc<Minute>,
        ring: Ring,
        engine: Arc<ToolEngine>,
        time: Arc<AtomicU64>,
        home: TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let config_path = home.path().join("config.json");
            let root = home.path().join("project");
            std::fs::create_dir(&root).unwrap();
            let config = json!({
                "projects": [{ "id": "prj_1", "slug": "one", "name": "One", "root": root }],
            });
            std::fs::write(&config_path, config.to_string()).unwrap();
            ConfigStore::load_from(config_path.clone()).expect("a config");
            let engine = Arc::new(ToolEngine::with_limits(None).unwrap());
            let (ring, auth) = Ring::signed_in(home.path());
            let auth = Arc::new(auth);
            // Not zero, so that a time before it can be told from none.
            let time = Arc::new(AtomicU64::new(1_000_000));
            let clock = time.clone();
            let clock = Arc::new(move || clock.load(Ordering::SeqCst));
            Self {
                minute: Arc::new(Minute::with_clock(
                    engine.clone(),
                    auth,
                    config_path,
                    true,
                    clock,
                )),
                ring,
                engine,
                time,
                home,
            }
        }

        async fn call(&self, tool: ToolName, arguments: Value) -> Result<Value, String> {
            let root = self.home.path().join("project");
            let cancel = CancellationToken::new();
            self.engine
                .execute_for_project(&root, "prj_1", tool, arguments, cancel)
                .await
                .map_err(|error| json!(error.code).as_str().unwrap().to_owned())
        }

        /// A command that a later call has asked about.
        async fn known(&self) -> String {
            let id = self.started().await;
            assert_eq!(self.state(&id).await, "running");
            id
        }

        async fn started(&self) -> String {
            let command = json!({ "command": "sleep 60" });
            let started = self.call(ToolName::StartCommand, command).await.unwrap();
            started["processId"].as_str().unwrap().to_owned()
        }

        async fn state(&self, id: &str) -> String {
            let ask = json!({ "processId": id });
            match self.call(ToolName::GetCommandOutput, ask).await {
                Ok(output) if output["running"] == true => "running".to_owned(),
                Ok(output) => format!("exit {}", output["exitCode"]),
                Err(code) => code,
            }
        }

        /// Time in which the task looks once a second.
        async fn pass(&self, seconds: u64) {
            for _ in 0..seconds {
                self.time.fetch_add(1_000, Ordering::SeqCst);
                self.minute.look().await;
            }
        }

        /// Waits for the task that watches, in real time.
        async fn ended_within(&self, seconds: u64) -> bool {
            let since = std::time::Instant::now();
            while self.engine.running_processes().await > 0 {
                if since.elapsed().as_secs() >= seconds {
                    return false;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            true
        }

        fn sleep(&self, seconds: u64) {
            self.time.fetch_add(seconds * 1_000, Ordering::SeqCst);
        }
    }

    const GONE: &str = "UNKNOWN_PROCESS";

    #[tokio::test]
    async fn a_command_goes_on_when_the_connection_is_back_within_the_minute() {
        let fixture = Fixture::new();
        let id = fixture.known().await;
        fixture.minute.cut().await;
        fixture.pass(59).await;
        fixture.minute.connected().await;
        fixture.pass(600).await;
        assert_eq!(fixture.state(&id).await, "running");
    }

    #[tokio::test]
    async fn everything_is_ended_after_the_minute() {
        let fixture = Fixture::new();
        let id = fixture.known().await;
        fixture.minute.cut().await;
        fixture.pass(59).await;
        assert_eq!(fixture.engine.running_processes().await, 1);
        fixture.pass(1).await;
        assert_eq!(fixture.engine.running_processes().await, 0);
        fixture.minute.connected().await;
        assert_eq!(fixture.state(&id).await, GONE);
    }

    /// Every try to connect again that fails says that the connection is lost.
    #[tokio::test]
    async fn a_failed_try_does_not_begin_a_new_minute() {
        let fixture = Fixture::new();
        fixture.known().await;
        for _ in 0..6 {
            fixture.minute.cut().await;
            fixture.pass(9).await;
        }
        assert_eq!(fixture.engine.running_processes().await, 1);
        fixture.pass(6).await;
        assert_eq!(fixture.engine.running_processes().await, 0);
    }

    #[tokio::test]
    async fn each_cut_has_a_minute_of_its_own() {
        let fixture = Fixture::new();
        let id = fixture.known().await;
        for _ in 0..3 {
            fixture.minute.cut().await;
            fixture.pass(50).await;
            fixture.minute.connected().await;
        }
        assert_eq!(fixture.state(&id).await, "running");
    }

    #[tokio::test]
    async fn only_what_was_asked_about_and_still_runs_goes_on() {
        let fixture = Fixture::new();
        let known = fixture.known().await;
        let unknown = fixture.started().await;
        let command = json!({ "command": "exit 3" });
        let over = fixture.call(ToolName::StartCommand, command).await.unwrap();
        let over = over["processId"].as_str().unwrap().to_owned();
        while fixture.state(&over).await != "exit 3" {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        fixture.minute.cut().await;
        fixture.minute.connected().await;
        assert_eq!(fixture.state(&known).await, "running");
        assert_eq!(fixture.state(&unknown).await, GONE);
        assert_eq!(fixture.state(&over).await, GONE);
    }

    #[tokio::test]
    async fn the_end_of_a_command_during_the_minute_is_told_after_it() {
        let fixture = Fixture::new();
        let command = json!({ "command": "sleep 0.3; echo late; exit 4" });
        let id = fixture.call(ToolName::StartCommand, command).await.unwrap();
        let id = id["processId"].as_str().unwrap().to_owned();
        assert_eq!(fixture.state(&id).await, "running");
        fixture.minute.cut().await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        fixture.pass(5).await;
        fixture.minute.connected().await;
        let output = json!({ "processId": id });
        let output = fixture.call(ToolName::GetCommandOutput, output).await;
        let output = output.unwrap();
        assert_eq!(output["chunk"], "late\n");
        assert_eq!(output["exitCode"], 4);
    }

    #[tokio::test]
    async fn time_asleep_is_part_of_the_minute() {
        // The lid is closed while connected. The loop that connects may notice
        // before the look of the second, or after it.
        for looked_first in [true, false] {
            for (asleep, left) in [(20, 1), (600, 0)] {
                let fixture = Fixture::new();
                fixture.known().await;
                fixture.pass(3).await;
                fixture.sleep(asleep);
                if looked_first {
                    fixture.minute.look().await;
                }
                fixture.minute.cut().await;
                let what = format!("{looked_first} {asleep}");
                assert_eq!(fixture.engine.running_processes().await, left, "{what}");
                fixture.pass(39).await;
                assert_eq!(fixture.engine.running_processes().await, left, "{what}");
                fixture.pass(1).await;
                assert_eq!(fixture.engine.running_processes().await, 0, "{what}");
            }
        }
    }

    /// Asleep during the minute, and let in before anybody looked at the clock.
    #[tokio::test]
    async fn being_let_in_too_late_is_too_late() {
        let fixture = Fixture::new();
        let id = fixture.known().await;
        fixture.minute.cut().await;
        fixture.pass(5).await;
        fixture.sleep(MINUTE_MS / 1_000 - 5);
        fixture.minute.connected().await;
        assert_eq!(fixture.state(&id).await, GONE);
    }

    /// A sleep long ago has nothing to do with a cut of now.
    #[tokio::test]
    async fn a_sleep_that_kept_the_connection_does_not_count() {
        let fixture = Fixture::new();
        fixture.known().await;
        fixture.sleep(50);
        fixture.pass(30).await;
        fixture.minute.cut().await;
        fixture.pass(59).await;
        assert_eq!(fixture.engine.running_processes().await, 1);
    }

    #[tokio::test]
    async fn a_project_taken_off_the_machine_ends_its_commands() {
        let fixture = Fixture::new();
        let config = fixture.home.path().join("config.json");
        let without = json!({ "projects": [] }).to_string();
        fixture.known().await;
        fixture.minute.cut().await;
        fixture.pass(2).await;
        assert_eq!(fixture.engine.running_processes().await, 1);
        std::fs::write(&config, &without).unwrap();
        fixture.pass(1).await;
        assert_eq!(fixture.engine.running_processes().await, 0);

        // Also when the connection is back before anybody looked.
        fixture.known().await;
        fixture.minute.cut().await;
        fixture.minute.connected().await;
        assert_eq!(fixture.engine.running_processes().await, 0);
    }

    /// It waits for a person to unlock it, and nobody is there.
    #[tokio::test]
    async fn a_keychain_that_does_not_answer_does_not_hold_up_the_clock() {
        let fixture = Fixture::new();
        fixture.known().await;
        fixture.ring.set(Mode::Waits);
        let _watching = fixture.minute.watch();
        fixture.minute.cut().await;
        while fixture.ring.reads() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!fixture.ended_within(3).await);
        fixture.sleep(60);
        assert!(fixture.ended_within(5).await);
        fixture.ring.set(Mode::Unreadable);
    }

    #[tokio::test]
    async fn only_a_sign_out_ends_the_minute_early() {
        let fixture = Fixture::new();
        fixture.known().await;
        fixture.ring.set(Mode::Unreadable);
        let _watching = fixture.minute.watch();
        fixture.minute.cut().await;
        assert!(!fixture.ended_within(3).await);
        // Somebody who said no is not asked again right away.
        assert_eq!(fixture.ring.reads(), 1);
        fixture.ring.set(Mode::Empty);
        assert!(fixture.ended_within(15).await);
    }

    #[test]
    fn the_clock_goes_on() {
        let before = super::now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let passed = super::now() - before;
        assert!((15..10_000).contains(&passed), "{passed}");
    }
}
