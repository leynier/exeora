//! Whose turn it is to change a repository.
//!
//! Every action that changes something takes a place in one queue, in the
//! order the actions came, and starts when nothing before it reaches the same
//! folders (see `reach.rs`). So actions on one repository go one after the
//! other, and the others do not wait for them.
//!
//! An action asks for all it needs at once and only ever waits for places
//! before its own, so two of them cannot wait for each other.

mod reach;
#[cfg(test)]
mod tests;

use crate::{
    error::{ErrorCode, ExeoraError},
    protocol::now_ms,
};
use reach::{Reach, Remotes};
use serde_json::Value;
use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

/// How many actions talk to a remote at the same time, over all repositories.
const MAX_REMOTE: usize = 4;
/// How often an action whose folder turned into another repository while it
/// waited looks again, before it waits for everything.
const MAX_LOOKS: usize = 3;

pub(super) struct Turns {
    queue: Mutex<Queue>,
    remote: Semaphore,
}

#[derive(Default)]
struct Queue {
    last: u64,
    places: Vec<Place>,
}

struct Place {
    number: u64,
    /// `None` until it is known, and then nothing behind it starts.
    reach: Option<Reach>,
    started: bool,
    call: Arc<Notify>,
}

impl Queue {
    fn call_next(&mut self) {
        for index in 0..self.places.len() {
            let (before, rest) = self.places.split_at_mut(index);
            let place = &mut rest[0];
            let Some(reach) = place.reach.as_ref().filter(|_| !place.started) else {
                continue;
            };
            let free = before
                .iter()
                .all(|other| other.reach.as_ref().is_some_and(|it| !it.meets(reach)));
            if free {
                place.started = true;
                place.call.notify_one();
            }
        }
    }
}

/// A place in the queue, given up when this is dropped.
struct Ticket<'a> {
    turns: &'a Turns,
    number: u64,
    /// Whether nobody was before it when it joined.
    first: bool,
    call: Arc<Notify>,
}

impl Ticket<'_> {
    async fn wait_for(&self, reach: Reach) {
        {
            let mut queue = self.turns.queue();
            let number = self.number;
            if let Some(place) = queue.places.iter_mut().find(|it| it.number == number) {
                place.reach = Some(reach);
            }
            queue.call_next();
        }
        self.call.notified().await;
    }
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let mut queue = self.turns.queue();
        queue.places.retain(|place| place.number != self.number);
        queue.call_next();
    }
}

/// Held by an action for as long as it changes things.
pub(super) struct Turn<'a> {
    _ticket: Ticket<'a>,
    _remote: Option<SemaphorePermit<'a>>,
}

impl Turns {
    pub(super) fn new() -> Self {
        Self {
            queue: Mutex::default(),
            remote: Semaphore::new(MAX_REMOTE),
        }
    }

    /// Waits for the turn of an action. One that is cancelled, or whose
    /// deadline passes, leaves the queue and must not start.
    pub(super) async fn take(
        &self,
        root: &Path,
        action: &Value,
        expires_at: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<Turn<'_>, ExeoraError> {
        // Before anything is awaited: this is what makes it first come, first
        // served, however long it takes to find out what an action reaches.
        let ticket = self.join();
        let turn = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(ExeoraError::new(
                    ErrorCode::Cancelled,
                    "Workspace operation cancelled.",
                ));
            }
            () = passed(expires_at) => return Err(expired()),
            turn = self.wait(ticket, root, Remotes::of(action)) => turn,
        };
        // The clock goes on while a machine sleeps, and the timer does not.
        if expires_at.is_some_and(|expires| now_ms() > expires) {
            return Err(expired());
        }
        Ok(turn)
    }

    async fn wait<'a>(&'a self, mut ticket: Ticket<'a>, root: &Path, remotes: Remotes) -> Turn<'a> {
        let mut looks = 0;
        loop {
            if looks == MAX_LOOKS {
                ticket.wait_for(Reach::Everything).await;
                break;
            }
            let reach = Reach::find(root, &remotes).await;
            ticket.wait_for(reach.clone()).await;
            // Somebody before it may have made, moved or deleted a repository
            // since. Nobody else in the queue can from here on.
            if ticket.first || reach.covers(&Reach::find(root, &remotes).await) {
                break;
            }
            looks += 1;
            ticket = self.join();
        }
        // After the turn, so that actions which wait for one repository do
        // not keep the others from their remotes.
        let remote = match remotes {
            Remotes::Unused => None,
            _ => self.remote.acquire().await.ok(),
        };
        Turn {
            _ticket: ticket,
            _remote: remote,
        }
    }

    fn join(&self) -> Ticket<'_> {
        let mut queue = self.queue();
        queue.last += 1;
        let number = queue.last;
        let first = queue.places.is_empty();
        let call = Arc::new(Notify::new());
        queue.places.push(Place {
            number,
            reach: None,
            started: false,
            call: call.clone(),
        });
        Ticket {
            turns: self,
            number,
            first,
            call,
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

async fn passed(expires_at: Option<u64>) {
    match expires_at {
        Some(expires) => {
            let left = expires.saturating_sub(now_ms()).saturating_add(1);
            tokio::time::sleep(Duration::from_millis(left)).await;
        }
        None => std::future::pending().await,
    }
}

fn expired() -> ExeoraError {
    ExeoraError::new(
        ErrorCode::ToolTimeout,
        "The call expired before it started.",
    )
}
