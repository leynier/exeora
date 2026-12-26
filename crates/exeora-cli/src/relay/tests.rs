use super::{
    AHEAD_LIMIT, CLOSE_LIMIT, Counted, DIAL_SILENCE, Event, QUEUE_LIMIT, Relay, SMALL_RESULT,
    handshake, reach, silent,
};
use futures_util::{SinkExt, StreamExt};
use std::{io::ErrorKind, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex},
    time::{Instant, advance, sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{
        Error as WebSocketError, Message,
        client::IntoClientRequest,
        protocol::{Role, WebSocketConfig},
    },
};

/// The clock of these tests is tokio's own and stands still while anything
/// can run, so minutes pass in no time and a slow machine changes nothing.
const MINUTE: Duration = Duration::from_secs(60);

/// A relay over a path that holds `room` bytes, and the other end of it.
async fn relay(room: usize) -> (Relay<DuplexStream>, DuplexStream) {
    let (near, far) = duplex(room);
    let stream = Counted::new(near);
    let moved = stream.moved.clone();
    let socket =
        WebSocketStream::from_raw_socket(MaybeTlsStream::Plain(stream), Role::Client, None).await;
    (Relay::new(socket, moved), far)
}

async fn server(far: DuplexStream) -> WebSocketStream<DuplexStream> {
    WebSocketStream::from_raw_socket(far, Role::Server, None).await
}

/// Runs the connection for a while, as the loop does, and says whether it was
/// ever silent for too long. The loop looks once a second.
async fn silent_within(relay: &mut Relay<DuplexStream>, time: Duration) -> bool {
    let end = Instant::now() + time;
    while Instant::now() < end {
        let _ = timeout(Duration::from_secs(1), relay.next()).await;
        if relay.is_silent() {
            return true;
        }
    }
    false
}

#[tokio::test(start_paused = true)]
async fn a_relay_that_takes_nothing_is_noticed_after_ninety_seconds() {
    let (mut relay, _far) = relay(1024).await;
    // At rest for a while first: the wait for room has a clock of its own.
    sleep(Duration::from_secs(80)).await;
    relay.send_result("x".repeat(100_000));
    assert!(!silent_within(&mut relay, Duration::from_secs(89)).await);
    assert!(relay.is_writing());
    assert!(silent_within(&mut relay, Duration::from_secs(5)).await);
}

#[tokio::test(start_paused = true)]
async fn a_relay_that_takes_a_little_is_never_silent() {
    let (mut relay, mut far) = relay(1024).await;
    relay.send_result("x".repeat(20_000));
    let reading = tokio::spawn(async move {
        let mut piece = [0; 500];
        loop {
            sleep(MINUTE).await;
            far.read_exact(&mut piece).await.expect("a piece");
        }
    });
    assert!(!silent_within(&mut relay, 30 * MINUTE).await);
    assert!(relay.is_writing());
    reading.abort();
}

#[tokio::test(start_paused = true)]
async fn a_frame_that_comes_in_slowly_is_progress_and_a_ping_is_not() {
    let (mut relay, mut far) = relay(1024).await;
    // The head of a text frame of 1,000 bytes, then a piece a minute.
    far.write_all(&[0x81, 126, 0x03, 0xe8]).await.expect("head");
    let writing = tokio::spawn(async move {
        for _ in 0..10 {
            sleep(MINUTE).await;
            far.write_all(&[b'x'; 90]).await.expect("a piece");
        }
        far
    });
    assert!(!silent_within(&mut relay, 10 * MINUTE).await);
    let mut far = writing.await.expect("the pieces");
    far.write_all(&[b'x'; 100]).await.expect("the rest");
    let Ok(Event::Received(Message::Text(text))) = relay.next().await else {
        panic!("the frame");
    };
    assert_eq!(text.len(), 1_000);

    // A proxy can ping for a relay that is long gone.
    let pinging = tokio::spawn(async move {
        loop {
            far.write_all(&[0x89, 0]).await.expect("a ping");
            sleep(Duration::from_secs(20)).await;
        }
    });
    assert!(silent_within(&mut relay, 3 * MINUTE).await);
    pinging.abort();
}

