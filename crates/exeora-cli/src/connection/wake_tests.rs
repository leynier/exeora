//! The connection loop of a cloud machine against the wake requests that
//! reach it, in every order the two can meet.

use super::{ConnectMode, connect_forever};
use crate::{
    api::ApiClient,
    auth::AuthManager,
    cloud::{
        CloudConfig, CloudRuntime, LinkState,
        hooks::HookSettings,
        http::{DIAL_PATIENCE, wake},
    },
    config::ConfigStore,
    protocol::now_ms,
};
use axum::{extract::State, http::StatusCode};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use tokio_util::task::AbortOnDropHandle;

/// Longer than anything here takes, and shorter than the minute a machine
/// waits after the gateway refused it.
const PATIENCE: Duration = Duration::from_secs(30);

type Socket = WebSocketStream<TcpStream>;

/// A cloud machine that runs its connection loop, and the relay it dials.
struct Machine {
    runtime: Arc<CloudRuntime>,
    relay: TcpListener,
    _running: AbortOnDropHandle<anyhow::Result<()>>,
    _home: tempfile::TempDir,
}

/// A wake request that has been looked at and waits for the connection.
struct Waking(JoinHandle<(StatusCode, Value)>);

impl Waking {
    async fn succeeds(self) {
        let answer = timeout(PATIENCE, self.0).await.expect("an answer");
        let (status, body) = answer.expect("no panic");
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["reconnected"], true, "{body}");
    }
}

impl Machine {
    async fn start() -> Self {
        let relay = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let gateway = format!("http://{}", relay.local_addr().expect("address"));
        let home = tempfile::tempdir().expect("a directory");
        let runtime = CloudRuntime::new(
            CloudConfig {
                token_file: home.path().join("token"),
                cgroup_root: None,
                http_port: 0,
                sprite_socket: home.path().join("api.sock"),
                memory_max: 1 << 30,
                memory_total: 1 << 30,
            },
            None,
            HookSettings::new(home.path().join("hooks"), home.path().join("workspace")),
            true,
        );
        let config_path = home.path().join("config.json");
        let mut config = ConfigStore::load_from(config_path).expect("a config");
        config.data_mut().gateway_url = gateway.clone();
        config.save().expect("saved");
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("a client");
        let auth = Arc::new(AuthManager::new(gateway.clone(), http.clone()));
        auth.cache_access_token("test-session".to_owned(), now_ms() + 3_600_000)
            .await;
        let api = ApiClient::new(&gateway, http, auth.clone()).expect("an api");
        let mode = ConnectMode::Cloud(runtime.clone());
        let running = tokio::spawn(async move {
            connect_forever(&config, &api, auth, "dev_1".into(), vec![], true, mode).await
        });
        Self {
            runtime,
            relay,
            _running: AbortOnDropHandle::new(running),
            _home: home,
        }
    }

    /// The next connection the machine makes, before the relay says anything.
    async fn dial(&self) -> TcpStream {
        let dial = timeout(PATIENCE, self.relay.accept()).await;
        dial.expect("the machine dials").expect("a connection").0
    }

    /// The next connection, all the way to one that work can be sent through.
    async fn connects(&self) -> Socket {
        let mut socket = opened(self.dial().await).await;
        acknowledge(&mut socket).await;
        let mut link = self.runtime.link();
        let connected = link.wait_for(|link| matches!(link, LinkState::Connected { .. }));
        let connected = timeout(PATIENCE, connected).await;
        connected.expect("in time").expect("the link");
        socket
    }

    /// Lets a wake request do all it does before it waits.
    fn wake(&self) -> Waking {
        let wake = wake(State(self.runtime.clone()));
        let mut wake = Box::pin(async move {
            let (status, _, body) = wake.await;
            (status, serde_json::from_str::<Value>(&body).expect("json"))
        });
        assert!(wake.as_mut().now_or_never().is_none(), "it has to wait");
        Waking(tokio::spawn(wake))
    }

    fn pause(&self) {
        self.runtime.pause_for_test(Duration::from_secs(60));
    }

    /// The connection there is stays, and carries frames.
    async fn keeps(&self, socket: &mut Socket) {
        let another = timeout(Duration::from_millis(1_500), self.relay.accept()).await;
        assert!(another.is_err(), "the machine dialled once more");
        let ping = Message::Ping("still there".into());
        socket.send(ping).await.expect("sent");
        let pong = async {
            while let Some(frame) = socket.next().await {
                if frame.expect("a frame").is_pong() {
                    return;
                }
            }
            panic!("the machine closed the connection");
        };
        timeout(PATIENCE, pong).await.expect("an answer");
    }
}

