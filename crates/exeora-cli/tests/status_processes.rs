//! What a status asks of git, counted from git's own trace. Alone in this file
//! because the trace is set for the process.

use exeora_cli::workspace::WorkspaceEngine;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn git(cwd: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(args)
        .env_remove("GIT_TRACE2_EVENT")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
}

/// How many git processes a status takes, and how many of them compare
/// branches with their upstreams.
async fn status(engine: &WorkspaceEngine, root: &Path, trace: &Path) -> (usize, usize) {
    let _ = fs::remove_file(trace);
    let action = json!({ "action": "status" });
    let status = engine.execute(root, action, CancellationToken::new()).await;
    assert_eq!(status.unwrap()["repository"], true);
    let started = fs::read_to_string(trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "start")
        .map(|event| event["argv"].to_string())
        .collect::<Vec<_>>();
    let compares = |command: &&String| command.contains("upstream:track");
    (started.len(), started.iter().filter(compares).count())
}

#[tokio::test]
async fn branches_are_compared_only_when_one_moved() {
    let place = tempdir().unwrap();
    let root = &place.path().join("repository");
    let trace = &place.path().join("trace");
    fs::create_dir(root).unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["commit", "-q", "--allow-empty", "-m", "one"]);
    for name in ["a", "b", "c"] {
        git(root, &["branch", "-q", "--track", name]);
    }
    unsafe { std::env::set_var("GIT_TRACE2_EVENT", trace) };
    let engine = &WorkspaceEngine::new();

    // The comparison, and a look at whether anything moved meanwhile.
    assert_eq!(status(engine, root, trace).await, (8, 1));
    assert_eq!(status(engine, root, trace).await, (5, 0));
    git(root, &["checkout", "-q", "a"]);
    assert_eq!(status(engine, root, trace).await, (5, 0));
    git(root, &["commit", "-q", "--allow-empty", "-m", "two"]);
    assert_eq!(status(engine, root, trace).await, (8, 1));
    assert_eq!(status(engine, root, trace).await, (5, 0));
}
