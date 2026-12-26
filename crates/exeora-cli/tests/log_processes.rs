//! How little of a history a page of the log reads. Alone in this file
//! because git's trace is set for the process.

use exeora_cli::workspace::WorkspaceEngine;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn git(cwd: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env_remove("GIT_TRACE2_EVENT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[tokio::test]
async fn a_page_does_not_read_the_history_below_it() {
    let place = tempdir().unwrap();
    let root = &place.path().join("repository");
    let trace = &place.path().join("trace");
    fs::create_dir(root).unwrap();
    git(root, &["init", "-q", "-b", "main"], "");
    // The parent of the first commit is not there: whoever gets to it fails.
    let tree = git(root, &["mktree"], "");
    let who = "T <t@example.test> 1000000000 +0000";
    let gone = "1".repeat(40);
    let first = format!("tree {tree}\nparent {gone}\nauthor {who}\ncommitter {who}\n\nfirst\n");
    let hash = ["hash-object", "-t", "commit", "-w", "--stdin"];
    let first = git(root, &hash, &first);
    let mut history = String::new();
    for number in 1..=60 {
        history += &format!(
            "commit refs/heads/main\ncommitter T <t@example.test> {} +0000\ndata 1\nc\n",
            1_000_000_000 + number
        );
        if number == 1 {
            history += &format!("from {first}\n");
        }
    }
    git(root, &["fast-import", "--quiet"], &history);

    unsafe { std::env::set_var("GIT_TRACE2_EVENT", trace) };
    let engine = &WorkspaceEngine::new();
    let page = |cursor: &'static str| async move {
        let action = json!({ "action": "log", "cursor": cursor, "limit": 30 });
        engine.execute(root, action, CancellationToken::new()).await
    };
    let first = page("").await.unwrap();
    assert_eq!(first["commits"].as_array().unwrap().len(), 30);
    assert_eq!(first["nextCursor"], "30");
    let started = fs::read_to_string(trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "start")
        .map(|event| event["argv"][1].to_string())
        .collect::<Vec<_>>();
    assert_eq!(started, ["\"rev-parse\"", "\"log\""]);
    // The page that gets there does fail, as every page did.
    assert!(page("60").await.is_err());
}
