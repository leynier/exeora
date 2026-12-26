//! Pages of the log against the way they were read before, one walk through
//! all of history for each.

use super::*;
use crate::{
    error::ErrorCode,
    workspace::git::tests_v2::{cloned, git, init},
};
use std::fs;
use tempfile::tempdir;

/// The page as it was read before.
async fn before(workspace: &GitWorkspace, root: &Path, skip: usize, limit: usize) -> Value {
    let cancel = &CancellationToken::new();
    let head = workspace.resolve(root, "HEAD", cancel).await.unwrap();
    let upstream = ["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"];
    let upstream = workspace.run(root, &upstream, None, cancel).await.unwrap();
    let upstream = upstream
        .success
        .then(|| String::from_utf8_lossy(&upstream.stdout).trim().to_owned());
    let skip_arg = format!("--skip={skip}");
    let count_arg = format!("--max-count={}", limit + 1);
    let mut args = vec!["log", "--date-order", &skip_arg, &count_arg, LOG_FORMAT];
    args.push("HEAD");
    args.extend(upstream.as_deref());
    let text = workspace.text(root, &args, cancel).await.unwrap();
    let mut commits = text
        .split('\u{1e}')
        .map(str::trim)
        .filter(|record| !record.is_empty())
        .map(parse_commit)
        .collect::<Vec<_>>();
    let next = (commits.len() > limit).then(|| (skip + limit).to_string());
    commits.truncate(limit);
    json!({
        "kind": "log", "commits": commits, "nextCursor": next,
        "head": head, "upstream": upstream,
    })
}

/// Follows the cursor to the end, and answers with the pages.
async fn compare(root: &Path, limit: usize) -> Vec<Value> {
    let workspace = GitWorkspace::new();
    let mut pages = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let action = json!({ "limit": limit, "cursor": cursor });
        let page = workspace
            .log(root, &action, &CancellationToken::new())
            .await
            .unwrap();
        let skip = cursor.as_str().map_or(0, |cursor| cursor.parse().unwrap());
        assert_eq!(page, before(&workspace, root, skip, limit).await);
        cursor = page["nextCursor"].clone();
        pages.push(page);
        if cursor.is_null() {
            return pages;
        }
    }
}

fn commit_at(root: &Path, date: u32, message: &str) {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(["commit", "-q", "--allow-empty", "-m", message])
        .env("GIT_COMMITTER_DATE", format!("@{date} +0000"))
        .output()
        .unwrap();
    assert!(output.status.success());
}

fn subjects(page: &Value) -> Vec<&str> {
    page["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| commit["subject"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn a_diverged_upstream_is_in_the_same_history() {
    let dir = tempdir().unwrap();
    let [_, seed, clone] = cloned(dir.path());
    commit_at(&seed, 2_000_000_300, "theirs");
    git(&seed, &["push", "-q", "../origin.git", "main"]);
    commit_at(&clone, 2_000_000_200, "ours");
    git(&clone, &["fetch", "-q"]);
    let pages = compare(&clone, 30).await;
    assert_eq!(subjects(&pages[0]), ["theirs", "ours", "initial"]);
    assert_eq!(pages[0]["upstream"], "origin/main");
    git(&clone, &["checkout", "-q", "--detach"]);
    assert_eq!(subjects(&compare(&clone, 30).await[0]), ["ours", "initial"]);
}

#[tokio::test]
async fn a_child_with_an_old_date_still_comes_before_its_parent() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    commit_at(root, 2_000_000_100, "root");
    commit_at(root, 2_000_000_200, "parent");
    git(root, &["switch", "-qc", "side"]);
    commit_at(root, 1_000_000_000, "old child");
    git(root, &["switch", "-q", "main"]);
    commit_at(root, 2_000_000_300, "main");
    git(root, &["merge", "-q", "--no-ff", "-m", "merge", "side"]);
    let expected = ["merge", "main", "old child", "parent", "root"];
    assert_eq!(subjects(&compare(root, 30).await[0]), expected);
    let pages = compare(root, 1).await;
    assert_eq!(
        pages.iter().flat_map(subjects).collect::<Vec<_>>(),
        expected
    );

    // With a commit-graph git reads the page alone.
    git(root, &["commit-graph", "write", "--reachable"]);
    assert_eq!(subjects(&compare(root, 30).await[0]), expected);
}

#[tokio::test]
async fn shallow_and_replaced_histories_end_where_git_says() {
    let dir = tempdir().unwrap();
    let root = &dir.path().join("whole");
    fs::create_dir(root).unwrap();
    init(root);
    for (date, name) in [(1, "one"), (2, "two"), (3, "three"), (4, "four")] {
        commit_at(root, 2_000_000_000 + date, name);
    }
    git(
        dir.path(),
        &["clone", "-q", "--depth=2", "--no-local", "whole", "shallow"],
    );
    let shallow = dir.path().join("shallow");
    assert_eq!(subjects(&compare(&shallow, 1).await[1]), ["three"]);
    git(root, &["replace", "--graft", "HEAD~1", "HEAD~3"]);
    let page = &compare(root, 30).await[0];
    assert_eq!(subjects(page), ["four", "three", "one"]);
}

#[tokio::test]
async fn a_cancelled_page_is_an_error_and_not_a_short_one() {
    let dir = tempdir().unwrap();
    init(dir.path());
    commit_at(dir.path(), 2_000_000_000, "only");
    let cancel = &CancellationToken::new();
    let workspace = GitWorkspace::new();
    let tips = workspace.tips(dir.path(), cancel).await.unwrap().unwrap();
    cancel.cancel();
    let page = workspace.start_of_log(dir.path(), &tips, 0, 31, cancel);
    assert_eq!(page.await.unwrap_err().code, ErrorCode::Cancelled);
}

#[test]
fn reads_a_log_record_and_its_decorations() {
    let commit = parse_commit(
        "abc\u{1f}ab\u{1f}p1 p2\u{1f}Ann\u{1f}ann@example.test\u{1f}2026-01-01T00:00:00+00:00\u{1f}2026-01-02T00:00:00+00:00\u{1f}Merge it\u{1f}HEAD -> main, origin/main, tag: v1",
    );
    assert_eq!(commit["parents"], serde_json::json!(["p1", "p2"]));
    assert_eq!(
        commit["refs"],
        serde_json::json!(["main", "origin/main", "tag: v1"])
    );
    assert_eq!(commit["subject"], "Merge it");
    let bare = parse_commit("abc\u{1f}ab\u{1f}\u{1f}A\u{1f}a\u{1f}t\u{1f}t\u{1f}s\u{1f}");
    assert_eq!(bare["parents"], serde_json::json!([]));
    assert_eq!(bare["refs"], serde_json::json!([]));
}
