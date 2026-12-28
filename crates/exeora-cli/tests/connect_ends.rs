//! What `connect` leaves behind when it ends: nothing, however it ends. And
//! what goes on while its connection is lost. The
//! real program against a stand-in gateway, with commands that write to a file
//! for as long as they live.

#[cfg(target_os = "linux")]
mod keychain;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

const PATIENCE: Duration = Duration::from_secs(60);
/// A command writes at least once in this time.
const BEAT: Duration = Duration::from_secs(if cfg!(windows) { 4 } else { 2 });

/// A background command, one that this one started, and a foreground command.
const COMMANDS: [&str; 3] = ["background", "child", "foreground"];
/// The ones of `COMMANDS` that run in the background.
#[cfg(unix)]
const BACKGROUND: [&str; 2] = ["background", "child"];
/// Every name that a test gives to a command.
const NAMES: [&str; 5] = ["background", "child", "foreground", "unknown", "terminal"];

/// Outside Linux the sign-in of a test cannot be kept apart from the real one:
/// the keychain of the system is asked first. So only where nobody is signed in.
fn may_sign_in() -> bool {
    cfg!(target_os = "linux") || std::env::var_os("CI").is_some()
}

/// Held while something is started, and while something is opened that what is
/// started must not get.
static STARTING: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Machine {
    home: tempfile::TempDir,
    connect: Child,
    listener: TcpListener,
    /// How long an access token is good for, in seconds. With 0 there is none.
    token_for: u64,
    /// None while the connection is cut.
    socket: Option<WebSocketStream<TcpStream>>,
}

impl Drop for Machine {
    fn drop(&mut self) {
        // The commands end by themselves without this file.
        let _ = fs::remove_file(self.project().join("go-on"));
        let _ = self.connect.kill();
        let _ = self.connect.wait();
    }
}

impl Machine {
    async fn start(prepare: impl FnOnce(&mut Command)) -> Self {
        Self::start_as(&["--json", "connect"], prepare).await
    }

    async fn start_as(arguments: &[&str], prepare: impl FnOnce(&mut Command)) -> Self {
        Self::start_with(arguments, 3600, prepare).await
    }

