//! Servers that go away while `connect` runs, and what the calls after that
//! find. Every start and every call a server saw is counted by the server.

use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::{StatusCode, header::CONTENT_TYPE},
    response::Response,
};
use futures_util::future::join_all;
use serde_json::json;
use std::{
    net::{SocketAddr, TcpListener},
    sync::atomic::{AtomicUsize, Ordering},
};
use tempfile::{TempDir, tempdir};

/// `$1` is where it writes what happened. `die` does its work and ends
/// without an answer, `bye` answers and ends. While there is a file `broken`
/// beside the log it does not come up.
const SERVER: &str = r#"
echo start >> "$1"
echo $$ > "$1.pid"
if [ -e "$1.broken" ]; then exit 1; fi
answer() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      answer '{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}' ;;
    *'"method":"tools/list"'*)
      answer '{"tools":[{"name":"echo","inputSchema":{"type":"object"}},{"name":"die","inputSchema":{"type":"object"}},{"name":"bye","inputSchema":{"type":"object"}}]}' ;;
    *'"method":"tools/call"'*)
      case "$line" in *'"name":"die"'*) echo work >> "$1"; exit 1 ;; esac
      echo call >> "$1"
      answer '{"content":[{"type":"text","text":"ok"}]}'
      case "$line" in *'"name":"bye"'*) exit 0 ;; esac ;;
    *'"method":"notifications/'*) ;;
    *) printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id" ;;
  esac
done
"#;

/// What a test shares with the HTTP server.
#[derive(Clone, Default)]
struct Http {
    /// Held while the server is to answer nothing.
    busy: Arc<tokio::sync::Mutex<()>>,
    /// What it says to a `ping` instead of answering it, if anything.
    odd_ping: Arc<SyncMutex<Option<Value>>>,
    /// Where it sends whoever asks for `/moved`.
    redirect: Option<(u16, String)>,
    /// How many requests came for anything else than `/moved`, from a client
    /// whose `X-Key` begins like this. Others may come too: a client of a
    /// server that is gone says goodbye to its port, whoever has it by then.
    reached: Arc<AtomicUsize>,
    counts: String,
    /// Whether it refuses a session by repeating what it was sent.
    repeats: bool,
    /// The sessions it knows.
    sessions: Arc<SyncMutex<Vec<String>>>,
    /// The methods it was asked, in order.
    asked: Arc<SyncMutex<Vec<String>>>,
}

impl Http {
    /// What a new server in place of this one knows. The port is never let go
    /// of for that: a process that another test starts at that moment holds a
    /// copy of the listener for a while, and then nobody can listen there.
    fn restart(&self) {
        self.sessions.lock().unwrap().clear();
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().unwrap())
    }
}

struct Fixture {
    directory: TempDir,
    http: Http,
    manager: Arc<McpManager>,
}

impl Fixture {
    async fn new(config: impl FnOnce(&Path) -> McpServerConfig) -> Self {
        let directory = tempdir().unwrap();
        let user = McpUserConfig {
            mcp_servers: BTreeMap::from([("fixture".to_owned(), config(directory.path()))]),
            trust_project_servers: false,
        };
        let project = ProjectEntry::directory(
            "prj_a".to_owned(),
            "a".to_owned(),
            "A".to_owned(),
            directory.path().to_path_buf(),
        );
        let manager = Arc::new(McpManager::new(&user, &[project]));
        assert_eq!(manager.discover().await, Vec::<String>::new());
        Self {
            directory,
            http: Http::default(),
            manager,
        }
    }

    /// One that uses an HTTP server, and has called it.
    async fn of(url: &str, headers: BTreeMap<String, String>, http: Http) -> Self {
        let mut fixture = Self::new(|_| McpServerConfig {
            url: Some(url.to_owned()),
            headers,
            ..Default::default()
        })
        .await;
        fixture.http = http;
        fixture.call("echo").await.unwrap();
        fixture.http.asked();
        fixture
    }

    async fn stdio() -> Self {
        Self::stdio_with(BTreeMap::new()).await
    }

    async fn stdio_with(headers: BTreeMap<String, String>) -> Self {
        Self::new(|directory| {
            let script = directory.join("server.sh");
            fs::write(&script, SERVER).unwrap();
            let log = directory.join("log");
            McpServerConfig {
                command: Some("sh".to_owned()),
                args: [&*script.to_string_lossy(), &log.to_string_lossy()]
                    .map(str::to_owned)
                    .to_vec(),
                headers,
                ..Default::default()
            }
        })
        .await
    }

