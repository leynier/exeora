//! The socket to the relay: dialling it, and writing to it without waiting.
//!
//! A write to a slow path can take minutes, and one to a dead path takes as
//! long as TCP goes on trying, a quarter of an hour. Nothing that has to look
//! at the clock, at a stop or at the frames that come in may wait for that.
//! So the frames wait here, and `Relay::next` moves them on whenever the
//! connection loop asks what happened.
//!
//! What tells a dead path from a slow one is progress, never the time a frame
//! takes. Progress is an answer to a heartbeat, or a piece of a frame: one
//! that came in, or one that went out after the socket had been full, which
//! is room only the other side's acknowledgements make.

use crate::protocol::HEARTBEAT_TIMEOUT_MS;
use futures_util::{SinkExt, StreamExt};
use std::{
    collections::VecDeque,
    future::poll_fn,
    io::{Error as IoError, ErrorKind, IoSlice, Result as IoResult},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpStream, lookup_host},
    time::Instant,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    tungstenite::{
        Error as WebSocketError, Message, handshake::client::Request, protocol::WebSocketConfig,
    },
};

/// How long the relay may say nothing at all while it is being dialled: one
/// address to the connection, or the connection to the next piece of its TLS
/// and HTTP answers. By then the system has asked an address for a connection
/// at least four times. Nothing is lost with a dial, which is made again.
const DIAL_SILENCE: Duration = Duration::from_secs(30);

/// How long a goodbye may take. A path that is alive takes it at once, and a
/// person who pressed Ctrl-C does not wait for one that is not.
const CLOSE_LIMIT: Duration = Duration::from_secs(1);

/// Results that may wait for the socket, in bytes. Past this no more frames
/// are read, so no more work is taken on, until the relay has taken some.
const QUEUE_LIMIT: usize = 4 * 1024 * 1024;

/// An answer up to this size may go before larger ones that still wait.
const SMALL_RESULT: usize = 64 * 1024;

/// How much may go before a large answer that waits, in bytes, so that small
/// ones that never end do not keep it here.
const AHEAD_LIMIT: usize = 128 * 1024;

/// How much the system may hold that it has not sent yet. Its own limit is
/// megabytes, and a heartbeat would wait behind all of them.
#[cfg(target_os = "linux")]
const UNSENT_LIMIT: libc::c_int = 128 * 1024;

/// The bytes that went through a connection.
#[derive(Default)]
struct Moved {
    received: AtomicU64,
    sent: AtomicU64,
}

/// A connection that counts what it moves, under TLS, so that a piece of a
/// frame counts and not only a whole one.
pub(crate) struct Counted<S> {
    inner: S,
    moved: Arc<Moved>,
}