    async fn start_with(
        arguments: &[&str],
        token_for: u64,
        prepare: impl FnOnce(&mut Command),
    ) -> Self {
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = format!("http://{}", listener.local_addr().unwrap());
        let project = home.path().join("project");
        write_project(&project);
        let config = json!({
            "gatewayUrl": gateway, "deviceId": "dev_1", "deviceName": "test",
            "projects": [{ "id": "prj_1", "slug": "one", "name": "One", "root": project }],
            "workspaces": [], "projectsRoot": home.path(),
            "star": { "runs": 99, "askAt": 3, "asked": 9, "done": true },
        });
        let credentials = json!({ "refreshToken": "test", "issuer": gateway });
        fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        let credential_path = home.path().join("credentials.json");
        fs::write(&credential_path, credentials.to_string()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&credential_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut command = Command::new(assert_cmd::cargo::cargo_bin("exeora"));
        command
            .args(arguments)
            .env("HOME", home.path())
            .env("EXEORA_CONFIG_PATH", home.path().join("config.json"))
            .env("EXEORA_CREDENTIAL_PATH", &credential_path)
            .env("EXEORA_GATEWAY_URL", &gateway)
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nowhere")
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nowhere")
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .env_remove("EXEORA_MACHINE_TOKEN_FILE")
            .env_remove("EXEORA_CLOUD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        prepare(&mut command);
        let connect = {
            let _alone = STARTING.lock().unwrap();
            command.spawn().unwrap()
        };
        let mut machine = Self {
            home,
            connect,
            listener,
            token_for,
            socket: None,
        };
        machine.let_in().await;
        machine
    }

    /// Waits until `connect` dials the relay.
    async fn dialled(&self) -> TcpStream {
        tokio::time::timeout(PATIENCE, dial(&self.listener, self.token_for))
            .await
            .expect("connect dials the relay")
    }

    async fn let_in(&mut self) {
        let stream = self.dialled().await;
        self.socket = Some(accept_async(stream).await.unwrap());
        self.until("hello").await;
        self.send(json!({ "type": "hello.ack" })).await;
    }

    fn project(&self) -> PathBuf {
        self.home.path().join("project")
    }

    async fn send(&mut self, frame: Value) {
        let frame = Message::Text(frame.to_string().into());
        let socket = self.socket.as_mut().expect("connected");
        socket.send(frame).await.unwrap();
    }

    async fn until(&mut self, kind: &str) -> Value {
        loop {
            let socket = self.socket.as_mut().expect("connected");
            let message = tokio::time::timeout(PATIENCE, socket.next())
                .await
                .expect("a frame in time")
                .expect("the socket is open")
                .unwrap();
            if let Message::Text(text) = message {
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["type"] == kind {
                    return frame;
                }
            }
        }
    }

    async fn call(&mut self, tool: &str, script: &str) {
        let runner = if cfg!(windows) { "" } else { "sh ./" };
        let script = match script.split_once('.') {
            Some(_) => script.to_owned(),
            None => format!("{script}.{}", if cfg!(windows) { "bat" } else { "sh" }),
        };
        let command = json!({ "command": format!("{runner}{script}") });
        self.ask(tool, command).await;
    }

    async fn ask(&mut self, tool: &str, arguments: Value) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        self.send(json!({
            "type": "tool.call", "requestId": tool, "projectId": "prj_1", "tool": tool,
            "arguments": arguments,
            "policy": { "mode": "allow_all" },
            "expiresAt": now.as_millis() as u64 + 60_000,
        }))
        .await;
    }

    /// Starts one of each kind of command and waits until all of them live.
    /// Answers with the handle of the one in the background.
    async fn run_commands(&mut self) -> String {
        self.call("start_command", "both").await;
        let started = self.until("tool.result").await;
        assert_eq!(started["result"]["ok"], true, "{started}");
        let handle = started["result"]["value"]["processId"].as_str().unwrap();
        self.call("run_command", "one").await;
        let since = Instant::now();
        while COMMANDS.iter().any(|name| beats(&self.project(), name) < 2) {
            assert!(since.elapsed() < PATIENCE, "the commands start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        handle.to_owned()
    }

    /// Which commands still write.
    async fn alive(&self) -> Vec<&'static str> {
        let count = || NAMES.map(|name| beats(&self.project(), name));
        let before = count();
        tokio::time::sleep(BEAT).await;
        let after = count();
        (0..NAMES.len())
            .filter(|index| after[*index] > before[*index])
            .map(|index| NAMES[index])
            .collect()
    }

    /// Waits for the end of `connect` and for all that holds its errors, and
    /// answers with those. The guard is the last one to hold them.
    async fn ended(&mut self) -> String {
        let mut errors = self.connect.stderr.take().unwrap();
        let read = tokio::task::spawn_blocking(move || {
            let mut text = String::new();
            errors.read_to_string(&mut text).map(|_| text)
        });
        let text = tokio::time::timeout(PATIENCE, read)
            .await
            .expect("nothing holds the errors of connect any more")
            .unwrap()
            .unwrap();
        self.connect.wait().unwrap();
        text
    }

    #[cfg(unix)]
    fn signal(&self, signal: i32) {
        assert_eq!(unsafe { libc::kill(self.connect.id() as i32, signal) }, 0);
    }
}

fn beats(project: &Path, name: &str) -> u64 {
    fs::metadata(project.join(name)).map_or(0, |file| file.len())
}

/// Scripts that write to a file until they are ended or the test is over.
fn write_project(project: &Path) {
    fs::create_dir(project).unwrap();
    fs::write(project.join("go-on"), "").unwrap();
    let scripts = if cfg!(windows) {
        [
            (
                "beat.bat",
                "@echo off\r\n:again\r\nif not exist go-on exit /b\r\necho x>>%1\r\nping -n 2 127.0.0.1 >nul\r\ngoto again\r\n",
            ),
            (
                "both.bat",
                "@echo off\r\nstart /b cmd /c beat.bat child\r\ncall beat.bat background\r\n",
            ),
            ("one.bat", "@echo off\r\ncall beat.bat foreground\r\n"),
            ("left.bat", "@echo off\r\n"),
        ]
    } else {
        [
            (
                "beat.sh",
                "while [ -e go-on ]; do echo x >> $1; sleep 0.1; done\n",
            ),
            ("both.sh", "sh ./beat.sh child &\nsh ./beat.sh background\n"),
            ("one.sh", "sh ./beat.sh foreground\n"),
            ("left.sh", "sh ./beat.sh $1 >/dev/null 2>&1 &\necho ok\n"),
        ]
    };
    for (name, text) in scripts {
        fs::write(project.join(name), text).unwrap();
    }
}

/// Answers what `connect` asks before it dials the relay, and then hands over
/// the dial, which nobody has answered yet.
async fn dial(listener: &TcpListener, token_for: u64) -> TcpStream {
    let origin = format!("http://{}", listener.local_addr().unwrap());
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = [0; 4096];
        let path = loop {
            let read = stream.peek(&mut head).await.unwrap();
            let text = String::from_utf8_lossy(&head[..read]).into_owned();
            if read == 0 || text.contains("\r\n\r\n") {
                break text.split(' ').nth(1).unwrap_or_default().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        };
        if path.starts_with("/api/relay/") {
            return stream;
        }
        if path == "/oauth/token" && token_for == 0 {
            respond(&mut stream, "400 Bad Request", "{}").await;
            continue;
        }
        let answer = match path.as_str() {
            "/oauth/cli-client" => json!({
                "clientId": "cli", "scopes": ["executor:connect"],
                "authorizationEndpoint": format!("{origin}/oauth/authorize"),
                "tokenEndpoint": format!("{origin}/oauth/token"),
            }),
            "/oauth/token" => json!({ "access_token": "test", "expires_in": token_for }),
            "/api/devices" => json!([{
                "id": "dev_1", "name": "test", "platform": "linux", "online": false,
                "lastSeenAt": 1, "revokedAt": null, "cliVersion": "0.0.0",
            }]),
            _ => Value::Null,
        };
        respond(&mut stream, "200 OK", &answer.to_string()).await;
    }
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let mut request = Vec::new();
    loop {
        let text = String::from_utf8_lossy(&request).to_lowercase();
        if let Some((head, sent)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |length| length.trim().parse().unwrap());
            if sent.len() >= length {
                break;
            }
        }
        if stream.read_buf(&mut request).await.unwrap() == 0 {
            break;
        }
    }
    let answer = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(answer.as_bytes()).await.unwrap();
    let _ = stream.shutdown().await;
}

#[tokio::test]
async fn nothing_goes_on_after_connect_is_killed() {
    if !may_sign_in() {
        return;
    }
    let mut machine = Machine::start(|_| {}).await;
    machine.run_commands().await;
    assert_eq!(machine.alive().await, COMMANDS);

    machine.connect.kill().unwrap();

    let errors = machine.ended().await;
    assert_eq!(machine.alive().await, [""; 0], "{errors}");
    if cfg!(unix) {
        assert!(errors.contains("of its commands: 2."), "{errors}");
    }
}

#[cfg(unix)]
mod signals {
    use super::*;