    async fn call(&self, tool: &str) -> Result<Value> {
        let root = self.directory.path();
        self.manager
            .call("prj_a", root, "fixture", tool, json!({}))
            .await
    }

    fn count(&self, what: &str) -> usize {
        fs::read_to_string(self.directory.path().join("log"))
            .unwrap()
            .lines()
            .filter(|line| *line == what)
            .count()
    }

    /// Waits until this side has seen that the server ended.
    async fn ended(&self) {
        while self.manager.sessions.live() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

#[tokio::test]
async fn a_server_that_died_is_started_by_the_next_call_and_the_lost_call_is_not_repeated() {
    let fixture = Fixture::stdio().await;
    fixture.call("echo").await.unwrap();
    assert_eq!(fixture.count("start"), 1);

    let error = format!("{:#}", fixture.call("die").await.unwrap_err());
    assert!(error.contains("`fixture/die` failed"), "{error}");
    assert!(error.contains("may already have done its work"), "{error}");
    fixture.ended().await;
    // It did its work once, and nothing started until somebody asked.
    assert_eq!((fixture.count("work"), fixture.count("start")), (1, 1));

    fixture.call("echo").await.unwrap();
    fixture.call("echo").await.unwrap();
    assert_eq!((fixture.count("work"), fixture.count("start")), (1, 2));
    assert_eq!(fixture.count("call"), 3);
    fixture.manager.shutdown().await;
}

#[tokio::test]
async fn calls_that_find_a_dead_server_together_start_it_once() {
    let fixture = Fixture::stdio().await;
    fixture.call("die").await.unwrap_err();
    fixture.ended().await;
    let calls = join_all((0..8).map(|_| fixture.call("echo"))).await;
    assert!(calls.iter().all(Result::is_ok), "{calls:?}");
    assert_eq!((fixture.count("start"), fixture.count("call")), (2, 8));
    fixture.manager.shutdown().await;
}

/// A new process knows nothing of what callers did with the old one. The first
/// of them hears it before anything is done, also when many come together.
#[tokio::test]
async fn a_server_that_ended_between_two_calls_is_not_replaced_in_silence() {
    let fixture = Fixture::stdio().await;
    fixture.call("bye").await.unwrap();
    fixture.ended().await;
    let calls = join_all((0..8).map(|_| fixture.call("echo"))).await;
    let (made, told): (Vec<_>, Vec<_>) = calls.into_iter().partition(Result::is_ok);
    assert_eq!((made.len(), told.len()), (7, 1));
    let error = format!("{:#}", told[0].as_ref().unwrap_err());
    assert!(error.contains("what it kept in memory is gone"), "{error}");
    assert!(error.contains("This call was not made"), "{error}");
    assert_eq!((fixture.count("start"), fixture.count("call")), (2, 8));
    fixture.manager.shutdown().await;
}

/// One that ended before anybody called it kept nothing for anybody.
#[tokio::test]
async fn a_server_that_ended_before_the_first_call_is_just_started() {
    let fixture = Fixture::stdio().await;
    let pid = fs::read_to_string(fixture.directory.path().join("log.pid")).unwrap();
    let killed = std::process::Command::new("kill")
        .args(["-9", pid.trim()])
        .status();
    assert!(killed.unwrap().success());
    fixture.ended().await;
    fixture.call("echo").await.unwrap();
    assert_eq!((fixture.count("start"), fixture.count("call")), (2, 1));
    fixture.manager.shutdown().await;
}

/// Whoever repairs a server that does not come up does not wait for a limit.
#[tokio::test]
async fn a_server_that_did_not_come_up_is_tried_by_each_call() {
    let fixture = Fixture::stdio().await;
    fixture.call("die").await.unwrap_err();
    fixture.ended().await;
    let broken = fixture.directory.path().join("log.broken");
    fs::write(&broken, "").unwrap();
    for _ in 0..5 {
        let error = format!("{:#}", fixture.call("echo").await.unwrap_err());
        assert!(!error.contains("started 3 times"), "{error}");
    }
    fs::remove_file(broken).unwrap();
    fixture.call("echo").await.unwrap();
    assert_eq!(fixture.count("start"), 7);
    fixture.manager.shutdown().await;
}

#[tokio::test]
async fn a_server_that_ends_at_once_is_not_started_for_every_call() {
    let fixture = Fixture::stdio().await;
    let mut refused = String::new();
    for _ in 0..20 {
        let error = fixture.call("die").await.unwrap_err();
        refused = format!("{error:#}");
        fixture.ended().await;
    }
    assert!(refused.contains("started 3 times"), "{refused}");
    assert_eq!((fixture.count("start"), fixture.count("work")), (3, 3));
    fixture.manager.shutdown().await;
}

/// How a server refuses a session it does not know.
#[derive(Clone, Copy, Debug)]
enum Refusal {
    /// What the specification asks for.
    NotFound,
    /// `400` with a text, as the official Python SDK did.
    Text,
    /// `400` with an error that names no request, as the examples of the
    /// official TypeScript SDK do.
    Nameless,
    /// `400` with an error that names something else, as the official Python
    /// SDK does.
    Misnamed,
    /// `400` with an error that names the request.
    Named,
}

type Serving = tokio::task::JoinHandle<()>;

/// A Streamable HTTP server.
async fn serve(refusal: Refusal, http: Http) -> (SocketAddr, Serving) {
    serve_on(TcpListener::bind("127.0.0.1:0").unwrap(), refusal, http)
}

fn serve_on(listener: TcpListener, refusal: Refusal, http: Http) -> (SocketAddr, Serving) {
    let at = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    let app = Router::new().fallback(move |request: Request| {
        let Http {
            busy,
            odd_ping,
            redirect,
            reached,
            counts,
            repeats,
            sessions,
            asked,
        } = http.clone();
        async move {
            drop(busy.lock().await);
            let reply = |status: u16, body: String| {
                Response::builder()
                    .status(StatusCode::from_u16(status).unwrap())
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap()
            };
            if let Some((status, target)) = redirect
                && request.uri().path() == "/moved"
            {
                let mut response = reply(status, String::new());
                let target = target.parse().unwrap();
                response.headers_mut().insert("location", target);
                return response;
            }
            let key = request.headers().get("x-key");
            let key = key.map_or("", |key| key.to_str().unwrap());
            if key.starts_with(&counts) {
                reached.fetch_add(1, Ordering::SeqCst);
            }
            if request.method() != "POST" {
                return reply(405, String::new());
            }
            let sent = repeats.then(|| {
                format!("{} with {key}", request.uri())
            });
            let sent = sent.unwrap_or_default();
            let session = request
                .headers()
                .get("mcp-session-id")
                .map(|value| value.to_str().unwrap().to_owned());
            let bytes = to_bytes(request.into_body(), 1_000_000).await.unwrap();
            let message: Value = serde_json::from_slice(&bytes).unwrap();
            let answer = |result: Value| {
                json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }).to_string()
            };
            let method = message["method"].as_str().unwrap_or_default();
            asked.lock().unwrap().push(method.to_owned());
            if method == "initialize" {
                let id = uuid::Uuid::new_v4().to_string();
                sessions.lock().unwrap().push(id.clone());
                let mut response = reply(
                    200,
                    answer(json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "fixture", "version": "1" },
                    })),
                );
                response
                    .headers_mut()
                    .insert("mcp-session-id", id.parse().unwrap());
                return response;
            }
            if !session.is_some_and(|id| sessions.lock().unwrap().contains(&id)) {
                if method == "server/discover" {
                    return reply(400, String::new());
                }
                let id = match refusal {
                    Refusal::NotFound => return reply(404, String::new()),
                    Refusal::Text => return reply(400, format!("no valid session {sent}")),
                    Refusal::Nameless => Value::Null,
                    Refusal::Misnamed => json!("server-error"),
                    Refusal::Named => message["id"].clone(),
                };
                let code = if matches!(refusal, Refusal::Misnamed) { -32600 } else { -32000 };
                let error = json!({ "code": code, "message": format!("Bad Request: no valid session {sent}") });
                return reply(
                    400,
                    json!({ "jsonrpc": "2.0", "id": id, "error": error }).to_string(),
                );
            }
            match method {
                "tools/list" => reply(
                    200,
                    answer(json!({ "tools": [{ "name": "echo", "inputSchema": { "type": "object" } }] })),
                ),
                "tools/call" if message["params"]["arguments"]["bad"] == true => reply(
                    200,
                    json!({ "jsonrpc": "2.0", "id": message["id"], "error": { "code": -32602, "message": "bad" } })
                        .to_string(),
                ),
                "tools/call" => reply(200, answer(json!({ "content": [] }))),
                "ping" => {
                    let odd = odd_ping.lock().unwrap().clone();
                    let Some(error) = odd else {
                        return reply(200, answer(json!({})));
                    };
                    reply(200, json!({ "jsonrpc": "2.0", "id": message["id"], "error": error }).to_string())
                }
                _ => reply(202, String::new()),
            }
        }
    });
    let serving = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (at, serving)
}

