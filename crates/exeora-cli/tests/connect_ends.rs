//! What `connect` leaves behind when it ends: nothing, however it ends. The
//! real program against a stand-in gateway, with commands that write to a file
//! for as long as they live.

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
    socket: WebSocketStream<TcpStream>,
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
        let socket = tokio::time::timeout(PATIENCE, relay(&listener))
            .await
            .expect("connect dials the relay");
        let mut machine = Self {
            home,
            connect,
            socket,
        };
        machine.until("hello").await;
        machine.send(json!({ "type": "hello.ack" })).await;
        machine
    }

    fn project(&self) -> PathBuf {
        self.home.path().join("project")
    }

    async fn send(&mut self, frame: Value) {
        let frame = Message::Text(frame.to_string().into());
        self.socket.send(frame).await.unwrap();
    }

    async fn until(&mut self, kind: &str) -> Value {
        loop {
            let message = tokio::time::timeout(PATIENCE, self.socket.next())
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
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        self.send(json!({
            "type": "tool.call", "requestId": tool, "projectId": "prj_1", "tool": tool,
            "arguments": { "command": format!("{runner}{script}") },
            "policy": { "mode": "allow_all" },
            "expiresAt": now.as_millis() as u64 + 60_000,
        }))
        .await;
    }

    /// Starts one of each kind of command and waits until all of them live.
    async fn run_commands(&mut self) {
        self.call("start_command", "both").await;
        let started = self.until("tool.result").await;
        assert_eq!(started["result"]["ok"], true, "{started}");
        self.call("run_command", "one").await;
        let since = Instant::now();
        while COMMANDS.iter().any(|name| beats(&self.project(), name) < 2) {
            assert!(since.elapsed() < PATIENCE, "the commands start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Which commands still write.
    async fn alive(&self) -> Vec<&'static str> {
        let count = || COMMANDS.map(|name| beats(&self.project(), name));
        let before = count();
        tokio::time::sleep(BEAT).await;
        let after = count();
        (0..COMMANDS.len())
            .filter(|index| after[*index] > before[*index])
            .map(|index| COMMANDS[index])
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

/// Answers what `connect` asks before it dials, and then takes the dial.
async fn relay(listener: &TcpListener) -> WebSocketStream<TcpStream> {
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
            return accept_async(stream).await.unwrap();
        }
        let answer = match path.as_str() {
            "/oauth/cli-client" => json!({
                "clientId": "cli", "scopes": ["executor:connect"],
                "authorizationEndpoint": format!("{origin}/oauth/authorize"),
                "tokenEndpoint": format!("{origin}/oauth/token"),
            }),
            "/oauth/token" => json!({ "access_token": "test", "expires_in": 3600 }),
            "/api/devices" => json!([{
                "id": "dev_1", "name": "test", "platform": "linux", "online": false,
                "lastSeenAt": 1, "revokedAt": null, "cliVersion": "0.0.0",
            }]),
            _ => Value::Null,
        };
        respond(&mut stream, &answer.to_string()).await;
    }
}

async fn respond(stream: &mut TcpStream, body: &str) {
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
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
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
