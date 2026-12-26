//! History: a page of commits, and one commit in full.

mod walk;

use super::{
    GitWorkspace,
    run::{MAX_GIT_OUTPUT, invalid, required_string, validate_oid},
};
use crate::error::ExeoraError;
use serde_json::{Value, json};
use std::path::Path;
use tokio_util::sync::CancellationToken;
use walk::Walk;

/// Fields separated by a unit separator, commits by a record separator:
/// neither can appear in a hash, a name or a subject line.
const LOG_FORMAT: &str = "--format=%H%x1f%h%x1f%P%x1f%an%x1f%ae%x1f%aI%x1f%cI%x1f%s%x1f%D%x1e";

/// What a history is read from: HEAD, and its upstream when it has one.
struct Tips {
    head: String,
    /// Its name and its commit.
    upstream: Option<(String, String)>,
    commit_graph: bool,
}

impl Tips {
    fn oids(&self) -> impl Iterator<Item = &str> {
        let upstream = self.upstream.iter().map(|(_, oid)| oid.as_str());
        std::iter::once(self.head.as_str()).chain(upstream)
    }
}

fn is_full_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl GitWorkspace {
    /// A page of the history of HEAD and its upstream, newest first. The
    /// cursor is how many commits to skip; one more than the page is asked
    /// for, to know whether there is a next one.
    pub(super) async fn log(
        &self,
        root: &Path,
        action: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ExeoraError> {
        let limit = action
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(30)
            .clamp(1, 100) as usize;
        let skip: usize = match action.get("cursor").and_then(Value::as_str) {
            None | Some("") => 0,
            Some(cursor) => cursor
                .parse()
                .map_err(|_| invalid("The log cursor is not one this CLI issued."))?,
        };
        let Some(tips) = self.tips(root, cancel).await? else {
            return Ok(json!({
                "kind": "log", "commits": [], "nextCursor": Value::Null,
                "head": Value::Null, "upstream": Value::Null,
            }));
        };
        let text = match self
            .start_of_log(root, &tips, skip, limit + 1, cancel)
            .await?
        {
            Some(text) => text,
            None => self.whole_log(root, &tips, skip, limit + 1, cancel).await?,
        };
        let mut commits = text
            .split('\u{1e}')
            .map(str::trim)
            .filter(|record| !record.is_empty())
            .map(parse_commit)
            .collect::<Vec<_>>();
        let next_cursor = (commits.len() > limit).then(|| (skip + limit).to_string());
        commits.truncate(limit);
        Ok(json!({
            "kind": "log",
            "commits": commits,
            "nextCursor": next_cursor,
            "head": tips.head,
            "upstream": tips.upstream.map(|(name, _)| name),
        }))
    }

    /// Where the history starts, or nothing before the first commit.
    async fn tips(
        &self,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Result<Option<Tips>, ExeoraError> {
        // Git prints as it goes and stops at an upstream that is not there,
        // so HEAD is read whether the command succeeds or not.
        let args = [
            "rev-parse",
            "HEAD",
            "--git-path",
            "objects/info/commit-graph",
            "--git-path",
            "objects/info/commit-graphs",
            "@{u}",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{u}",
        ];
        let output = self.run(root, &args, None, cancel).await?;
        let text = String::from_utf8_lossy(&output.stdout);
        let lines = text.lines().collect::<Vec<_>>();
        let Some(head) = lines.first().filter(|line| is_full_oid(line)) else {
            return Ok(None);
        };
        let upstream = match lines.as_slice() {
            [_, .., oid, name] if output.success && is_full_oid(oid) => {
                Some(((*name).to_owned(), (*oid).to_owned()))
            }
            _ => None,
        };
        Ok(Some(Tips {
            head: (*head).to_owned(),
            upstream,
            commit_graph: lines.iter().skip(1).take(2).any(|p| root.join(p).exists()),
        }))
    }

    /// The page as `whole_log` gives it, without walking all of history, or
    /// nothing when that cannot be proven to be the same.
    async fn start_of_log(
        &self,
        root: &Path,
        tips: &Tips,
        skip: usize,
        count: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, ExeoraError> {
        let needed = skip.saturating_add(count);
        // With a commit-graph git itself stops early.
        if tips.commit_graph || needed > walk::MAX_NEEDED {
            return Ok(None);
        }
        let count_arg = format!("--max-count={}", needed + walk::LOOKAHEAD);
        let format = LOG_FORMAT.replacen('=', "=%ct%x1f", 1);
        let mut args = vec!["log", count_arg.as_str(), format.as_str()];
        args.extend(tips.oids());
        args.push("--");
        let mut walk = Walk::new(tips.oids(), needed);
        let success = self
            .run_until(root, &args, cancel, |bytes| walk.read(bytes))
            .await?;
        Ok(walk
            .finish(success)
            .map(|order| order[skip.min(order.len())..].concat())
            // The output of git is cut there, counting a line end for each.
            .filter(|page| page.len() + count < MAX_GIT_OUTPUT))
    }

    async fn whole_log(
        &self,
        root: &Path,
        tips: &Tips,
        skip: usize,
        count: usize,
        cancel: &CancellationToken,
    ) -> Result<String, ExeoraError> {
        let skip_arg = format!("--skip={skip}");
        let count_arg = format!("--max-count={count}");
        let mut args = vec![
            "log",
            "--date-order",
            skip_arg.as_str(),
            count_arg.as_str(),
            LOG_FORMAT,
        ];
        args.extend(tips.oids());
        args.push("--");
        self.text(root, &args, cancel).await
    }

    /// One commit: its whole message and the files it changed.
    pub(super) async fn commit_detail(
        &self,
        root: &Path,
        action: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value, ExeoraError> {
        let oid = required_string(action, "oid")?;
        validate_oid(oid)?;
        let tree = self.commit_tree(root, oid, cancel).await?;
        let full = tree.last().cloned().unwrap_or_default();
        let message = self
            .text(root, &["show", "-s", "--format=%B", &full], cancel)
            .await?;
        let tree = tree.iter().map(String::as_str).collect::<Vec<_>>();
        let files = self.changed_files(root, &tree, cancel).await?;
        Ok(json!({
            "kind": "commit_detail",
            "oid": full,
            "message": message,
            "files": files,
        }))
    }
}

fn parse_commit(record: &str) -> Value {
    let mut fields = record.split('\u{1f}');
    let mut next = || fields.next().unwrap_or_default().to_owned();
    let oid = next();
    let short_oid = next();
    let parents = next()
        .split_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let author_name = next();
    let author_email = next();
    let authored_at = next();
    let committed_at = next();
    let subject = next();
    let refs = next()
        .split(", ")
        .map(|name| name.strip_prefix("HEAD -> ").unwrap_or(name).trim())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    json!({
        "oid": oid,
        "shortOid": short_oid,
        "parents": parents,
        "authorName": author_name,
        "authorEmail": author_email,
        "authoredAt": authored_at,
        "committedAt": committed_at,
        "subject": subject,
        "refs": refs,
    })
}

#[cfg(test)]
mod tests;