async fn http(refusal: Refusal) -> (Fixture, SocketAddr, Serving) {
    http_with(refusal, Http::default(), "/mcp", BTreeMap::new()).await
}

async fn http_with(
    refusal: Refusal,
    http: Http,
    path: &str,
    headers: BTreeMap<String, String>,
) -> (Fixture, SocketAddr, Serving) {
    let (at, serving) = serve(refusal, http.clone()).await;
    let fixture = Fixture::of(&format!("http://{at}{path}"), headers, http).await;
    (fixture, at, serving)
}

async fn stop(serving: Serving) {
    serving.abort();
    let _ = serving.await;
}

async fn pass(time: Duration) {
    tokio::time::pause();
    tokio::time::advance(time).await;
    tokio::time::resume();
}

/// The server is replaced by a new one between two calls. Says which of the
/// next three calls worked, and what the new server was asked. None of them
/// may wait for something that does not come.
async fn restarted(refusal: Refusal) -> (Vec<bool>, Vec<String>) {
    let (fixture, _, serving) = http(refusal).await;
    fixture.http.restart();
    let mut worked = Vec::new();
    for _ in 0..3 {
        let call = tokio::time::timeout(Duration::from_secs(3), fixture.call("echo"));
        worked.push(call.await.expect("an answer").is_ok());
    }
    stop(serving).await;
    let mut asked = fixture.http.asked();
    asked.retain(|method| method != "server/discover" && !method.starts_with("notifications/"));
    (worked, asked)
}

