//! The start of `git log --date-order` without the rest of the history.
//!
//! In that order no commit comes before one of its children. Without a
//! commit-graph git reads every commit there is to be sure of that, because
//! the dates may lie. By default it shows commits as it meets them and can be
//! stopped, but then a child with a wrong date may come after its parent.
//!
//! This reads the default order and looks for a place where the shape of the
//! history proves the rest away. When a single commit is met but not yet
//! shown, and no commit shown is a root, every path down from a commit shown
//! leads to that one. So what is still to come, that commit and its
//! ancestors, is an ancestor of everything shown, and can hold no child of
//! any of it: that would be a cycle. The commits shown are then exactly the
//! first ones in date order too, and can be sorted alone. Dates play no part
//! in the proof, only in the sorting, where they are git's own.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
};

/// How far past the page to look for such a place before leaving it to git.
pub(super) const LOOKAHEAD: usize = 4_096;
/// The end of the deepest page looked for this way, which with the bytes
/// below bounds what is held in memory.
pub(super) const MAX_NEEDED: usize = 16_384;
const MAX_BYTES: usize = 16 * 1024 * 1024;

struct Commit {
    date: u64,
    parents: Vec<String>,
    /// As git printed it, without the date and with its separator.
    record: String,
}

pub(super) struct Walk {
    needed: usize,
    commits: Vec<Commit>,
    /// The commits shown, by hash, with their place in `commits`.
    shown: HashMap<String, usize>,
    /// Met as a tip or a parent, and not shown yet.
    pending: HashSet<String>,
    has_root: bool,
    partial: Vec<u8>,
    bytes: usize,
    state: State,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Reading,
    /// The commits shown are proven to be the first ones.
    Proven,
    /// Too long, or not what git prints for a sound history.
    GaveUp,
}

impl Walk {
    pub(super) fn new<'a>(tips: impl Iterator<Item = &'a str>, needed: usize) -> Self {
        Self {
            needed,
            commits: Vec::new(),
            shown: HashMap::new(),
            pending: tips.map(str::to_owned).collect(),
            has_root: false,
            partial: Vec::new(),
            bytes: 0,
            state: State::Reading,
        }
    }

    /// Takes more of git's output, and answers whether it was enough.
    pub(super) fn read(&mut self, bytes: &[u8]) -> bool {
        self.bytes += bytes.len();
        let mut rest = bytes;
        while self.state == State::Reading
            && let Some(end) = rest.iter().position(|byte| *byte == 0x1e)
        {
            self.partial.extend_from_slice(&rest[..end]);
            rest = &rest[end + 1..];
            let record = std::mem::take(&mut self.partial);
            self.state = match self.show(&String::from_utf8_lossy(&record)) {
                None => State::GaveUp,
                Some(()) if self.is_proven() => State::Proven,
                Some(()) => State::Reading,
            };
        }
        self.partial.extend_from_slice(rest);
        if self.state == State::Reading && self.bytes > MAX_BYTES {
            self.state = State::GaveUp;
        }
        self.state != State::Reading
    }

    fn is_proven(&self) -> bool {
        self.commits.len() >= self.needed && self.pending.len() == 1 && !self.has_root
    }

    fn show(&mut self, record: &str) -> Option<()> {
        let (date, record) = record.trim().split_once('\u{1f}')?;
        let mut fields = record.split('\u{1f}');
        let oid = fields.next()?;
        let parents = fields.nth(1)?.split_whitespace().map(str::to_owned);
        let commit = Commit {
            date: date.parse().ok()?,
            parents: parents.collect(),
            record: format!("{record}\u{1e}"),
        };
        if !self.pending.remove(oid) {
            return None;
        }
        self.shown.insert(oid.to_owned(), self.commits.len());
        self.has_root |= commit.parents.is_empty();
        for parent in &commit.parents {
            if !self.shown.contains_key(parent) {
                self.pending.insert(parent.clone());
            }
        }
        self.commits.push(commit);
        Some(())
    }

    /// The first records in date order, as many as were needed or as many as
    /// there are. Nothing when git failed or the order was not proven.
    pub(super) fn finish(self, success: bool) -> Option<Vec<String>> {
        let known = match self.state {
            State::Proven => true,
            State::Reading => self.pending.is_empty(),
            State::GaveUp => false,
        };
        (success && known).then(|| self.date_order())
    }

    /// Git's own sort: of the commits whose children are all out, the newest,
    /// and of equally new ones the one that got there first.
    fn date_order(mut self) -> Vec<String> {
        let parents = self
            .commits
            .iter()
            .map(|commit| {
                let places = commit.parents.iter().map(|oid| self.shown.get(oid));
                places.flatten().copied().collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let mut children = vec![0_usize; self.commits.len()];
        for parent in parents.iter().flatten() {
            children[*parent] += 1;
        }
        let mut ready = BinaryHeap::new();
        let mut arrivals = 0_usize;
        let mut arrive = |ready: &mut BinaryHeap<_>, place: usize, date: u64| {
            arrivals += 1;
            ready.push((date, Reverse(arrivals), place));
        };
        for (place, commit) in self.commits.iter().enumerate() {
            if children[place] == 0 {
                arrive(&mut ready, place, commit.date);
            }
        }
        let mut order = Vec::with_capacity(self.needed.min(self.commits.len()));
        while order.len() < self.needed
            && let Some((_, _, place)) = ready.pop()
        {
            order.push(std::mem::take(&mut self.commits[place].record));
            for parent in &parents[place] {
                children[*parent] -= 1;
                if children[*parent] == 0 {
                    arrive(&mut ready, *parent, self.commits[*parent].date);
                }
            }
        }
        order
    }
}

#[cfg(test)]
mod tests;