    #[tokio::test]
    async fn nothing_goes_on_after_a_request_to_stop_and_the_guard_says_nothing() {
        if !may_sign_in() {
            return;
        }
        let all = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];
        let stops = all.repeat(4).into_iter().map(|signal| async move {
            let mut machine = Machine::start(|_| {}).await;
            machine.run_commands().await;
            machine.signal(signal);
            let errors = machine.ended().await;
            assert_eq!(machine.alive().await, [""; 0], "{signal}: {errors}");
            assert!(!errors.contains("exeora: "), "{signal}: {errors}");
            assert!(machine.connect.wait().unwrap().success(), "{signal}");
        });
        futures_util::future::join_all(stops).await;
    }

    /// `server & echo ok`: the command is over and what it started is not.
    #[tokio::test]
    async fn nothing_goes_on_that_a_command_left_running() {
        if !may_sign_in() {
            return;
        }
        let stops = [libc::SIGTERM, libc::SIGKILL].map(|signal| async move {
            let mut machine = Machine::start(|_| {}).await;
            machine.call("run_command", "left.sh foreground").await;
            let result = machine.until("tool.result").await;
            assert_eq!(result["result"]["value"]["exitCode"], 0, "{result}");
            machine.call("start_command", "left.sh child").await;
            machine.until("tool.result").await;
            // It goes on for as long as `connect` does, as before.
            tokio::time::sleep(Duration::from_secs(3)).await;
            assert_eq!(machine.alive().await, ["child", "foreground"]);

            machine.signal(signal);

            let errors = machine.ended().await;
            assert_eq!(machine.alive().await, [""; 0], "{signal}: {errors}");
            assert!(errors.contains("of its commands: 2."), "{signal}: {errors}");
        });
        futures_util::future::join_all(stops).await;
    }