/// rmcp opens a session and sends the call that was refused for want of one.
#[tokio::test]
async fn an_http_server_that_came_back_and_says_404_is_used_by_the_next_call() {
    let (worked, asked) = restarted(Refusal::NotFound).await;
    assert_eq!(worked, [true; 3]);
    let call = "tools/call";
    assert_eq!(asked, [call, "initialize", call, call, call]);
}

/// The others lose the call that finds out, at once, and no other. It is not
/// sent again, and the session is asked about before it is used again.
#[tokio::test]
async fn an_http_server_that_came_back_and_says_400_loses_one_call() {
    for refusal in [
        Refusal::Text,
        Refusal::Nameless,
        Refusal::Misnamed,
        Refusal::Named,
    ] {
        let (worked, asked) = restarted(refusal).await;
        assert_eq!(worked, [false, true, true], "{refusal:?}");
        let call = "tools/call";
        assert_eq!(
            asked,
            [call, "ping", "initialize", call, call],
            "{refusal:?}"
        );
    }
}

/// A pause between two calls says nothing about the session, and neither does
/// a call that somebody gave up. Only an error makes the next call ask.
#[tokio::test]
async fn only_a_session_in_doubt_is_asked_about() {
    let (fixture, _, serving) = http(Refusal::NotFound).await;
    pass(Duration::from_secs(3_600)).await;
    fixture.call("echo").await.unwrap();
    assert_eq!(fixture.http.asked(), ["tools/call"]);

    let turn = fixture.http.busy.clone().lock_owned().await;
    let given_up = tokio::time::timeout(Duration::from_millis(50), fixture.call("echo"));
    assert!(given_up.await.is_err());
    drop(turn);
    // The server is told that the call was given up, once, and maybe late.
    let told = tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture
            .http
            .asked
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "notifications/cancelled")
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    told.await.expect("the server is told");
    assert_eq!(
        fixture.http.asked(),
        ["tools/call", "notifications/cancelled"]
    );
    fixture.call("echo").await.unwrap();
    assert_eq!(fixture.http.asked(), ["tools/call"]);
    stop(serving).await;
}

/// A server that knows the session keeps it, and what it has in memory for it,
/// whatever it says to a `ping`: nothing at all, that it knows no such method,
/// or something else than it said to the call.
#[tokio::test]
async fn a_tool_that_fails_does_not_cost_the_session() {
    let (fixture, _, serving) = http(Refusal::NotFound).await;
    let root = fixture.directory.path();
    let odd = |code: i64| Some(json!({ "code": code, "message": "no ping here" }));
    for ping in [None, odd(-32601), odd(-32600), odd(-32000)] {
        *fixture.http.odd_ping.lock().unwrap() = ping.clone();
        let bad = json!({ "bad": true });
        let failed = fixture.manager.call("prj_a", root, "fixture", "echo", bad);
        failed.await.unwrap_err();
        fixture.call("echo").await.unwrap();
        fixture.call("echo").await.unwrap();
        let call = "tools/call";
        assert_eq!(fixture.http.asked(), [call, "ping", call, call], "{ping:?}");
    }
    stop(serving).await;
}

