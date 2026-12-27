//! Servers that say nothing to `server/discover`, the first question.

use super::*;
use axum::{Json, Router, response::IntoResponse, routing::post};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tempfile::{TempDir, tempdir};

/// `$1` is where it writes what it was started for and asked. `$2` is what it
/// does with `initialize` after a question it did not answer: `ends`, as the
/// official Python SDK up to 1.9.0, `goes-on`, or `dawdles` until there is a
/// file `go` beside the log. A file `modern` beside the
/// log makes it a server that knows the question and refuses `initialize`.
const SERVER: &str = r#"
echo start >> "$1"
asked=no
answer() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"server/discover"'*)
      asked=yes
      echo discover >> "$1"
      if [ -e "$1.modern" ]; then
        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id"
      fi ;;
    *'"method":"initialize"'*)
      echo initialize >> "$1"
      if [ $asked = yes ] && [ "$2" = ends ]; then exit 1; fi
      if [ "$2" = dawdles ]; then while [ ! -e "$1.go" ]; do sleep 0.02; done; fi
      if [ -e "$1.gone" ]; then exit 1; fi
      answer '{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}' ;;
    *'"method":"tools/list"'*) answer '{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}' ;;
    *'"method":"tools/call"'*) answer '{"content":[{"type":"text","text":"ok"}]}' ;;
    *'"method":"notifications/'*) ;;
  esac
done
"#;

fn manager(directory: &Path, server: McpServerConfig) -> Arc<McpManager> {
    let user = McpUserConfig {
        mcp_servers: BTreeMap::from([("fixture".to_owned(), server)]),
        trust_project_servers: false,
    };
    let project = ProjectEntry::directory(
        "prj_a".to_owned(),
        "a".to_owned(),
        "A".to_owned(),
        directory.to_path_buf(),
    );
    Arc::new(McpManager::new(&user, &[project]))
}

/// Lets the ten seconds pass that a server has to answer, once `asked` says
/// that it has the question. The clock stands still for no longer than that:
/// what the processes do takes real time.
async fn silence(asked: impl Fn() -> bool) {
    while !asked() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    tokio::time::resume();
}

struct Fixture {
    directory: TempDir,
    manager: Arc<McpManager>,
}

impl Fixture {
    fn start(after: &str) -> Self {
        let directory = tempdir().unwrap();
        let script = directory.path().join("server.sh");
        fs::write(&script, SERVER).unwrap();
        let log = directory.path().join("log");
        let server = McpServerConfig {
            command: Some("sh".to_owned()),
            args: [&*script.to_string_lossy(), &log.to_string_lossy(), after]
                .map(str::to_owned)
                .to_vec(),
            ..Default::default()
        };
        let manager = manager(directory.path(), server);
        Self { directory, manager }
    }

    /// A server that is silent when `connect` starts, and listed anyway.
    async fn new(after: &str) -> Self {
        let fixture = Self::start(after);
        let (messages, ()) = tokio::join!(
            fixture.manager.discover(),
            silence(|| fixture.log().contains("discover"))
        );
        assert_eq!(messages, Vec::<String>::new());
        fixture
    }

    /// One that needs three more seconds after `initialize`, for good or bad.
    async fn slow(works: bool) -> (Self, Vec<String>) {
        let fixture = Self::start("dawdles");
        let beside = |name: &str| fixture.directory.path().join(name);
        let (messages, ()) = tokio::join!(fixture.manager.discover(), async {
            silence(|| fixture.log().contains("discover")).await;
            while !fixture.log().contains("initialize") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(3)).await;
            tokio::time::resume();
            if !works {
                fs::write(beside("log.gone"), "").unwrap();
            }
            fs::write(beside("log.go"), "").unwrap();
        });
        (fixture, messages)
    }

    fn log(&self) -> String {
        fs::read_to_string(self.directory.path().join("log")).unwrap_or_default()
    }

    /// Calls the tool in a workspace of its own, and says what the server
    /// went through for it.
    async fn call(&self, workspace: &str) -> (Result<Value>, String) {
        let root = self.directory.path().join(workspace);
        fs::create_dir_all(&root).unwrap();
        let before = self.log().len();
        let call = self
            .manager
            .call("prj_a", &root, "fixture", "echo", json!({}))
            .await;
        (call, self.log()[before..].replace('\n', " "))
    }
}