#[tokio::test(start_paused = true)]
async fn frames_that_only_leave_are_not_progress() {
    let (mut relay, _far) = relay(1024 * 1024).await;
    for _ in 0..3 {
        assert!(!relay.is_silent());
        relay.send_control("heartbeat", "beat".to_owned());
        assert!(matches!(relay.next().await, Ok(Event::Sent)));
        advance(Duration::from_secs(30)).await;
    }
    // The timer of the last heartbeat may run a little late.
    advance(Duration::from_micros(900)).await;
    assert!(!relay.is_silent());
    advance(Duration::from_micros(100)).await;
    assert!(relay.is_silent());
    relay.heard();
    assert!(!relay.is_silent());
}

#[tokio::test(start_paused = true)]
async fn every_frame_arrives_once_in_order_and_heartbeats_do_not_wait_for_them() {
    let (mut relay, far) = relay(4096).await;
    let mut far = server(far).await;
    let results: Vec<String> = (0..40)
        .map(|index| format!("{index}:{}é", "r".repeat(index * 997)))
        .collect();
    relay.send_control("hello", "hello".to_owned());
    for result in &results {
        relay.send_result(result.clone());
    }
    relay.send_terminal("terminal".to_owned());
    let reading = tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Some(Ok(message)) = far.next().await {
            if let Message::Text(text) = message {
                frames.push(text.to_string());
            }
        }
        frames
    });
    let mut sent = 0;
    while sent < results.len() + 3 {
        // Dropped while a frame is half out, as `select!` does all the time.
        if let Ok(event) = timeout(Duration::ZERO, relay.next()).await {
            assert!(matches!(event, Ok(Event::Sent)));
            sent += 1;
            if sent == 5 {
                relay.send_control("heartbeat", "beat".to_owned());
                relay.send_control("heartbeat", "beat".to_owned());
            }
        }
        tokio::task::yield_now().await;
    }
    relay.close().await;
    drop(relay);
    let mut frames = reading.await.expect("the frames");
    assert_eq!(frames[0], "hello");
    let beat = frames.iter().position(|frame| frame == "beat");
    assert!(beat.is_some_and(|at| at < 12), "{beat:?}");
    let terminal = frames.iter().position(|frame| frame == "terminal");
    assert!(terminal.is_some_and(|at| at < 5), "{terminal:?}");
    frames.retain(|frame| !["hello", "beat", "terminal"].contains(&frame.as_str()));
    assert_eq!(frames, results);
}

/// The first character of each frame, in the order in which they leave.
fn order(relay: &mut Relay<DuplexStream>) -> String {
    let mut order = String::new();
    while let Some(frame) = relay.take() {
        order.push_str(&frame[..1]);
    }
    assert_eq!(relay.results_bytes, 0);
    order
}

#[tokio::test(start_paused = true)]
async fn a_small_answer_goes_before_large_ones_and_nothing_else() {
    let (mut relay, _far) = relay(1024).await;
    let large = |name: &str| name.repeat(SMALL_RESULT + 1);
    relay.send_result(large("A"));
    relay.send_result(large("B"));
    relay.send_result("c".to_owned());
    relay.send_result("d".to_owned());
    // The states of a script and the catalogs keep their place, large or not.
    relay.send_in_order(large("E"));
    relay.send_result(large("F"));
    relay.send_result("g".to_owned());
    relay.send_in_order("h".to_owned());
    relay.send_result("i".to_owned());
    assert_eq!(order(&mut relay), "cdABEgFhi");
}

