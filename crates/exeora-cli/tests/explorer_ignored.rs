//! What opening a folder asks of git in a large repository, counted from git's
//! own trace. Alone in this file because the trace is set for the process.

use exeora_cli::workspace::WorkspaceEngine;
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

const ENTRIES: usize = 50;

fn git(cwd: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A repository whose index holds `tracked` files that are not on disk.
fn repository(root: &Path, tracked: usize) {
    git(root, &["init", "-q"], "");
    let blob = git(root, &["hash-object", "-w", "--stdin"], "");
    let mut index = String::new();
    for file in 0..tracked {
        writeln!(index, "100644 {blob}\tpackage/file{file}.ts").unwrap();
    }
    git(root, &["update-index", "--index-info"], &index);
    fs::write(root.join(".gitignore"), "node_modules/\n*.log\n").unwrap();
    for folder in ["src", "node_modules", "mixed"] {
        fs::create_dir(root.join(folder)).unwrap();
        for file in 0..ENTRIES {
            fs::write(root.join(format!("{folder}/{file}.txt")), "").unwrap();
        }
    }
    fs::write(root.join("mixed/a.log"), "").unwrap();
}

/// How many entries of the folder are ignored, how many git processes that
/// took and how many of them read the index.
async fn open(root: &Path, trace: &Path, folder: &str) -> (usize, usize, usize) {
    let _ = fs::remove_file(trace);
    let listed = WorkspaceEngine::new()
        .execute(
            root,
            json!({ "action": "tree", "path": folder, "showIgnored": true }),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let ignored = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["ignored"] == true)
        .count();
    let events = fs::read_to_string(trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let count = |key: &str, value: &str| {
        events
            .iter()
            .filter(|event| event[key] == value && event["event"] != "region_leave")
            .count()
    };
    (
        ignored,
        count("event", "start"),
        count("label", "do_read_index"),
    )
}

#[tokio::test]
async fn opening_a_folder_reads_the_index_only_for_what_a_rule_covers() {
    let large = tempdir().unwrap();
    let small = tempdir().unwrap();
    repository(large.path(), 20_000);
    repository(small.path(), 100);
    let place = tempdir().unwrap();
    let trace = place.path().join("trace");
    unsafe { std::env::set_var("GIT_TRACE2_EVENT", &trace) };

    assert_eq!(open(large.path(), &trace, "src").await, (0, 1, 0));
    // The folder and what it holds are settled by one more.
    assert_eq!(
        open(large.path(), &trace, "node_modules").await,
        (ENTRIES, 2, 1)
    );
    assert_eq!(open(large.path(), &trace, "mixed").await, (1, 2, 1));
    // A small repository is asked once, as ever.
    assert_eq!(open(small.path(), &trace, "src").await, (0, 1, 1));
    assert_eq!(
        open(small.path(), &trace, "node_modules").await,
        (ENTRIES, 1, 1)
    );
}
