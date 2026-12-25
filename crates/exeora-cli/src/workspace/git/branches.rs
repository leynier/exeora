//! The branches `status` lists, and how far each is from its upstream.
//!
//! To compare a branch with its upstream git walks the history between them,
//! and with many branches that is nearly all a status costs. Here git lists
//! the refs without comparing them, and compares only the pairs of commits it
//! was not asked about before: a commit's id fixes the history behind it. What
//! can change that history all the same (a shallow clone, grafts, replaced
//! objects) is looked for on every status, and then nothing is remembered.

use super::{
    GitWorkspace,
    run::{GitOutput, MAX_GIT_OUTPUT, ensure_success},
    status::{Place, ahead_of_upstream},
};
use crate::error::{ErrorCode, ExeoraError};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// The listing is longer than the text made from it, which has the usual cap,
/// but never this much.
const MAX_LISTING: usize = 4 * MAX_GIT_OUTPUT;
/// How many bytes of branch names git is asked about one by one. Windows takes
/// 32,767 characters for a whole command line, and git looks for every name in
/// every ref.
const MAX_NAMES: usize = 16_000;
const GONE: &str = "[gone]";
const MAX_REPOSITORIES: usize = 8;
const MAX_PAIRS: usize = 10_000;
/// A ref that moves and moves back while git compares would leave a wrong
/// answer behind. It is gone after this long.
const MAX_AGE: Duration = Duration::from_secs(600);

/// What `%(upstream:track)` said of a branch's commit and its upstream's.
type Tracks = HashMap<(String, String), String>;

/// The comparisons of the repositories last looked at, by common directory.
#[derive(Default)]
pub(super) struct Compared(Mutex<Vec<(PathBuf, Known)>>);

#[derive(Clone)]
struct Known {
    since: Instant,
    tracks: Arc<Tracks>,
}

impl Compared {
    fn recall(&self, repository: &Path) -> Known {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.retain(|(_, known)| known.since.elapsed() < MAX_AGE);
        match kept.iter().position(|(path, _)| path == repository) {
            Some(index) => {
                kept[..=index].rotate_right(1);
                kept[0].1.clone()
            }
            None => Known {
                since: Instant::now(),
                tracks: Arc::default(),
            },
        }
    }

    fn remember(&self, repository: &Path, known: Known) {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.retain(|(path, _)| path != repository);
        if known.tracks.len() <= MAX_PAIRS {
            kept.insert(0, (repository.to_owned(), known));
            kept.truncate(MAX_REPOSITORIES);
        }
    }
}

/// One line of [`GitWorkspace::list_refs`].
#[derive(Clone, Copy, PartialEq)]
struct Ref<'a> {
    name: &'a str,
    short_oid: &'a str,
    short_upstream: &'a str,
    upstream: &'a str,
    oid: &'a str,
    head: bool,
}

struct Refs<'a> {
    /// Branches, remote branches and replaced objects, in that order.
    all: Vec<Ref<'a>>,
    oids: HashMap<&'a str, &'a str>,
    /// Whether the listing did not fit, so that refs are missing at its end.
    cut: bool,
}