#[tokio::test]
async fn a_server_that_ends_after_the_question_is_started_again_the_older_way() {
    let fixture = Fixture::new("ends").await;
    assert_eq!(
        fixture.log().replace('\n', " "),
        "start discover initialize start initialize "
    );
    // Every process after that is only told what it understands.
    for workspace in ["one", "two"] {
        let (call, log) = fixture.call(workspace).await;
        assert!(call.is_ok(), "{call:?}");
        assert_eq!(log, "start initialize ");
    }
    fixture.manager.shutdown().await;
}

#[tokio::test]
async fn a_server_that_goes_on_after_the_question_is_not_started_twice() {
    let fixture = Fixture::new("goes-on").await;
    assert_eq!(
        fixture.log().replace('\n', " "),
        "start discover initialize "
    );
    let (call, log) = fixture.call("one").await;
    assert!(call.is_ok(), "{call:?}");
    assert_eq!(log, "start initialize ");
    fixture.manager.shutdown().await;
}

/// One that was busy starting is not a silent one. When it fails it is not
/// started a second time, and when it works it is asked the next time.
#[tokio::test]
async fn a_server_that_is_slow_to_start_is_treated_as_ever() {
    let (fixture, messages) = Fixture::slow(false).await;
    assert_eq!(messages.len(), 1);
    assert_eq!(
        fixture.log().replace('\n', " "),
        "start discover initialize "
    );

    let (fixture, messages) = Fixture::slow(true).await;
    assert_eq!(messages, Vec::<String>::new());
    let (call, ()) = tokio::join!(
        fixture.call("one"),
        silence(|| fixture.log().matches("discover").count() == 2)
    );
    assert!(call.0.is_ok(), "{call:?}");
    assert_eq!(call.1, "start discover initialize ");
    fixture.manager.shutdown().await;
}

#[tokio::test]
async fn a_server_that_no_longer_takes_the_older_way_is_asked_again() {
    let fixture = Fixture::new("goes-on").await;
    let gone = fixture.directory.path().join("log.gone");
    fs::write(&gone, "").unwrap();
    let (call, log) = fixture.call("one").await;
    assert!(call.is_err());
    assert_eq!(log, "start initialize ");

    fs::remove_file(gone).unwrap();
    fs::write(fixture.directory.path().join("log.modern"), "").unwrap();
    let (call, log) = fixture.call("one").await;
    assert!(call.is_ok(), "{call:?}");
    assert_eq!(log, "start discover initialize ");
    // It answered, so it is asked from now on, which costs nothing.
    let (call, log) = fixture.call("two").await;
    assert!(call.is_ok(), "{call:?}");
    assert_eq!(log, "start discover initialize ");
    fixture.manager.shutdown().await;
}

/// A process has twenty seconds in all, the question and `initialize`
/// together, and is started once in them.
#[tokio::test]
async fn a_process_that_never_answers_is_given_up_after_twenty_seconds() {
    let fixture = Fixture::start("dawdles");
    let discovery = tokio::time::timeout(Duration::from_secs(25), fixture.manager.discover());
    let (messages, ()) = tokio::join!(discovery, async {
        silence(|| fixture.log().contains("discover")).await;
        silence(|| fixture.log().contains("initialize")).await;
    });
    assert_eq!(messages.expect("given up in time").len(), 1);
    assert_eq!(
        fixture.log().replace('\n', " "),
        "start discover initialize "
    );
}

/// An HTTP server that ignores the question, or one that is asleep: then each
/// request takes `waking`, until one of them was waited for.
#[derive(Default)]
struct Web {
    questions: AtomicUsize,
    sessions: AtomicUsize,
    waking: Option<Duration>,
    awake: AtomicBool,
}

impl Web {
    async fn answer(&self, message: &Value) -> Option<Value> {
        let method = message["method"].as_str().unwrap_or_default();
        match method {
            "server/discover" => self.questions.fetch_add(1, Ordering::SeqCst),
            "initialize" => self.sessions.fetch_add(1, Ordering::SeqCst),
            _ => 0,
        };
        if let Some(waking) = self.waking
            && !self.awake.load(Ordering::SeqCst)
        {
            tokio::time::sleep(waking).await;
            self.awake.store(true, Ordering::SeqCst);
        }
        match method {
            "server/discover" => std::future::pending().await,
            "initialize" => Some(json!({
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "fixture", "version": "1" },
            })),
            "tools/list" => {
                let schema = json!({ "type": "object" });
                Some(json!({ "tools": [{ "name": "echo", "inputSchema": schema }] }))
            }
            "tools/call" => Some(json!({ "content": [] })),
            _ => None,
        }
    }

    async fn serve(self) -> (Arc<Self>, TempDir, Arc<McpManager>) {
        let web = Arc::new(self);
        let serving = web.clone();
        let answer = move |Json(message): Json<Value>| {
            let web = serving.clone();
            async move {
                match web.answer(&message).await {
                    Some(result) => {
                        Json(json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }))
                            .into_response()
                    }
                    None => axum::http::StatusCode::ACCEPTED.into_response(),
                }
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let app = Router::new().route("/mcp", post(answer));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let directory = tempdir().unwrap();
        let server = McpServerConfig {
            url: Some(url),
            ..Default::default()
        };
        let manager = manager(directory.path(), server);
        (web, directory, manager)
    }
}