    #[tokio::test]
    async fn nothing_goes_on_that_started_at_the_moment_of_the_kill() {
        if !may_sign_in() {
            return;
        }
        let kills = [0, 1, 2, 4, 6, 8, 12, 20].map(|wait| async move {
            let mut machine = Machine::start(|_| {}).await;
            machine.call("run_command", "one").await;
            machine.call("start_command", "both").await;
            tokio::time::sleep(Duration::from_millis(wait)).await;
            machine.signal(libc::SIGKILL);
            let errors = machine.ended().await;
            assert_eq!(machine.alive().await, [""; 0], "{wait} ms: {errors}");
        });
        futures_util::future::join_all(kills).await;
    }

    /// A service manager asks everything of the service to stop at once.
    #[tokio::test]
    async fn the_guard_waits_for_connect_when_both_are_asked_to_stop() {
        if !may_sign_in() {
            return;
        }
        let mut machine = Machine::start(|_| {}).await;
        machine.run_commands().await;
        let guard = guard_of(&machine);
        assert_eq!(unsafe { libc::kill(guard, libc::SIGTERM) }, 0);
        assert_eq!(unsafe { libc::kill(guard, libc::SIGHUP) }, 0);

        machine.connect.kill().unwrap();

        let errors = machine.ended().await;
        assert_eq!(machine.alive().await, [""; 0], "{errors}");
    }

    #[tokio::test]
    async fn connect_goes_on_when_its_guard_is_gone_or_stands_still() {
        if !may_sign_in() {
            return;
        }
        let guards = [libc::SIGKILL, libc::SIGSTOP].map(|signal| async move {
            let mut machine = Machine::start(|command| {
                command.stdout(Stdio::piped());
            })
            .await;
            let guard = guard_of(&machine);
            assert_eq!(unsafe { libc::kill(guard, signal) }, 0);
            machine.run_commands().await;
            assert_eq!(machine.alive().await, COMMANDS);
            tokio::time::sleep(Duration::from_secs(1)).await;
            machine.signal(libc::SIGTERM);
            machine.connect.wait().unwrap();
            assert_eq!(machine.alive().await, [""; 0]);
            if signal == libc::SIGSTOP {
                assert_eq!(unsafe { libc::kill(guard, libc::SIGCONT) }, 0);
            }
            let errors = machine.ended().await;
            assert!(!errors.contains("exeora: "), "{errors}");
            let mut said = String::new();
            let mut output = machine.connect.stdout.take().unwrap();
            output.read_to_string(&mut said).unwrap();
            let gone = said.matches("has ended. Until connect is started").count();
            assert_eq!(gone, usize::from(signal == libc::SIGKILL), "{said}");
        });
        futures_util::future::join_all(guards).await;
    }

