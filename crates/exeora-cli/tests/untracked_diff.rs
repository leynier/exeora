//! What "all changes" starts and leaves behind for many untracked files:
//! processes are counted from git's own trace. Alone in this file because the
//! trace and the temporary folder are set for the process.

use exeora_cli::workspace::WorkspaceEngine;
use serde_json::json;
use std::{fs, path::Path, process::Command, time::Duration};
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git").current_dir(root).args(args).status();
    assert!(status.unwrap().success(), "git {args:?}");
}

/// Every file under the repository's own folder, with what it holds.
fn contents(folder: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(contents(&path));
        } else {
            files.push((path.display().to_string(), fs::read(&path).unwrap()));
        }
    }
    files.sort();
    files
}

async fn all(root: &Path, cancel: CancellationToken) -> Result<String, String> {
    WorkspaceEngine::new()
        .execute(
            root,
            json!({ "action": "diff_all", "area": "working" }),
            cancel,
        )
        .await
        .map(|all| all["patch"].as_str().unwrap().to_owned())
        .map_err(|error| error.message)
}

#[tokio::test]
async fn many_untracked_files_take_few_processes_and_leave_nothing() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repository");
    let temporary = dir.path().join("temporary");
    let trace = dir.path().join("trace");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&temporary).unwrap();
    git(&root, &["init", "-q"]);
    // Neither LFS nor another filter of whoever runs this.
    let settings = dir.path().join("settings");
    fs::write(&settings, "").unwrap();
    unsafe {
        std::env::set_var("GIT_CONFIG_GLOBAL", &settings);
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("GIT_TRACE2_EVENT", &trace);
        for name in ["TMPDIR", "TMP", "TEMP"] {
            std::env::set_var(name, &temporary);
        }
    }
    let empty = |folder: &Path| fs::read_dir(folder).unwrap().next().is_none();
    let before = contents(&root.join(".git"));

    let mut processes = Vec::new();
    for files in [3, 300] {
        for file in 0..files {
            fs::write(root.join(format!("{file}.txt")), "line\n").unwrap();
        }
        let _ = fs::remove_file(&trace);
        let patch = all(&root, CancellationToken::new()).await.unwrap();
        assert_eq!(patch.matches("\nnew file mode 100644\n").count(), files);
        let events = fs::read_to_string(&trace).unwrap();
        processes.push(events.matches(r#""event":"start""#).count());
        assert!(empty(&temporary));
    }
    // The diff and the list, then each file; or the first one, two questions
    // and one diff for the rest.
    assert_eq!(processes, [2 + 3, 2 + 1 + 2 + 1]);

    // Where the cap leaves room for a few large files, no more than before.
    let large = dir.path().join("large");
    fs::create_dir(&large).unwrap();
    git(&large, &["init", "-q"]);
    for file in 0..20 {
        fs::write(large.join(format!("{file}.txt")), "line\n".repeat(20_000)).unwrap();
    }
    let _ = fs::remove_file(&trace);
    let patch = all(&large, CancellationToken::new()).await.unwrap();
    let shown = patch.matches("\nnew file mode 100644\n").count();
    let events = fs::read_to_string(&trace).unwrap();
    assert_eq!(events.matches(r#""event":"start""#).count(), 2 + shown);

    // Cancelled at any point, and after a file that git cannot read.
    for wait in 0..40 {
        let cancel = CancellationToken::new();
        let (_, answer) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(wait)).await;
                cancel.cancel();
            },
            all(&root, cancel.clone())
        );
        if let Err(message) = answer {
            assert_eq!(message, "Workspace operation cancelled.");
        }
        assert!(empty(&temporary), "cancelled after {wait} ms");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let secret = root.join("20.txt");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&secret).is_err() {
            assert!(all(&root, CancellationToken::new()).await.is_err());
        }
        assert!(empty(&temporary));
    }
    // No lock, no object and no byte of the index changed.
    assert_eq!(before, contents(&root.join(".git")));
}