#[tokio::test]
async fn an_http_server_that_never_answers_the_question_is_used_the_older_way() {
    let (web, directory, manager) = Web::default().serve().await;
    let (messages, ()) = tokio::join!(
        manager.discover(),
        silence(|| web.questions.load(Ordering::SeqCst) == 1)
    );
    assert_eq!(messages, Vec::<String>::new());
    // One session, although the question was given up.
    assert_eq!(web.sessions.load(Ordering::SeqCst), 1);
    // It ends, and the next one begins without the question.
    manager.sessions.end(|_| true);
    manager
        .call("prj_a", directory.path(), "fixture", "echo", json!({}))
        .await
        .unwrap();
    assert_eq!(web.questions.load(Ordering::SeqCst), 1);
    manager.shutdown().await;
}

/// The question is given up while its answer is on the way, so a server that
/// is waking up is waited for once more, and needs the whole time for that.
#[tokio::test]
async fn an_http_server_that_is_waking_up_is_waited_for() {
    for seconds in [12, 15, 19] {
        let waking = Web {
            waking: Some(Duration::from_secs(seconds)),
            ..Web::default()
        };
        let (web, _directory, manager) = waking.serve().await;
        let (messages, ()) = tokio::join!(manager.discover(), async {
            silence(|| web.questions.load(Ordering::SeqCst) == 1).await;
            while web.sessions.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::time::resume();
        });
        assert_eq!(messages, Vec::<String>::new(), "{seconds} s");
        assert!(manager.tool("prj_a", "fixture", "echo").is_some());
        assert_eq!(web.sessions.load(Ordering::SeqCst), 1);
        manager.shutdown().await;
    }
}

/// It ignored the question, and then refused `initialize` with what it was
/// sent or said nothing for ever. The words of the last text are the value of
/// a header, which shows that it goes the way of all the others.
#[tokio::test]
async fn what_is_said_of_a_silent_http_server_holds_nothing_it_was_sent() {
    for (repeats, key, says) in [
        (
            true,
            "header-t0ken",
            "cannot /s/\u{2026}/mcp?key=\u{2026} with \u{2026}",
        ),
        (
            false,
            "operation timed out",
            "MCP \u{2026} after 30 seconds",
        ),
    ] {
        let asked = Arc::new(SyncMutex::new(Vec::<String>::new()));
        let log = asked.clone();
        let answer = move |request: axum::extract::Request| {
            let log = log.clone();
            async move {
                let key = request.headers()["x-key"].to_str().unwrap().to_owned();
                let text = format!("cannot {} with {key}", request.uri());
                let body = axum::body::to_bytes(request.into_body(), 100_000).await;
                let message: Value = serde_json::from_slice(&body.unwrap()).unwrap();
                let method = message["method"].as_str().unwrap().to_owned();
                log.lock().unwrap().push(method.clone());
                if !repeats || method == "server/discover" {
                    std::future::pending::<()>().await;
                }
                (axum::http::StatusCode::BAD_REQUEST, text)
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let app = Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let directory = tempdir().unwrap();
        let server = McpServerConfig {
            url: Some(format!("http://{at}/s/path-t0ken/mcp?key=query-t0ken")),
            headers: BTreeMap::from([("X-Key".to_owned(), key.to_owned())]),
            ..Default::default()
        };
        let manager = manager(directory.path(), server);
        let (messages, ()) = tokio::join!(manager.discover(), async {
            silence(|| asked.lock().unwrap().len() == 1).await;
            while asked.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if !repeats {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(20)).await;
                tokio::time::resume();
            }
        });
        assert_eq!(*asked.lock().unwrap(), ["server/discover", "initialize"]);
        assert_eq!(messages.len(), 1);
        let text = &messages[0];
        assert!(text.contains(says), "{text}");
        for part in ["path-t0ken", "query-t0ken", key] {
            assert!(!text.contains(part), "{text}");
        }
    }
}