impl<'a> Refs<'a> {
    /// `None` when a line does not read as expected.
    fn parse(listing: &'a str, cut: bool) -> Option<Self> {
        let mut lines = listing.lines().collect::<Vec<_>>();
        if cut {
            lines.pop();
        }
        let all = lines
            .into_iter()
            .map(|line| {
                let fields = line.split('\t').collect::<Vec<_>>();
                let [name, short_oid, short_upstream, upstream, oid, head] = fields[..] else {
                    return None;
                };
                Some(Ref {
                    name,
                    short_oid,
                    short_upstream,
                    upstream,
                    oid,
                    head: head == "*",
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let oids = all.iter().map(|entry| (entry.name, entry.oid)).collect();
        Some(Self { all, oids, cut })
    }

    /// Whether a commit's id says all about its history in this repository.
    fn plain(&self, place: &Place) -> bool {
        place.plain
            && !self.cut
            && !self
                .oids
                .keys()
                .any(|name| name.starts_with("refs/replace/"))
    }

    fn tracking(&self) -> impl Iterator<Item = &Ref<'a>> {
        self.all
            .iter()
            .filter(|entry| entry.name.starts_with("refs/heads/") && !entry.upstream.is_empty())
    }

    /// The commits to compare, unless the upstream is not in the listing.
    fn pair(&self, branch: &Ref<'_>) -> Option<(String, String)> {
        let upstream = self.oids.get(branch.upstream)?;
        Some((branch.oid.to_owned(), (*upstream).to_owned()))
    }

    /// The upstreams that would be listed if they were there, and are not.
    /// Where file names ignore case git finds one spelled in another way, so
    /// anything close is left for git to say.
    fn gone(&self) -> HashSet<&'a str> {
        let missing = self
            .tracking()
            .map(|branch| branch.upstream)
            .filter(|upstream| !self.cut && !self.oids.contains_key(upstream))
            .filter(|upstream| {
                upstream.is_ascii()
                    && ["refs/heads/", "refs/remotes/"]
                        .iter()
                        .any(|folder| upstream.starts_with(folder))
            })
            .collect::<HashSet<_>>();
        if missing.is_empty() {
            return missing;
        }
        let listed = self
            .oids
            .keys()
            .map(|name| name.to_ascii_lowercase())
            .collect::<HashSet<_>>();
        missing
            .into_iter()
            .filter(|upstream| !listed.contains(&upstream.to_ascii_lowercase()))
            .collect()
    }
}

impl GitWorkspace {
    /// The refs a status needs, not compared with anything.
    pub(super) async fn list_refs(
        &self,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Result<GitOutput, ExeoraError> {
        self.run_up_to(
            MAX_LISTING,
            root,
            &[
                "for-each-ref",
                "--format=%(refname)%09%(objectname:short)%09%(upstream:short)%09%(upstream)%09%(objectname)%09%(HEAD)",
                "refs/heads",
                "refs/remotes",
                "refs/replace",
            ],
            cancel,
        )
        .await
    }

    pub(super) async fn branches(
        &self,
        root: &Path,
        place: &Place,
        listed: &GitOutput,
        cancel: &CancellationToken,
    ) -> Result<Value, ExeoraError> {
        if let Some((tracked, current)) = self.track(root, place, listed, cancel).await? {
            return Ok(parse_branches(&tracked, current.as_deref()));
        }
        let output = self
            .run(
                root,
                &[
                    "for-each-ref",
                    "--format=%(refname)%09%(objectname:short)%09%(upstream:short)%09%(upstream:track)",
                    "refs/heads",
                    "refs/remotes",
                ],
                None,
                cancel,
            )
            .await?;
        ensure_success(&output)?;
        let current = self.current_branch(root, cancel).await?;
        Ok(parse_branches(&output.stdout, current.as_deref()))
    }

    /// What the command above prints, up to the same cap, and the checked-out
    /// branch. `None` when only that command can tell.
    async fn track(
        &self,
        root: &Path,
        place: &Place,
        listed: &GitOutput,
        cancel: &CancellationToken,
    ) -> Result<Option<(Vec<u8>, Option<String>)>, ExeoraError> {
        if !listed.success {
            return Ok(None);
        }
        // A name that is not UTF-8 could not be asked about.
        let Cow::Borrowed(listing) = String::from_utf8_lossy(&listed.stdout) else {
            return Ok(None);
        };
        let Some(refs) = Refs::parse(listing, listed.stdout.len() >= MAX_LISTING) else {
            return Ok(None);
        };
        let repository = place.repository.as_deref().filter(|_| refs.plain(place));
        let known = repository.map(|repository| self.compared.recall(repository));
        let recalled = |branch: &Ref<'_>| {
            let known = known.as_ref()?;
            known.tracks.get(&refs.pair(branch)?).cloned()
        };
        let gone = refs.gone();
        let mut tracks = HashMap::new();
        let mut unknown = Vec::new();
        for branch in refs.tracking() {
            if gone.contains(branch.upstream) {
                tracks.insert(branch.name, GONE.to_owned());
            } else if let Some(track) = recalled(branch) {
                tracks.insert(branch.name, track);
            } else {
                unknown.push(*branch);
            }
        }
        if !unknown.is_empty() {
            let all = refs.tracking().count();
            let Some(mut asked) = self.compare(root, &unknown, all, cancel).await? else {
                return Ok(None);
            };
            for branch in &unknown {
                // Deleted since it was listed, or known to git by another name.
                let Some(track) = asked.remove(branch.name) else {
                    return Ok(None);
                };
                tracks.insert(branch.name, track);
            }
        }
        if let (Some(repository), Some(known)) = (repository, known)
            && unknown.iter().any(|branch| refs.pair(branch).is_some())
            && let Some(settled) = self.settled(root, &refs, &unknown, cancel).await?
        {
            let kept = refs
                .tracking()
                .filter(|branch| settled.contains(branch.name))
                .filter_map(|branch| Some((refs.pair(branch)?, tracks.get(branch.name)?.clone())))
                // A commit that is missing now may be fetched later.
                .filter(|(_, track)| track != GONE)
                .collect();
            self.compared.remember(
                repository,
                Known {
                    since: known.since,
                    tracks: Arc::new(kept),
                },
            );
        }

        let mut tracked = String::new();
        for entry in &refs.all {
            if entry.name.starts_with("refs/replace/") || tracked.len() >= MAX_GIT_OUTPUT {
                break;
            }
            let track = tracks.get(entry.name).map_or("", String::as_str);
            for field in [entry.name, "\t", entry.short_oid, "\t"] {
                tracked.push_str(field);
            }
            for field in [entry.short_upstream, "\t", track, "\n"] {
                tracked.push_str(field);
            }
        }
        if refs.cut && tracked.len() < MAX_GIT_OUTPUT {
            return Ok(None);
        }
        let mut tracked = tracked.into_bytes();
        tracked.truncate(MAX_GIT_OUTPUT);
        let current = refs
            .all
            .iter()
            .filter(|entry| entry.head)
            .find_map(|entry| entry.name.strip_prefix("refs/heads/"))
            .map(|name| name.trim().to_owned());
        Ok(Some((tracked, current)))
    }

    /// Has git compare these branches, of the `all` that track something, with
    /// their upstreams. By name, because no git command compares many pairs of
    /// ids. `None` when it did not answer in full.
    async fn compare(
        &self,
        root: &Path,
        branches: &[Ref<'_>],
        all: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<HashMap<String, String>>, ExeoraError> {
        let mut args = vec!["for-each-ref", "--format=%(refname)%09%(upstream:track)"];
        let names = branches.iter().map(|branch| branch.name);
        if branches.len() * 2 > all || names.clone().map(str::len).sum::<usize>() > MAX_NAMES {
            args.push("refs/heads");
        } else {
            args.extend(names);
        }
        let output = self.run_up_to(MAX_LISTING, root, &args, cancel).await?;
        if !output.success || output.stdout.len() >= MAX_LISTING {
            return Ok(None);
        }
        Ok(Some(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .map(|(name, track)| (name.to_owned(), track.to_owned()))
                .collect(),
        ))
    }

    /// The tracking branches whose comparison belongs to the listed commits:
    /// all but the ones that moved, or whose upstream did, while git compared
    /// `asked`. `None` when history stopped being plain meanwhile.
    async fn settled<'a>(
        &self,
        root: &Path,
        refs: &Refs<'a>,
        asked: &[Ref<'a>],
        cancel: &CancellationToken,
    ) -> Result<Option<HashSet<&'a str>>, ExeoraError> {
        let place = self.place(root, cancel).await;
        let listed = self.list_refs(root, cancel).await;
        let (place, listed) = match (place, listed) {
            (Ok(place), Ok(listed)) => (place, listed),
            // The status has its answer, so nothing but a cancel ends it here.
            (Err(error), _) | (_, Err(error)) if error.code == ErrorCode::Cancelled => {
                return Err(error);
            }
            _ => return Ok(None),
        };
        let listing = String::from_utf8_lossy(&listed.stdout);
        let Some(now) = Refs::parse(&listing, listed.stdout.len() >= MAX_LISTING) else {
            return Ok(None);
        };
        if !listed.success || !now.plain(&place) {
            return Ok(None);
        }
        let after = now
            .tracking()
            .map(|branch| (branch.name, (branch.upstream, now.pair(branch))))
            .collect::<HashMap<_, _>>();
        let moved = asked
            .iter()
            .filter(|branch| after.get(branch.name) != Some(&(branch.upstream, refs.pair(branch))))
            .map(|branch| branch.name)
            .collect::<HashSet<_>>();
        Ok(Some(
            refs.tracking()
                .map(|branch| branch.name)
                .filter(|name| !moved.contains(name))
                .collect(),
        ))
    }
}

fn parse_branches(listing: &[u8], current: Option<&str>) -> Value {
    let values = String::from_utf8_lossy(listing)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let full = fields.next()?;
            let short_oid = fields.next().unwrap_or_default();
            let upstream = fields.next().unwrap_or_default();
            let track = fields.next().unwrap_or_default();
            let (name, remote) = if let Some(name) = full.strip_prefix("refs/heads/") {
                (name, false)
            } else {
                (full.strip_prefix("refs/remotes/")?, true)
            };
            if name.ends_with("/HEAD") {
                return None;
            }
            Some(json!({
                "name": name,
                "shortOid": short_oid,
                "upstream": if upstream.is_empty() { Value::Null } else { json!(upstream) },
                "ahead": if remote || upstream.is_empty() { Value::Null } else { ahead_of_upstream(track) },
                "remote": remote,
                "current": !remote && current == Some(name),
            }))
        })
        .collect::<Vec<_>>();
    json!(values)
}

#[cfg(test)]
mod tests;