/// Opens the socket and reads the hello, without an answer to it.
async fn opened(dial: TcpStream) -> Socket {
    let socket = tokio_tungstenite::accept_async(dial).await;
    let mut socket = socket.expect("a websocket");
    let hello = socket.next().await.expect("a frame").expect("the hello");
    assert!(hello.to_text().expect("text").contains(r#""type":"hello""#));
    socket
}

/// Turns the dial away. On its own the machine asks again after a minute.
async fn refuse(mut dial: TcpStream) {
    let mut request = [0; 4096];
    assert_ne!(dial.read(&mut request).await.expect("the request"), 0);
    let refusal = b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n";
    dial.write_all(refusal).await.expect("sent");
}

async fn acknowledge(socket: &mut Socket) {
    let ack = json!({ "type": "hello.ack", "serverTime": now_ms(), "heartbeatMode": "auto" });
    let ack = Message::Text(ack.to_string().into());
    socket.send(ack).await.expect("sent");
}

#[tokio::test]
async fn a_wake_during_the_dial_waits_for_that_dial() {
    let machine = Machine::start().await;
    let dial = machine.dial().await;
    let waking = machine.wake();
    let mut socket = opened(dial).await;
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    machine.keeps(&mut socket).await;
}

#[tokio::test]
async fn a_wake_between_the_hello_and_its_answer_waits_for_the_answer() {
    let machine = Machine::start().await;
    let mut socket = opened(machine.dial().await).await;
    let waking = machine.wake();
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    machine.keeps(&mut socket).await;
}

#[tokio::test]
async fn a_pause_the_clock_saw_first_is_one_new_connection() {
    let machine = Machine::start().await;
    let _dead = machine.connects().await;
    machine.pause();
    // Nobody asked for this one: it is the clock that saw the pause.
    let dial = machine.dial().await;
    let waking = machine.wake();
    let mut socket = opened(dial).await;
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    machine.keeps(&mut socket).await;
    assert_eq!(machine.runtime.generation(), 2);
}

#[tokio::test]
async fn a_pause_the_wake_saw_first_replaces_a_connection_that_looks_up() {
    let machine = Machine::start().await;
    let _dead = machine.connects().await;
    machine.pause();
    let waking = machine.wake();
    let mut socket = opened(machine.dial().await).await;
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    machine.keeps(&mut socket).await;
    assert_eq!(machine.runtime.generation(), 2);
}

#[tokio::test]
async fn a_dial_that_takes_too_long_is_made_again_as_soon_as_it_can_be() {
    let machine = Machine::start().await;
    let dial = machine.dial().await;
    let waking = machine.wake();
    tokio::time::sleep(DIAL_PATIENCE + Duration::from_millis(300)).await;
    // Dropped as soon as it opens, so it may not even say hello.
    let slow = tokio_tungstenite::accept_async(dial).await;
    let _slow = slow.expect("a websocket");
    let mut socket = opened(machine.dial().await).await;
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    machine.keeps(&mut socket).await;
}

#[tokio::test]
async fn a_wake_during_the_delay_between_two_dials_ends_it() {
    let machine = Machine::start().await;
    refuse(machine.dial().await).await;
    let mut link = machine.runtime.link();
    let down = link.wait_for(|link| matches!(link, LinkState::Down));
    let down = timeout(PATIENCE, down).await;
    down.expect("in time").expect("the link");
    let asked = Instant::now();
    let waking = machine.wake();
    let dial = machine.dial().await;
    assert!(asked.elapsed() < DIAL_PATIENCE / 2);
    let mut socket = opened(dial).await;
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    machine.keeps(&mut socket).await;
}

#[tokio::test]
async fn a_hello_from_before_the_pause_is_dropped_at_once() {
    let machine = Machine::start().await;
    let _dead = opened(machine.dial().await).await;
    machine.pause();
    let paused = Instant::now();
    let waking = machine.wake();
    let dial = machine.dial().await;
    assert!(paused.elapsed() < DIAL_PATIENCE / 2);
    let mut socket = opened(dial).await;
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    machine.keeps(&mut socket).await;
}

#[tokio::test]
async fn a_dial_that_fails_under_a_wake_is_made_again_at_once() {
    let machine = Machine::start().await;
    let dial = machine.dial().await;
    let waking = machine.wake();
    refuse(dial).await;
    let refused = Instant::now();
    let dial = machine.dial().await;
    assert!(refused.elapsed() < DIAL_PATIENCE / 2);
    let mut socket = opened(dial).await;
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    machine.keeps(&mut socket).await;
}

#[tokio::test]
async fn a_hello_nobody_answers_is_replaced_within_the_same_wake() {
    let machine = Machine::start().await;
    let _mute = opened(machine.dial().await).await;
    let waking = machine.wake();
    let mut socket = opened(machine.dial().await).await;
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    machine.keeps(&mut socket).await;
}

#[tokio::test]
async fn two_wakes_share_a_dial_and_a_third_finds_it_connected() {
    let machine = Machine::start().await;
    let dial = machine.dial().await;
    let (first, second) = (machine.wake(), machine.wake());
    let mut socket = opened(dial).await;
    acknowledge(&mut socket).await;
    first.succeeds().await;
    second.succeeds().await;

    let healthy = wake(State(machine.runtime.clone())).now_or_never();
    let (status, _, body) = healthy.expect("nothing to wait for");
    let body: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["reconnected"], false);
    machine.keeps(&mut socket).await;
}

#[tokio::test]
async fn a_wake_that_was_served_does_not_hurry_a_later_reconnect() {
    let machine = Machine::start().await;
    let dial = machine.dial().await;
    let waking = machine.wake();
    let mut socket = opened(dial).await;
    acknowledge(&mut socket).await;
    waking.succeeds().await;
    let closed = Instant::now();
    socket.close(None).await.expect("closed");
    machine.connects().await;
    assert!(closed.elapsed() >= Duration::from_millis(900));
}