    #[tokio::test]
    async fn a_closed_terminal_does_not_stop_a_connect_under_nohup() {
        use std::os::unix::process::CommandExt;
        if !may_sign_in() {
            return;
        }
        let mut machine = Machine::start(|command| unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            });
        })
        .await;
        machine.run_commands().await;
        machine.signal(libc::SIGHUP);
        assert_eq!(machine.alive().await, COMMANDS);
        assert!(machine.connect.try_wait().unwrap().is_none());
    }

    /// Opens a terminal and has a program run in front of it, as in a window.
    /// The window is closed when what this returns is dropped.
    fn in_a_window(command: &mut Command) -> std::os::fd::OwnedFd {
        use std::os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::process::CommandExt,
        };
        let _alone = STARTING.lock().unwrap();
        let (mut window, mut terminal) = (-1, -1);
        unsafe {
            let opened = libc::openpty(
                &mut window,
                &mut terminal,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            assert_eq!(opened, 0);
            libc::fcntl(window, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(terminal, libc::F_SETFD, libc::FD_CLOEXEC);
            let (window, terminal) = (OwnedFd::from_raw_fd(window), OwnedFd::from_raw_fd(terminal));
            let input = terminal.try_clone().unwrap();
            assert!(input.as_raw_fd() > 2);
            command.stdin(input).stdout(terminal).pre_exec(|| {
                libc::setsid();
                match libc::ioctl(0, libc::TIOCSCTTY as _, 0) {
                    -1 => Err(std::io::Error::last_os_error()),
                    _ => Ok(()),
                }
            });
            window
        }
    }

    #[tokio::test]
    async fn a_closed_window_ends_connect_in_order() {
        if !may_sign_in() {
            return;
        }
        let closed = [0; 6].map(|_| async move {
            let mut window = None;
            let mut machine = Machine::start_as(&["connect"], |command| {
                window = Some(in_a_window(command));
            })
            .await;
            machine.run_commands().await;
            drop(window);
            let errors = machine.ended().await;
            assert!(!errors.contains("panicked"), "{errors}");
            assert!(!errors.contains("exeora: "), "{errors}");
            assert!(machine.connect.wait().unwrap().success(), "{errors}");
            assert_eq!(machine.alive().await, [""; 0], "{errors}");
        });
        futures_util::future::join_all(closed).await;
    }

    /// Kept from hearing that its window is closed, with `trap '' HUP` before
    /// it, `connect` goes on. It prints a line for each call.
    #[tokio::test]
    async fn a_connect_that_outlives_its_window_goes_on_without_it() {
        use std::os::unix::process::CommandExt;
        if !may_sign_in() {
            return;
        }
        let mut window = None;
        let mut machine = Machine::start_as(&["connect"], |command| unsafe {
            window = Some(in_a_window(command));
            command.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            });
        })
        .await;
        drop(window);
        tokio::time::sleep(Duration::from_millis(300)).await;
        machine.run_commands().await;
        assert_eq!(machine.alive().await, COMMANDS);
        machine.signal(libc::SIGTERM);
        let errors = machine.ended().await;
        assert!(!errors.contains("panicked"), "{errors}");
        assert!(machine.connect.wait().unwrap().success(), "{errors}");
        assert_eq!(machine.alive().await, [""; 0], "{errors}");
    }

    /// The child of `connect` that leads a session of its own.
    fn guard_of(machine: &Machine) -> i32 {
        let connect = machine.connect.id().to_string();
        let children = Command::new("pgrep").args(["-P", &connect]).output();
        String::from_utf8(children.unwrap().stdout)
            .unwrap()
            .lines()
            .map(|id| id.parse().unwrap())
            .find(|id| unsafe { libc::getsid(*id) } == *id)
            .expect("connect has a guard")
    }
}

#[cfg(unix)]
mod cuts {
    use super::*;

    impl Machine {
        /// Loses the connection, with a goodbye or without one.
        async fn cut(&mut self, goodbye: bool) {
            let mut socket = self.socket.take().expect("connected");
            if goodbye {
                socket.close(None).await.unwrap();
            }
        }

        /// Runs the commands, and asks about the one in the background once.
        async fn run_known_commands(&mut self) -> String {
            let handle = self.run_commands().await;
            assert_eq!(self.output(&handle).await["result"]["ok"], true);
            handle
        }

