//! The sessions with upstream servers: one per server and place, made when a
//! call needs it and made again when it is gone.

use super::{bounded, transport::McpClient};
use anyhow::{Result, anyhow, bail};
use rmcp::{
    ServiceError,
    model::{ClientRequest, ErrorCode, PingRequest},
    transport::streamable_http_client::StreamableHttpError,
};
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    path::PathBuf,
    sync::{Arc, Mutex as SyncMutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// What the first call hears after a server ended between two calls.
const ENDED: &str = "the server ended after an earlier call, and what it kept in memory is gone. \
    This call was not made. The next one starts the server again";
/// How long a server has to answer whether it refuses the session.
const CHECK_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(5)
};
/// A server that comes up and ends is started at most this often in
/// `START_WINDOW`, in one directory, so one that never stays is not started
/// over and over.
const MAX_STARTS: usize = 3;
const START_WINDOW: Duration = Duration::from_secs(30);

/// A stdio server runs in the directory it serves, so each workspace gets its
/// own process. An HTTP server has no working directory, so one session per
/// project and server is enough, whatever workspace the call names.
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct ClientKey {
    pub project_id: String,
    pub server: String,
    /// Where the process runs. `None` for a server that is not a process.
    pub root: Option<PathBuf>,
}

#[derive(Default)]
struct Session {
    held: SyncMutex<Option<Held>>,
    /// Held while connecting, so callers that come together share one start.
    starts: Mutex<Starts>,
}

struct Held {
    client: Arc<McpClient>,
    is_process: bool,
    /// A call was made on it since anybody was told that it is gone, so the
    /// server may keep something in memory that callers count on.
    called: bool,
    /// How an HTTP server answered the last call instead of with a result.
    /// Before the next one it is asked whether it means the session.
    refusal: Option<Refusal>,
}

#[derive(Clone)]
struct Refusal {
    said: String,
    /// Nobody was there, so whoever is there now may be a new server.
    unreachable: bool,
}

impl Refusal {
    fn of(error: &ServiceError) -> Option<Self> {
        match error {
            ServiceError::McpError(error) => Some(Self {
                said: format!("{} {}", error.code.0, error.message),
                unreachable: false,
            }),
            ServiceError::TransportSend(send) => Some(Self {
                said: send.error.to_string(),
                unreachable: matches!(
                    send.error.downcast_ref(),
                    Some(StreamableHttpError::<reqwest::Error>::Client(error)) if error.is_connect()
                ),
            }),
            _ => None,
        }
    }
}

/// What a call finds.
enum Found {
    Nothing,
    Usable(Arc<McpClient>),
    InDoubt(Arc<McpClient>, Refusal),
    /// It ended, and nobody was told that what it kept is gone.
    Ended,
}

#[derive(Default)]
struct Starts {
    recent: VecDeque<Instant>,
    failed: Option<(Instant, String)>,
}

impl Starts {
    /// Says why there is no start now, if there is none. Only a server that
    /// came up and ended counts: one that never came up is tried by each call,
    /// so whoever repairs it does not wait.
    fn check(&mut self, now: Instant) -> Result<()> {
        while self
            .recent
            .front()
            .is_some_and(|start| now.duration_since(*start) >= START_WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.len() >= MAX_STARTS {
            let wait = START_WINDOW.saturating_sub(now.duration_since(self.recent[0]));
            bail!(
                "it was started {MAX_STARTS} times in the last {} seconds and did not stay up. It can be started again in {} seconds",
                START_WINDOW.as_secs(),
                wait.as_millis().div_ceil(1000)
            );
        }
        Ok(())
    }
}

impl Session {
    fn held(&self) -> MutexGuard<'_, Option<Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn trust(&self, client: &Arc<McpClient>) {
        if let Some(held) = self.held().as_mut()
            && Arc::ptr_eq(&held.client, client)
        {
            held.refusal = None;
        }
    }

    /// `is_closed` says only that this side ended the session. That the other
    /// one did shows in the transport, for a process. That an HTTP server did
    /// shows when it refuses a call, and until then nobody asks: that would
    /// cost every call after a pause a round trip.
    fn find(&self) -> Found {
        let mut held = self.held();
        let Some(current) = held.as_ref() else {
            return Found::Nothing;
        };
        let client = current.client.clone();
        if client.is_closed() || client.is_transport_closed() {
            let untold = current.called;
            *held = None;
            return if untold { Found::Ended } else { Found::Nothing };
        }
        match &current.refusal {
            Some(refusal) => Found::InDoubt(client, refusal.clone()),
            None => Found::Usable(client),
        }
    }
}

/// Whether an HTTP server refuses the session, and not only what a call asked
/// for: then it refuses a `ping` in the same words. Anything else leaves the
/// session as it is, silence too, because a new one would lose what the server
/// keeps for the old one.
async fn refuses(client: &McpClient, refusal: &Refusal) -> bool {
    let ping = client.send_request(ClientRequest::PingRequest(PingRequest::default()));
    let Ok(Err(error)) = tokio::time::timeout(CHECK_TIMEOUT, ping).await else {
        return false;
    };
    if matches!(&error, ServiceError::McpError(error) if error.code == ErrorCode::METHOD_NOT_FOUND)
    {
        return false;
    }
    refusal.unreachable || Refusal::of(&error).is_some_and(|other| other.said == refusal.said)
}