/// The settings of the client are those of the library, which does not share
/// them: what the person configured for one address goes to no other.
#[tokio::test]
async fn an_http_server_cannot_send_the_client_to_another_address() {
    let mine = uuid::Uuid::new_v4().to_string();
    let elsewhere = Http {
        counts: mine.clone(),
        ..Http::default()
    };
    let (other, other_serving) = serve(Refusal::NotFound, elsewhere.clone()).await;
    for (status, target, works) in [
        (307, "/mcp".to_owned(), true),
        (308, "/mcp".to_owned(), true),
        (302, "/mcp".to_owned(), false),
        (307, format!("http://{other}/mcp"), false),
        (308, format!("http://{other}/mcp"), false),
    ] {
        let here = Http {
            redirect: Some((status, target.clone())),
            counts: format!("{mine} {status} {target}"),
            ..Http::default()
        };
        let (at, serving) = serve(Refusal::NotFound, here.clone()).await;
        let user = McpUserConfig {
            mcp_servers: BTreeMap::from([(
                "fixture".to_owned(),
                McpServerConfig {
                    url: Some(format!("http://{at}/moved")),
                    headers: key(&here.counts),
                    ..Default::default()
                },
            )]),
            trust_project_servers: false,
        };
        let directory = tempdir().unwrap();
        let project = ProjectEntry::directory(
            "prj_a".to_owned(),
            "a".to_owned(),
            "A".to_owned(),
            directory.path().to_path_buf(),
        );
        let messages = McpManager::new(&user, &[project]).discover().await;
        assert_eq!(
            messages.is_empty(),
            works,
            "{status} {target}: {messages:?}"
        );
        let reached = here.reached.load(Ordering::SeqCst) > 0;
        assert_eq!(reached, works, "{status} {target}");
        stop(serving).await;
    }
    assert_eq!(elsewhere.reached.load(Ordering::SeqCst), 0);
    stop(other_serving).await;
}

/// A server that can go away and come back.
///
/// Its port must refuse whoever connects in the meantime, and be free for it
/// afterwards. Closing the listener does not do for that: another test may be
/// given the port, and a process that is started just then holds a copy of the
/// listener until it runs its own program. So the listener is shut down, which
/// ends its copies too, and a second socket holds the port from the beginning.
/// Linux allows that. macOS refuses the second socket and the shutdown.
#[cfg(target_os = "linux")]
struct Leaves {
    listener: TcpListener,
    port: tokio::net::TcpSocket,
}

#[cfg(target_os = "linux")]
impl Leaves {
    fn new() -> Self {
        let socket = |at: SocketAddr| {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_reuseaddr(true).unwrap();
            socket.bind(at).unwrap();
            socket
        };
        let first = socket(([127, 0, 0, 1], 0).into());
        // Before the first one listens: afterwards the port is taken.
        let port = socket(first.local_addr().unwrap());
        let listener = first.listen(64).unwrap().into_std().unwrap();
        Self { listener, port }
    }

    fn listener(&self) -> TcpListener {
        self.listener.try_clone().unwrap()
    }

    /// Goes away. What is returned holds the port, and listens on it again.
    async fn leave(self, serving: Serving) -> tokio::net::TcpSocket {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is open for as long as `self` is.
        let down = unsafe { libc::shutdown(self.listener.as_raw_fd(), libc::SHUT_RDWR) };
        assert_eq!(down, 0);
        stop(serving).await;
        self.port
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_http_server_that_was_away_is_used_again_when_it_is_back() {
    for refusal in [Refusal::Text, Refusal::NotFound] {
        let server = Leaves::new();
        let (at, serving) = serve_on(server.listener(), refusal, Http::default());
        let url = format!("http://{at}/mcp");
        let fixture = Fixture::of(&url, BTreeMap::new(), Http::default()).await;
        let port = server.leave(serving).await;
        for _ in 0..5 {
            fixture.call("echo").await.unwrap_err();
        }
        // Another server, which knows no session.
        let listener = port.listen(64).unwrap().into_std().unwrap();
        let (_, serving) = serve_on(listener, refusal, Http::default());
        fixture.call("echo").await.unwrap();
        stop(serving).await;
    }
}

/// A server that does one thing at a time is waited for, as ever.
#[tokio::test]
async fn an_http_server_at_work_is_not_taken_for_one_that_is_gone() {
    let (fixture, _, serving) = http(Refusal::NotFound).await;
    let turn = fixture.http.busy.clone().lock_owned().await;
    let given_up = tokio::time::timeout(Duration::from_millis(50), fixture.call("echo"));
    assert!(given_up.await.is_err());
    let (call, ()) = tokio::join!(fixture.call("echo"), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        pass(Duration::from_secs(200)).await;
        drop(turn);
    });
    call.unwrap();
    let asked = fixture.http.asked();
    assert!(
        !asked.iter().any(|method| method == "initialize"),
        "{asked:?}"
    );
    stop(serving).await;
}

const PATH: &str = "/s/path-t0ken/mcp?key=query-t0ken";
const PRIVATE: [&str; 3] = ["path-t0ken", "query-t0ken", "header-t0ken"];

fn key(value: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("X-Key".to_owned(), value.to_owned())])
}