impl<S> Counted<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            moved: Arc::default(),
        }
    }

    fn sent(&self, written: Poll<IoResult<usize>>) -> Poll<IoResult<usize>> {
        if let Poll::Ready(Ok(count)) = &written {
            self.moved.sent.fetch_add(*count as u64, Ordering::Relaxed);
        }
        written
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Counted<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<IoResult<()>> {
        let before = buf.filled().len();
        let read = Pin::new(&mut self.inner).poll_read(cx, buf);
        let count = buf.filled().len() - before;
        self.moved
            .received
            .fetch_add(count as u64, Ordering::Relaxed);
        read
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Counted<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<IoResult<usize>> {
        let written = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.sent(written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<IoResult<usize>> {
        let written = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.sent(written)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

type Socket<S> = WebSocketStream<MaybeTlsStream<Counted<S>>>;

/// Connects to the relay. One that goes silent is an error.
pub(crate) async fn dial(
    request: Request,
    config: WebSocketConfig,
) -> Result<Relay<TcpStream>, WebSocketError> {
    let uri = request.uri();
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        });
    let host = uri.host().unwrap_or_default().trim_matches(['[', ']']);
    let addresses = lookup_host((host, port)).await?;
    let tcp = reach(addresses, TcpStream::connect).await?;
    #[cfg(target_os = "linux")]
    limit_unsent(&tcp);
    handshake(request, tcp, config).await
}

/// The first address that answers. Each has a limit of its own: one that
/// drops everything must not use up the time of the next.
async fn reach<A, S, F>(addresses: impl Iterator<Item = A>, connect: impl Fn(A) -> F) -> IoResult<S>
where
    F: Future<Output = IoResult<S>>,
{
    let mut last = None;
    for address in addresses {
        match tokio::time::timeout(DIAL_SILENCE, connect(address)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(error)) => last = Some(error),
            Err(_) => last = Some(silent()),
        }
    }
    Err(last.unwrap_or_else(|| {
        IoError::new(ErrorKind::InvalidInput, "could not resolve to any address")
    }))
}

fn silent() -> IoError {
    IoError::new(ErrorKind::TimedOut, "the relay did not answer in time")
}

async fn handshake<S>(
    request: Request,
    stream: S,
    config: WebSocketConfig,
) -> Result<Relay<S>, WebSocketError>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let stream = Counted::new(stream);
    let moved = stream.moved.clone();
    let shaking = client_async_tls_with_config(request, stream, Some(config), None);
    tokio::pin!(shaking);
    let mut heard = 0;
    loop {
        tokio::select! {
            shaken = &mut shaking => return Ok(Relay::new(shaken?.0, moved)),
            _ = tokio::time::sleep(DIAL_SILENCE) => {
                let received = moved.received.load(Ordering::Relaxed);
                if received == heard {
                    return Err(silent().into());
                }
                heard = received;
            }
        }
    }
}

/// Best effort: without it the system holds more, and nothing else changes.
#[cfg(target_os = "linux")]
fn limit_unsent(tcp: &TcpStream) {
    use std::os::fd::AsRawFd;
    let limit = UNSENT_LIMIT;
    // SAFETY: the descriptor is open for as long as `tcp` is borrowed, and
    // the value is a `c_int` with its own size.
    unsafe {
        libc::setsockopt(
            tcp.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            (&raw const limit).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// What `Relay::next` has to tell.
pub(crate) enum Event {
    /// A frame is out, so there may be room for another.
    Sent,
    Received(Message),
    Ended,
}

/// A frame that waits for its turn.
struct Waiting {
    frame: String,
    /// A large answer: a small one may go before it.
    gives_way: bool,
}

/// The connection, and the frames that wait for it.
pub(crate) struct Relay<S> {
    socket: Socket<S>,
    moved: Arc<Moved>,
    /// What `moved` said at the last look.
    received: u64,
    sent: u64,
    /// A frame was handed to the socket and is not all out.
    writing: bool,
    /// It did not fit, so what goes out from here on is progress.
    full: bool,
    /// The last thing done was a write, so a read is next.
    wrote: bool,
    /// Frames about the connection itself, which go before any other. A kind
    /// waits at most once.
    control: VecDeque<(&'static str, String)>,
    results: VecDeque<Waiting>,
    results_bytes: usize,
    /// What went before the large answer that waits first.
    ahead: usize,
    /// One frame of a terminal. The rest wait in the terminals' own channel,
    /// which is what holds back a shell that prints too much.
    terminal: Option<String>,
    terminal_next: bool,
    /// Monotonic on purpose: a wall clock that jumps after a pause must not
    /// read as silence, and one that stands still must not hide it.
    progress: Instant,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Relay<S> {
    fn new(socket: Socket<S>, moved: Arc<Moved>) -> Self {
        Self {
            socket,
            received: moved.received.load(Ordering::Relaxed),
            sent: moved.sent.load(Ordering::Relaxed),
            moved,
            writing: false,
            full: false,
            wrote: false,
            control: VecDeque::new(),
            results: VecDeque::new(),
            results_bytes: 0,
            ahead: 0,
            terminal: None,
            terminal_next: false,
            progress: Instant::now(),
        }
    }

    /// Queues a frame about the connection. One of the same kind that still
    /// waits says the same, so there is no second.
    pub(crate) fn send_control(&mut self, kind: &'static str, frame: String) {
        if !self.control.iter().any(|(waiting, _)| *waiting == kind) {
            self.control.push_back((kind, frame));
        }
    }

    /// Queues a frame that goes after every one queued before it.
    pub(crate) fn send_in_order(&mut self, frame: String) {
        self.queue(self.results.len(), frame, false);
    }

    /// Queues the answer to a call. It says which call it is for, so answers
    /// need no order among themselves, and a small one does not wait for the
    /// large ones at the end of the queue. It never goes before anything else.
    pub(crate) fn send_result(&mut self, frame: String) {
        let small = frame.len() <= SMALL_RESULT;
        let end = self.results.len();
        let mut at = end;
        if small && self.ahead + frame.len() <= AHEAD_LIMIT {
            let last = self.results.iter().rposition(|other| !other.gives_way);
            at = last.map_or(0, |last| last + 1);
        }
        if at < end {
            self.ahead += frame.len();
        }
        self.queue(at, frame, !small);
    }

    fn queue(&mut self, at: usize, frame: String, gives_way: bool) {
        self.results_bytes += frame.len();
        self.results.insert(at, Waiting { frame, gives_way });
    }

    /// Whether another result may be queued.
    pub(crate) fn has_room(&self) -> bool {
        self.results_bytes < QUEUE_LIMIT
    }

    pub(crate) fn send_terminal(&mut self, frame: String) {
        debug_assert!(self.terminal.is_none());
        self.terminal = Some(frame);
    }

    /// Whether the frame of a terminal may be handed over.
    pub(crate) fn has_terminal_room(&self) -> bool {
        self.terminal.is_none()
    }

    /// Whether a frame waits for the other side to make room.
    pub(crate) fn is_writing(&self) -> bool {
        self.writing
    }

    /// The relay answered.
    pub(crate) fn heard(&mut self) {
        self.progress = Instant::now();
    }

    /// Whether there was no progress for longer than a live path ever needs.
    /// TCP doubles the time between its tries, so after an outage it can take
    /// as long again to find that the path is back. Ninety seconds leave room
    /// for outages of about forty, and the slowest link moves a segment in a
    /// fraction of them.
    ///
    /// Whole milliseconds on purpose. An answer comes just after a heartbeat,
    /// and the third one after it must not be the last because its timer ran
    /// a fraction late.
    pub(crate) fn is_silent(&self) -> bool {
        self.progress.elapsed().as_millis() as u64 > HEARTBEAT_TIMEOUT_MS
    }

    /// Says goodbye, if the path takes it in time.
    pub(crate) async fn close(&mut self) {
        let _ = tokio::time::timeout(CLOSE_LIMIT, self.socket.close(None)).await;
    }

    /// Writes what waits and reads what comes. Safe to drop at any point: a
    /// frame half written goes on with the next call.
    pub(crate) async fn next(&mut self) -> Result<Event, WebSocketError> {
        poll_fn(|cx| self.poll(cx)).await
    }

    /// Writes and reads take turns, so that a shell that never stops printing
    /// cannot keep the key that stops it from being read.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Result<Event, WebSocketError>> {
        if self.wrote {
            self.wrote = false;
            if let Poll::Ready(event) = self.poll_read(cx) {
                return Poll::Ready(event);
            }
            return self.poll_write(cx);
        }
        if let Poll::Ready(event) = self.poll_write(cx) {
            return Poll::Ready(event);
        }
        self.poll_read(cx)
    }

    fn poll_write(&mut self, cx: &mut Context<'_>) -> Poll<Result<Event, WebSocketError>> {
        if !self.writing {
            // The frame before it was flushed, so the socket takes this one
            // whole, into a buffer of its own if need be.
            let Some(frame) = self.take() else {
                return Poll::Pending;
            };
            self.socket.start_send_unpin(Message::Text(frame.into()))?;
            self.writing = true;
        }
        let flushed = self.socket.poll_flush_unpin(cx);
        let sent = self.moved.sent.load(Ordering::Relaxed);
        let full = flushed.is_pending();
        // The wait for room starts when there is none, not at the last answer.
        if full != self.full || (full && sent != self.sent) {
            self.progress = Instant::now();
        }
        self.sent = sent;
        self.full = full;
        self.writing = full;
        flushed.map(|flushed| {
            self.wrote = true;
            flushed.map(|()| Event::Sent)
        })
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Result<Event, WebSocketError>> {
        if !self.has_room() {
            return Poll::Pending;
        }
        let message = self.socket.poll_next_unpin(cx);
        let received = self.moved.received.load(Ordering::Relaxed);
        if message.is_pending() && received != self.received {
            self.progress = Instant::now();
        }
        self.received = received;
        message.map(|message| message.map_or(Ok(Event::Ended), |frame| frame.map(Event::Received)))
    }

    /// The next frame to write. Results and terminals take turns.
    fn take(&mut self) -> Option<String> {
        if let Some((_, frame)) = self.control.pop_front() {
            return Some(frame);
        }
        if self.terminal_next || self.results.is_empty() {
            self.terminal_next = false;
            if let Some(frame) = self.terminal.take() {
                return Some(frame);
            }
        }
        let Waiting { frame, gives_way } = self.results.pop_front()?;
        self.results_bytes -= frame.len();
        if gives_way {
            self.ahead = 0;
        }
        self.terminal_next = true;
        Some(frame)
    }
}

#[cfg(test)]
mod tests;