#[tokio::test(start_paused = true)]
async fn small_answers_that_never_end_do_not_keep_a_large_one() {
    let (mut relay, _far) = relay(1024).await;
    relay.send_result("L".repeat(SMALL_RESULT + 1));
    let small = "s".repeat(1024);
    let before = AHEAD_LIMIT / small.len();
    for turn in 0..before {
        relay.send_result(small.clone());
        assert_eq!(relay.take().as_deref(), Some(small.as_str()), "{turn}");
    }
    // Enough went before it: from here on they wait for it.
    relay.send_result(small.clone());
    relay.send_result("L".repeat(SMALL_RESULT + 1));
    assert_eq!(
        relay.take().map(|frame| frame.len()),
        Some(SMALL_RESULT + 1)
    );
    // And go before the next one again.
    relay.send_result(small.clone());
    assert_eq!(order(&mut relay), "ssL");
}

#[tokio::test(start_paused = true)]
async fn what_a_terminal_prints_keeps_its_order_among_answers_of_any_size() {
    let (mut relay, far) = relay(4096).await;
    let mut far = server(far).await;
    let reading = tokio::spawn(async move {
        let mut frames = Vec::new();
        while let Some(Ok(Message::Text(text))) = far.next().await {
            frames.push(text[..text.len().min(8)].to_owned());
        }
        frames
    });
    let (mut printed, mut sent) = (0, 0);
    while sent < 60 {
        if printed < 30 && relay.has_terminal_room() {
            relay.send_terminal(format!("t{printed:02}"));
            let size = if printed % 3 == 0 {
                SMALL_RESULT + 1
            } else {
                10
            };
            relay.send_result("r".repeat(size));
            printed += 1;
        }
        assert!(matches!(relay.next().await, Ok(Event::Sent)));
        sent += 1;
    }
    relay.close().await;
    let frames = reading.await.expect("the frames");
    let of_terminal: Vec<_> = frames
        .iter()
        .filter(|frame| frame.starts_with('t'))
        .collect();
    let expected: Vec<_> = (0..30).map(|line| format!("t{line:02}")).collect();
    assert_eq!(of_terminal, expected.iter().collect::<Vec<_>>());
    assert_eq!(frames.len(), 60);
}

/// The time a small answer takes on a path of 64 kB a second, behind five
/// large ones, of which one is on its way.
#[tokio::test(start_paused = true)]
async fn on_a_slow_path_a_small_answer_waits_for_one_large_one_at_most() {
    let (mut relay, mut far) = relay(1024).await;
    for _ in 0..5 {
        relay.send_result("x".repeat(640_000));
    }
    let reading = tokio::spawn(async move {
        let mut piece = [0; 6_400];
        while far.read_exact(&mut piece).await.is_ok() {
            sleep(Duration::from_millis(100)).await;
        }
    });
    let _ = timeout(Duration::from_secs(1), relay.next()).await;
    let started = Instant::now();
    relay.send_result("small".to_owned());
    while relay.results.iter().any(|waiting| waiting.frame == "small") || relay.results.len() == 5 {
        assert!(matches!(relay.next().await, Ok(Event::Sent)));
        assert!(!relay.is_silent());
    }
    assert!(
        started.elapsed() < Duration::from_secs(11),
        "{:?}",
        started.elapsed()
    );
    reading.abort();
}

#[tokio::test(start_paused = true)]
async fn a_full_queue_stops_the_reading_until_there_is_room() {
    let (mut relay, far) = relay(4096).await;
    let mut far = server(far).await;
    let piece = "x".repeat(QUEUE_LIMIT / 4);
    for _ in 0..4 {
        assert!(relay.has_room());
        relay.send_result(piece.clone());
    }
    assert!(!relay.has_room());
    far.send(Message::Text("more work".into()))
        .await
        .expect("sent");
    // One frame leaves the queue for the socket, which makes room for it.
    relay.send_result(piece.clone());
    let read = timeout(MINUTE, relay.next()).await;
    assert!(read.is_err(), "nothing is read while the queue is full");
    let draining = tokio::spawn(async move { while far.next().await.is_some() {} });
    let mut read = false;
    while !read {
        read = matches!(relay.next().await, Ok(Event::Received(_)));
    }
    assert!(relay.has_room());
    draining.abort();
}

