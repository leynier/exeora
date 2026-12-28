//! The connection loop against a relay that stops answering.

use super::{ConnectMode, ConnectOutcome, InFlight, Lifecycle, connect_once};
use crate::{
    api::ApiClient, auth::AuthManager, chatgpt::ChatgptService, config::ConfigStore,
    mcp::McpManager, protocol::now_ms, tools::ToolEngine, workspace::WorkspaceEngine,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

/// Far longer than anything here takes, on the slowest machine.
const PATIENCE: Duration = Duration::from_secs(30);

/// One connection of a machine without projects to the relay behind
/// `listener`. What is sent to `terminals` goes out like terminal output.
fn connect(
    listener: &TcpListener,
    stop: CancellationToken,
    terminals: (mpsc::Sender<Value>, mpsc::Receiver<Value>),
) -> JoinHandle<anyhow::Result<ConnectOutcome>> {
    let gateway = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move {
        let home = tempfile::tempdir()?;
        let config_path = home.path().join("config.json");
        ConfigStore::load_from(config_path.clone())?.save()?;
        let http = reqwest::Client::builder().no_proxy().build()?;
        let auth = Arc::new(AuthManager::new(gateway.clone(), http.clone()));
        auth.cache_access_token("test-session".to_owned(), now_ms() + 3_600_000)
            .await;
        let (terminal_tx, mut terminal_rx) = terminals;
        connect_once(
            &gateway,
            "dev_1",
            &[],
            config_path.clone(),
            ChatgptService::new(&config_path, true)?,
            auth.clone(),
            ApiClient::new(&gateway, http, auth)?,
            Arc::new(ToolEngine::with_limits(None)?),
            Arc::new(WorkspaceEngine::new()),
            Arc::new(McpManager::load(&config_path, &[])),
            Lifecycle::default(),
            stop,
            true,
            &ConnectMode::Local,
            InFlight::default(),
            terminal_tx,
            &mut terminal_rx,
            Arc::new(AtomicBool::new(false)),
            None,
        )
        .await
    })
}

async fn stopped(connection: JoinHandle<anyhow::Result<ConnectOutcome>>) {
    let outcome = timeout(PATIENCE, connection)
        .await
        .expect("the stop ends the connection")
        .expect("no panic");
    assert!(matches!(outcome, Ok(ConnectOutcome::Stopped)));
}

#[tokio::test]
async fn a_stop_ends_a_dial_that_nobody_answers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let stop = CancellationToken::new();
    let connection = connect(&listener, stop.clone(), mpsc::channel(1));
    let _silent = listener.accept().await.expect("the dial");
    stop.cancel();
    stopped(connection).await;
}

/// A connection whose relay said hello and then stopped reading, with more to
/// write than everything between the two can hold.
struct Full {
    connection: JoinHandle<anyhow::Result<ConnectOutcome>>,
    relay: WebSocketStream<TcpStream>,
    _filling: AbortOnDropHandle<()>,
}

async fn full(stop: CancellationToken) -> Full {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
    let (terminal_tx, terminal_rx) = mpsc::channel(1);
    let connection = connect(&listener, stop, (terminal_tx.clone(), terminal_rx));
    let (stream, _) = listener.accept().await.expect("the dial");
    let mut relay = tokio_tungstenite::accept_async(stream)
        .await
        .expect("a websocket");
    let hello = relay.next().await.expect("a frame").expect("the hello");
    assert!(hello.to_text().expect("text").contains(r#""type":"hello""#));

    let output = json!({ "type": "terminal.output", "data": "x".repeat(900_000) });
    let (full, filled) = oneshot::channel();
    let filling = tokio::spawn(async move {
        while timeout(Duration::from_millis(100), terminal_tx.send(output.clone()))
            .await
            .is_ok_and(|sent| sent.is_ok())
        {}
        let _ = full.send(());
        terminal_tx.closed().await;
    });
    timeout(PATIENCE, filled)
        .await
        .expect("a connection that is full")
        .expect("the filling");
    Full {
        connection,
        relay,
        _filling: AbortOnDropHandle::new(filling),
    }
}

#[tokio::test]
async fn a_frame_that_cannot_leave_does_not_hold_up_those_that_come_in() {
    let mut full = full(CancellationToken::new()).await;
    let shutdown = json!({ "type": "shutdown", "reason": "The machine was revoked." });
    full.relay
        .send(Message::Text(shutdown.to_string().into()))
        .await
        .expect("sent");
    let outcome = timeout(PATIENCE, full.connection)
        .await
        .expect("the shutdown is read")
        .expect("no panic");
    let Ok(ConnectOutcome::Rejected(reason)) = outcome else {
        panic!("a shutdown ends the connection for good");
    };
    assert_eq!(reason, "The machine was revoked.");
}

#[tokio::test]
async fn a_frame_that_cannot_leave_does_not_hold_up_a_stop() {
    let stop = CancellationToken::new();
    let full = full(stop.clone()).await;
    stop.cancel();
    stopped(full.connection).await;
}