#[derive(Default)]
pub struct Sessions {
    all: SyncMutex<HashMap<ClientKey, Arc<Session>>>,
}

impl Sessions {
    fn all(&self) -> MutexGuard<'_, HashMap<ClientKey, Arc<Session>>> {
        self.all.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session for `key`, connected with `connect` when there is none
    /// that works.
    ///
    /// Only callers of the same server wait for that: one that takes twenty
    /// seconds to start must not hold up calls to every other one.
    pub async fn get<F>(
        &self,
        key: ClientKey,
        connect: impl FnOnce() -> F,
    ) -> Result<Arc<McpClient>>
    where
        F: Future<Output = Result<McpClient>>,
    {
        let is_process = key.root.is_some();
        let session = self.all().entry(key).or_default().clone();
        // Whoever finds that it ended is told, and nothing is started for them.
        // A new server knows nothing of what came before, and this call may
        // count on it.
        match session.find() {
            Found::Usable(client) => return Ok(client),
            Found::Ended => bail!("{ENDED}"),
            Found::Nothing | Found::InDoubt(..) => {}
        }
        let asked = Instant::now();
        let mut starts = session.starts.lock().await;
        let refused = match session.find() {
            Found::Usable(client) => return Ok(client),
            Found::Ended => bail!("{ENDED}"),
            Found::Nothing => None,
            Found::InDoubt(client, refusal) => {
                if !refuses(&client, &refusal).await {
                    session.trust(&client);
                    return Ok(client);
                }
                Some(client)
            }
        };
        // The start this call waited for is the one it would have made.
        if let Some((at, error)) = &starts.failed
            && *at >= asked
        {
            return Err(anyhow!("{error}"));
        }
        let begun = Instant::now();
        if is_process {
            starts.check(begun)?;
        }
        match (bounded(CONNECT_TIMEOUT, connect()).await, refused) {
            (Ok(client), _) => {
                let client = Arc::new(client);
                if is_process {
                    starts.recent.push_back(begun);
                }
                starts.failed = None;
                // Calls that still wait on the old one keep it until they end.
                *session.held() = Some(Held {
                    client: client.clone(),
                    is_process,
                    called: false,
                    refusal: None,
                });
                Ok(client)
            }
            // There is no better one, so the call finds out for itself.
            (Err(_), Some(client)) => Ok(client),
            (Err(error), None) => {
                starts.failed = Some((Instant::now(), format!("{error:#}")));
                Err(error)
            }
        }
    }

    #[cfg(all(test, unix))]
    pub fn live(&self) -> usize {
        self.all()
            .values()
            .filter(|session| {
                let held = session.held();
                held.as_ref()
                    .is_some_and(|held| !held.client.is_transport_closed())
            })
            .count()
    }

    fn holding(&self, client: &Arc<McpClient>) -> Option<Arc<Session>> {
        self.all()
            .values()
            .find(|session| {
                session
                    .held()
                    .as_ref()
                    .is_some_and(|held| Arc::ptr_eq(&held.client, client))
            })
            .cloned()
    }

    fn update(&self, client: &Arc<McpClient>, change: impl FnOnce(&mut Held)) {
        if let Some(session) = self.holding(client)
            && let Some(held) = session.held().as_mut()
            && Arc::ptr_eq(&held.client, client)
        {
            change(held);
        }
    }

    /// A call is made on this session.
    pub fn calling(&self, client: &Arc<McpClient>) {
        self.update(client, |held| held.called = true);
    }

    /// A call on this session was answered with an error, or not at all. One
    /// that was cancelled or ran out of time says nothing about the session.
    pub fn failed(&self, client: &Arc<McpClient>, error: &ServiceError) {
        self.update(client, |held| {
            // Whoever made the call is told by its error.
            held.called &= !matches!(
                error,
                ServiceError::TransportClosed | ServiceError::TransportSend(_)
            );
            // Whether a process is there, its pipe says.
            if !held.is_process {
                held.refusal = Refusal::of(error);
            }
        });
    }

    /// Ends a session that is not worth keeping.
    pub fn forget(&self, client: &Arc<McpClient>) {
        if let Some(session) = self.holding(client) {
            session.held().take();
        }
        client.cancellation_token().cancel();
    }

    /// Ends the sessions `ends` picks. One that is being connected right now
    /// is not kept: it ends with the call that asked for it.
    pub fn end(&self, ends: impl Fn(&ClientKey) -> bool) {
        let mut ended = Vec::new();
        self.all().retain(|key, session| {
            if ends(key) {
                ended.push(session.clone());
                return false;
            }
            true
        });
        for session in ended {
            if let Some(held) = session.held().take() {
                held.client.cancellation_token().cancel();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_is_started_three_times_in_thirty_seconds_and_no_more() {
        let mut starts = Starts::default();
        let begin = Instant::now();
        let at = |seconds| begin + Duration::from_secs(seconds);
        let mut start = |second| {
            starts.check(at(second))?;
            starts.recent.push_back(at(second));
            anyhow::Ok(())
        };
        for second in [0, 1, 2] {
            start(second).expect("a start");
        }
        let refused = start(3).expect_err("too many").to_string();
        assert!(refused.contains("again in 27 seconds"), "{refused}");
        // A refusal is not a start, so asking all the time delays nothing.
        assert!(start(29).is_err());
        start(30).expect("the first one is long ago");
        assert!(start(30).is_err());
        start(31).expect("and so is the second");
    }
}