#[tokio::test(start_paused = true)]
async fn a_shell_that_never_stops_printing_does_not_hold_back_what_comes_in() {
    let (mut relay, far) = relay(1024 * 1024).await;
    let mut far = server(far).await;
    far.send(Message::Text("ctrl-c".into()))
        .await
        .expect("sent");
    for _ in 0..3 {
        if relay.has_terminal_room() {
            relay.send_terminal("y".to_owned());
        }
        if matches!(relay.next().await, Ok(Event::Received(_))) {
            return;
        }
    }
    panic!("the key was never read");
}

#[tokio::test(start_paused = true)]
async fn a_goodbye_is_said_on_a_live_path_and_given_up_on_a_dead_one() {
    let (mut near, far) = relay(1024).await;
    let started = Instant::now();
    near.send_result("x".repeat(100_000));
    let _ = timeout(Duration::ZERO, near.next()).await;
    near.close().await;
    assert_eq!(started.elapsed(), CLOSE_LIMIT);
    drop((near, far));

    let (mut near, far) = relay(1024).await;
    let mut far = server(far).await;
    near.send_result("x".repeat(100_000));
    let _ = timeout(Duration::ZERO, near.next()).await;
    let reading = tokio::spawn(async move {
        let first = far.next().await;
        (first, far.next().await)
    });
    near.close().await;
    let (first, second) = reading.await.expect("both frames");
    assert!(matches!(first, Some(Ok(Message::Text(text))) if text.len() == 100_000));
    assert!(matches!(second, Some(Ok(Message::Close(_)))));
}

#[tokio::test(start_paused = true)]
async fn a_dial_ends_when_the_relay_goes_silent_and_not_before() {
    let request = || "ws://relay.test/".into_client_request().expect("a request");
    let started = Instant::now();
    let (near, _far) = duplex(4096);
    let Err(WebSocketError::Io(error)) =
        handshake(request(), near, WebSocketConfig::default()).await
    else {
        panic!("a relay that never answers is an error");
    };
    assert_eq!(error.kind(), ErrorKind::TimedOut);
    assert_eq!(started.elapsed(), DIAL_SILENCE);

    // An answer that takes minutes but keeps coming is waited for.
    let started = Instant::now();
    let (near, mut far) = duplex(4096);
    tokio::spawn(async move {
        for piece in [
            "HTTP/1.1 401 ",
            "Unauthorized\r\n",
            "content-length: 0\r\n",
            "\r\n",
        ] {
            sleep(Duration::from_secs(25)).await;
            far.write_all(piece.as_bytes()).await.expect("a piece");
        }
        sleep(MINUTE).await;
    });
    let Err(WebSocketError::Http(response)) =
        handshake(request(), near, WebSocketConfig::default()).await
    else {
        panic!("the refusal is what the dial says");
    };
    assert_eq!(response.status(), 401);
    assert_eq!(started.elapsed(), Duration::from_secs(100));
}

#[tokio::test(start_paused = true)]
async fn an_address_that_drops_everything_does_not_use_up_the_time_of_the_next() {
    let connect = |address: u8| async move {
        match address {
            0 => std::future::pending().await,
            1 => Err(ErrorKind::ConnectionRefused.into()),
            _ => Ok(address),
        }
    };
    let started = Instant::now();
    assert_eq!(reach([0, 1, 2, 3].into_iter(), connect).await.ok(), Some(2));
    assert_eq!(started.elapsed(), DIAL_SILENCE);
    let error = reach([1, 0].into_iter(), connect).await.expect_err("none");
    assert_eq!(error.to_string(), silent().to_string());
}