        /// Opens a terminal, types a command in it and waits until it runs.
        async fn type_in_a_terminal(&mut self, keys: &str) {
            use base64::{Engine, engine::general_purpose::STANDARD};
            let session = json!({ "projectId": "prj_1", "sessionId": "term" });
            let mut open = session.clone();
            open["type"] = json!("terminal.open");
            open["cols"] = json!(80);
            open["rows"] = json!(24);
            self.send(open).await;
            let mut input = session;
            input["type"] = json!("terminal.input");
            input["data"] = json!(STANDARD.encode(keys));
            self.send(input).await;
            let since = Instant::now();
            while beats(&self.project(), "terminal") < 2 {
                assert!(since.elapsed() < PATIENCE, "the terminal runs it");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        async fn output(&mut self, handle: &str) -> Value {
            self.ask("get_command_output", json!({ "processId": handle }))
                .await;
            self.until("tool.result").await
        }

        /// Waits until nothing runs any more, for as long as that may take
        /// when it does not wait for the 60 seconds.
        async fn all_ended_at_once(&self, what: &str) {
            let since = Instant::now();
            while !self.alive().await.is_empty() {
                assert!(since.elapsed() < Duration::from_secs(20), "{what}");
            }
        }
    }

    #[tokio::test]
    async fn a_background_command_goes_on_through_a_cut_and_nothing_else_does() {
        if !may_sign_in() {
            return;
        }
        let cuts = [true, false].map(|goodbye| async move {
            // Without anybody's settings, and without a question about them.
            let mut machine = Machine::start(|command| {
                command.env("SHELL", "/bin/sh");
            })
            .await;
            // Nobody asks about this one.
            machine.call("start_command", "beat.sh unknown").await;
            let unknown = machine.until("tool.result").await;
            let unknown = unknown["result"]["value"]["processId"].as_str().unwrap();
            let handle = machine.run_known_commands().await;
            machine.type_in_a_terminal("sh ./beat.sh terminal\n").await;
            assert_eq!(machine.alive().await, NAMES);

            machine.cut(goodbye).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(machine.alive().await, BACKGROUND, "{goodbye}");

            machine.let_in().await;
            assert_eq!(machine.alive().await, BACKGROUND, "{goodbye}");
            let output = machine.output(&handle).await;
            assert_eq!(output["result"]["value"]["running"], true, "{output}");
            let output = machine.output(unknown).await;
            assert_eq!(output["result"]["error"]["code"], "UNKNOWN_PROCESS");

            machine
                .ask("kill_command", json!({ "processId": handle }))
                .await;
            let killed = machine.until("tool.result").await;
            assert_eq!(killed["result"]["value"]["killed"], true, "{killed}");
            assert_eq!(machine.alive().await, [""; 0]);
        });
        futures_util::future::join_all(cuts).await;
    }

    #[tokio::test]
    async fn a_machine_that_is_refused_ends_everything() {
        if !may_sign_in() {
            return;
        }
        let refusals =
            ["401 Unauthorized", "403 Forbidden", "404 Not Found"].map(|status| async move {
                let mut machine = Machine::start(|_| {}).await;
                machine.run_known_commands().await;
                machine.cut(true).await;
                let mut stream = machine.dialled().await;
                respond(&mut stream, status, "{\"error\":\"revoked\"}").await;
                let errors = machine.ended().await;
                assert_eq!(machine.alive().await, [""; 0], "{status}");
                // It did so itself, and did not leave it to the guard.
                assert!(!errors.contains("exeora: "), "{errors}");
            });
        futures_util::future::join_all(refusals).await;
    }

    /// The other one is let in, and this one is told to go.
    #[tokio::test]
    async fn a_second_connect_ends_what_the_first_one_runs() {
        if !may_sign_in() {
            return;
        }
        let mut machine = Machine::start(|_| {}).await;
        machine.run_known_commands().await;
        let reason = "This device connected through a newer Exeora CLI session.";
        machine
            .send(json!({ "type": "shutdown", "reason": reason }))
            .await;
        let errors = machine.ended().await;
        assert!(errors.contains(reason), "{errors}");
        assert_eq!(machine.alive().await, [""; 0]);
    }

    /// While a dial hangs that nobody answers.
    #[tokio::test]
    async fn signing_out_ends_everything_at_once() {
        if !may_sign_in() {
            return;
        }
        let ways = ["out", "in as somebody else", "project removed"].map(|way| async move {
            let mut machine = Machine::start(|_| {}).await;
            machine.run_known_commands().await;
            machine.cut(true).await;
            assert_eq!(machine.alive().await, BACKGROUND);

            let credentials = machine.home.path().join("credentials.json");
            let config = machine.home.path().join("config.json");
            match way {
                "out" => fs::remove_file(credentials).unwrap(),
                "project removed" => {
                    let text = fs::read_to_string(&config).unwrap();
                    let mut value: Value = serde_json::from_str(&text).unwrap();
                    value["projects"] = json!([]);
                    fs::write(&config, value.to_string()).unwrap();
                }
                _ => {
                    let text = fs::read_to_string(&credentials).unwrap();
                    let other = text.replace("\"test\"", "\"another\"");
                    assert_ne!(text, other);
                    fs::write(&credentials, other).unwrap();
                }
            }
            machine.all_ended_at_once(way).await;
            assert!(machine.connect.try_wait().unwrap().is_none(), "{way}");
        });
        futures_util::future::join_all(ways).await;
    }

    /// A token is in memory, but it is no longer the one of this machine.
    #[tokio::test]
    async fn nobody_comes_back_with_the_sign_in_of_before() {
        if !may_sign_in() {
            return;
        }
        let mut machine = Machine::start(|_| {}).await;
        machine.cut(true).await;
        let pending = machine.dialled().await;
        fs::remove_file(machine.home.path().join("credentials.json")).unwrap();
        drop(pending);
        let again = tokio::time::timeout(
            Duration::from_secs(8),
            dial(&machine.listener, machine.token_for),
        );
        assert!(again.await.is_err(), "it dialled the relay again");
        assert!(machine.connect.try_wait().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_refused_token_ends_everything_at_once() {
        if !may_sign_in() {
            return;
        }
        let mut machine = Machine::start_with(&["--json", "connect"], 1, |_| {}).await;
        machine.run_known_commands().await;
        machine.token_for = 0;
        machine.cut(true).await;
        tokio::select! {
            _ = dial(&machine.listener, 0) => panic!("it dialled the relay without a token"),
            () = machine.all_ended_at_once("refused") => {}
        }
    }

    /// It asks a person to unlock it, and nobody is there. Every dial needs a
    /// new token here, and so the saved sign-in.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_keychain_that_does_not_answer_keeps_nobody_away() {
        let folder = tempfile::tempdir().unwrap();
        let bus = folder.path().join("bus");
        let address = format!("unix:path={}", bus.display());
        let prepare = |command: &mut Command| {
            command.env("DBUS_SESSION_BUS_ADDRESS", &address);
        };
        let keychain = keychain::Keychain::listen(&bus);
        let mut machine = Machine::start_with(&["--json", "connect"], 1, prepare).await;
        let handle = machine.run_known_commands().await;
        let asked = keychain.asked();
        assert!(asked > 0, "the keychain is in use");
        keychain.wait_for_a_person();
        machine.cut(false).await;
        machine.let_in().await;
        let output = machine.output(&handle).await;
        assert_eq!(output["result"]["value"]["running"], true, "{output}");

        machine.cut(true).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(machine.alive().await, BACKGROUND);
        let since = Instant::now();
        machine.signal(libc::SIGINT);
        machine.ended().await;
        assert!(since.elapsed() < Duration::from_secs(10));
        assert_eq!(machine.alive().await, [""; 0]);
        // The person was asked, and only once.
        assert_eq!(keychain.asked(), asked + 1);
    }

    /// With a request that nobody answers, to the relay or for a new token.
    #[tokio::test]
    async fn stopping_connect_during_a_cut_ends_everything_at_once() {
        if !may_sign_in() {
            return;
        }
        let stops = [
            (libc::SIGTERM, 3600),
            (libc::SIGTERM, 1),
            (libc::SIGKILL, 3600),
        ]
        .map(|(signal, token_for)| async move {
            let what = format!("{signal} {token_for}");
            let mut machine = Machine::start_with(&["--json", "connect"], token_for, |_| {}).await;
            machine.run_known_commands().await;
            machine.cut(true).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_eq!(machine.alive().await, BACKGROUND, "{what}");
            let since = Instant::now();
            machine.signal(signal);
            machine.ended().await;
            assert!(since.elapsed() < Duration::from_secs(10), "{what}");
            assert_eq!(machine.alive().await, [""; 0], "{what}");
        });
        futures_util::future::join_all(stops).await;
    }
}
