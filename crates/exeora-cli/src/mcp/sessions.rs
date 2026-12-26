//! The sessions with upstream servers: one per server and place, made when a
//! call needs it and made again when it is gone.

use super::{bounded, transport::McpClient};
use anyhow::{Result, anyhow, bail};
use rmcp::{
    ServiceError,
    model::{ClientRequest, ErrorCode, PingRequest},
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
/// How long a session in doubt has to show that it still works.
const CHECK_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(500)
} else {
    Duration::from_secs(5)
};
/// A process is started at most this often in `START_WINDOW`, for one server
/// in one directory, so one that ends at once is not started for every call.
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
    /// A call on it got no result, so the next one finds out first whether
    /// the other side still knows the session.
    doubtful: bool,
}

#[derive(Default)]
struct Starts {
    recent: VecDeque<Instant>,
    failed: Option<(Instant, String)>,
}

impl Starts {
    /// Says why there is no start now, if there is none.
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

    /// The client, and whether it is to be checked before it is used.
    ///
    /// `is_closed` says only that this side ended the session. That the other
    /// one did shows in the transport, for a process. That an HTTP server did
    /// shows when it refuses a call, and until then nobody asks: that would
    /// cost every call after a pause a round trip.
    fn live(&self) -> Option<(Arc<McpClient>, bool)> {
        let held = self.held();
        let held = held.as_ref()?;
        if held.client.is_closed() || held.client.is_transport_closed() {
            return None;
        }
        Some((held.client.clone(), held.doubtful))
    }

    fn settle(&self, client: &Arc<McpClient>, doubtful: bool) {
        if let Some(held) = self.held().as_mut()
            && Arc::ptr_eq(&held.client, client)
        {
            held.doubtful = doubtful;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Check {
    Known,
    Refused,
    Silent,
}

/// Asks whether the other side still knows the session. One that does answers,
/// if only that it has no such method. Any other error refuses the session:
/// each server has its own number for that.
async fn check(client: &McpClient) -> Check {
    let ping = client.send_request(ClientRequest::PingRequest(PingRequest::default()));
    match tokio::time::timeout(CHECK_TIMEOUT, ping).await {
        Ok(Err(ServiceError::McpError(error))) if error.code == ErrorCode::METHOD_NOT_FOUND => {
            Check::Known
        }
        Ok(Ok(_)) => Check::Known,
        Ok(Err(_)) => Check::Refused,
        Err(_) => Check::Silent,
    }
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
        if let Some((client, false)) = session.live() {
            return Ok(client);
        }
        let asked = Instant::now();
        let mut starts = session.starts.lock().await;
        let mut silent = None;
        if let Some((client, in_doubt)) = session.live() {
            if !in_doubt {
                return Ok(client);
            }
            match check(&client).await {
                Check::Known => {
                    session.settle(&client, false);
                    return Ok(client);
                }
                Check::Refused => {}
                Check::Silent => silent = Some(client),
            }
        }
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
        let connected = bounded(CONNECT_TIMEOUT, connect()).await;
        if is_process {
            // One that was cancelled on the way says nothing about the server.
            starts.recent.push_back(begun);
        }
        match (connected, silent) {
            (Ok(client), _) => {
                let client = Arc::new(client);
                starts.failed = None;
                // Calls that still wait on the old one keep it until they end.
                *session.held() = Some(Held {
                    client: client.clone(),
                    doubtful: false,
                });
                Ok(client)
            }
            // It takes no new session either: it is busy, not restarted.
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
            .filter(|session| session.live().is_some())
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

    /// A call on this session ended, with a result or without one.
    fn settle(&self, client: &Arc<McpClient>, doubtful: bool) {
        if let Some(session) = self.holding(client) {
            session.settle(client, doubtful);
        }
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

/// Says what a call showed about its session when it ends, however it ends:
/// that there is a doubt, if `raised` is still true then, or that it works.
pub struct Doubt<'a> {
    pub sessions: &'a Sessions,
    pub client: &'a Arc<McpClient>,
    pub raised: bool,
}

impl Drop for Doubt<'_> {
    fn drop(&mut self) {
        self.sessions.settle(self.client, self.raised);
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