/// Says the host at most, and nothing of what is configured beside it.
#[track_caller]
fn is_discreet(text: &str, says: &str) {
    assert!(text.contains(says), "{text}");
    let told = PRIVATE.iter().find(|part| text.contains(**part));
    assert_eq!(told, None, "{text}");
}

/// What is said of a process holds no address. A header that has the words of
/// the text for its value shows that the text goes the way of all the others.
#[tokio::test]
async fn what_is_said_of_a_process_that_ended_is_looked_through() {
    for (words, tool, calls, rest) in [
        ("kept in memory", "bye", 2, "This call was not made"),
        ("its work, so the call", "die", 1, "no result came back"),
        ("did not stay up", "die", 4, "it was started 3 times"),
    ] {
        let fixture = Fixture::stdio_with(key(words)).await;
        let mut last = Ok(Value::Null);
        for _ in 0..calls {
            last = fixture.call(tool).await;
            fixture.ended().await;
        }
        let text = format!("{:#}", last.unwrap_err());
        assert!(text.contains(rest) && text.contains('\u{2026}'), "{text}");
        assert!(!text.contains(words), "{text}");
        fixture.manager.shutdown().await;
    }
}

#[tokio::test]
async fn a_refused_session_is_not_quoted_on_the_address_or_the_headers() {
    for refusal in [Refusal::Text, Refusal::Nameless, Refusal::Named] {
        let http = Http {
            repeats: true,
            ..Http::default()
        };
        let secret = key("header-t0ken");
        let (fixture, _, serving) = http_with(refusal, http, PATH, secret).await;
        fixture.http.restart();
        let text = format!("{:#}", fixture.call("echo").await.unwrap_err());
        is_discreet(
            &text,
            "no valid session /s/\u{2026}/mcp?key=\u{2026} with \u{2026}",
        );
        // The session is known by what was really said.
        fixture.call("echo").await.unwrap();
        stop(serving).await;
    }
}

/// The call that is lost, the calls that share one attempt to connect and its
/// error, and the notice at the start.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_http_server_that_is_gone_is_named_by_its_host_only() {
    let secret = key("header-t0ken");
    let server = Leaves::new();
    let (at, serving) = serve_on(server.listener(), Refusal::Text, Http::default());
    let url = format!("http://{at}{PATH}");
    let fixture = Fixture::of(&url, secret.clone(), Http::default()).await;
    let _port = server.leave(serving).await;
    let host = format!("for url (http://{at})");
    let text = format!("{:#}", fixture.call("echo").await.unwrap_err());
    is_discreet(&text, &host);
    is_discreet(&text, "no result came back");

    fixture.manager.sessions.end(|_| true);
    let calls = join_all((0..4).map(|_| fixture.call("echo"))).await;
    for call in calls {
        is_discreet(&format!("{:#}", call.unwrap_err()), &host);
    }

    let user = McpUserConfig {
        mcp_servers: BTreeMap::from([(
            "fixture".to_owned(),
            McpServerConfig {
                url: Some(format!("http://{at}{PATH}")),
                headers: secret,
                ..Default::default()
            },
        )]),
        trust_project_servers: false,
    };
    let root = fixture.directory.path().to_path_buf();
    let project = ProjectEntry::directory("prj_a".to_owned(), "a".to_owned(), "A".to_owned(), root);
    let messages = McpManager::new(&user, &[project]).discover().await;
    assert_eq!(messages.len(), 1);
    is_discreet(&messages[0], &host);
    is_discreet(&messages[0], "is unavailable");
}
