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
    net::SocketAddr,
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
    /// How many requests came for anything else than `/moved`.
    reached: Arc<AtomicUsize>,
    /// The methods it was asked, in order.
    asked: Arc<SyncMutex<Vec<String>>>,
}

impl Http {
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

    async fn stdio() -> Self {
        Self::new(|directory| {
            let script = directory.join("server.sh");
            fs::write(&script, SERVER).unwrap();
            let log = directory.join("log");
            McpServerConfig {
                command: Some("sh".to_owned()),
                args: [&*script.to_string_lossy(), &log.to_string_lossy()]
                    .map(str::to_owned)
                    .to_vec(),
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

/// A Streamable HTTP server whose sessions are gone when it is.
async fn serve(at: SocketAddr, refusal: Refusal) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    serve_with(at, refusal, Http::default()).await
}

async fn serve_with(
    at: SocketAddr,
    refusal: Refusal,
    http: Http,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = loop {
        // The port is the one the server before it had.
        match tokio::net::TcpListener::bind(at).await {
            Ok(listener) => break listener,
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    };
    let at = listener.local_addr().unwrap();
    let sessions = Arc::new(SyncMutex::new(Vec::<String>::new()));
    let app = Router::new().fallback(move |request: Request| {
        let sessions = sessions.clone();
        let Http {
            busy,
            odd_ping,
            redirect,
            reached,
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
            reached.fetch_add(1, Ordering::SeqCst);
            if request.method() != "POST" {
                return reply(405, String::new());
            }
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
                    Refusal::Text => return reply(400, "no valid session".to_owned()),
                    Refusal::Nameless => Value::Null,
                    Refusal::Misnamed => json!("server-error"),
                    Refusal::Named => message["id"].clone(),
                };
                let code = if matches!(refusal, Refusal::Misnamed) { -32600 } else { -32000 };
                let error = json!({ "code": code, "message": "Bad Request: no valid session" });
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

async fn http(refusal: Refusal) -> (Fixture, SocketAddr, tokio::task::JoinHandle<()>) {
    let http = Http::default();
    let (at, serving) = serve_with(([127, 0, 0, 1], 0).into(), refusal, http.clone()).await;
    let mut fixture = Fixture::new(|_| McpServerConfig {
        url: Some(format!("http://{at}/mcp")),
        ..Default::default()
    })
    .await;
    fixture.http = http;
    fixture.call("echo").await.unwrap();
    fixture.http.asked();
    (fixture, at, serving)
}

async fn stop(serving: tokio::task::JoinHandle<()>) {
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
    let (fixture, at, serving) = http(refusal).await;
    stop(serving).await;
    let (_, serving) = serve_with(at, refusal, fixture.http.clone()).await;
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
    tokio::time::sleep(Duration::from_millis(100)).await;
    fixture.http.asked();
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
    let elsewhere = Http::default();
    let any = ([127, 0, 0, 1], 0).into();
    let (other, other_serving) = serve_with(any, Refusal::NotFound, elsewhere.clone()).await;
    for (status, target, works) in [
        (307, "/mcp".to_owned(), true),
        (308, "/mcp".to_owned(), true),
        (302, "/mcp".to_owned(), false),
        (307, format!("http://{other}/mcp"), false),
        (308, format!("http://{other}/mcp"), false),
    ] {
        let here = Http {
            redirect: Some((status, target.clone())),
            ..Http::default()
        };
        let (at, serving) = serve_with(any, Refusal::NotFound, here.clone()).await;
        let user = McpUserConfig {
            mcp_servers: BTreeMap::from([(
                "fixture".to_owned(),
                McpServerConfig {
                    url: Some(format!("http://{at}/moved")),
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

#[tokio::test]
async fn an_http_server_that_was_away_is_used_again_when_it_is_back() {
    for refusal in [Refusal::Text, Refusal::NotFound] {
        let (fixture, at, serving) = http(refusal).await;
        stop(serving).await;
        for _ in 0..5 {
            fixture.call("echo").await.unwrap_err();
        }
        let (_, serving) = serve(at, refusal).await;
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
