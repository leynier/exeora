//! Asking the rules first against one `git check-ignore` for everything, which
//! is what the Explorer ran before.

use super::{comparable_entries, ignored_from};
use crate::{error::ErrorCode, workspace::git::GitWorkspace};
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::{TempDir, tempdir};
use tokio_util::sync::CancellationToken;

fn git_with(cwd: &Path, args: &[&str], input: &str) -> (Option<i32>, String) {
    let mut child = Command::new("git")
        .current_dir(cwd)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Git may refuse the first path and leave the rest unread.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output().unwrap();
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let (code, stdout) = git_with(cwd, args, "");
    assert_eq!(code, Some(0), "git {args:?}");
    stdout.trim().to_owned()
}

fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// A repository where everything but `later` is tracked, rules or not.
fn repository(tracked: &[(&str, &str)], later: &[&str]) -> TempDir {
    let dir = tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    for (path, content) in tracked {
        write(root, path, content);
    }
    git(root, &["add", "-f", "."]);
    git(root, &["commit", "-qm", "initial"]);
    for path in later {
        write(root, path, "");
    }
    dir
}

/// The entries of a folder, named as the Explorer names them.
fn entries(root: &Path, directory: &str) -> Vec<String> {
    let mut paths = fs::read_dir(root.join(directory))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != ".git")
        .map(|name| {
            if directory.is_empty() {
                name
            } else {
                format!("{directory}/{name}")
            }
        })
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

/// What one command says of all the entries at once.
fn expected(root: &Path, paths: &[String]) -> HashSet<String> {
    let (code, stdout) = git_with(root, &["check-ignore", "-z", "--stdin"], &paths.join("\0"));
    if code != Some(0) {
        return HashSet::new();
    }
    stdout
        .split_terminator('\0')
        .map(str::to_owned)
        .collect::<HashSet<_>>()
}

/// Lists the folder both ways and answers with what is ignored in it.
async fn same(root: &Path, directory: &str) -> Vec<String> {
    let paths = entries(root, directory);
    let found = ignored_from(
        &GitWorkspace::new(),
        root,
        directory,
        &paths,
        0,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(found, expected(root, &paths), "in '{directory}'");
    let mut found = found.into_iter().collect::<Vec<_>>();
    found.sort();
    found
}

/// Every folder under `directory`, both ways.
async fn same_everywhere(root: &Path) -> usize {
    let mut pending = vec![String::new()];
    let mut seen = 0;
    while let Some(directory) = pending.pop() {
        same(root, &directory).await;
        seen += 1;
        pending.extend(entries(root, &directory).into_iter().filter(|path| {
            fs::symlink_metadata(root.join(path)).is_ok_and(|metadata| metadata.is_dir())
        }));
    }
    seen
}

const RULES: &str = "*.log\n!keep.log\nbuild/\nnode_modules/\n/out\npartly/*\n!partly/shown\n";

fn awkward() -> TempDir {
    let dir = repository(
        &[
            (".gitignore", RULES),
            ("README.md", "hello\n"),
            ("forced.log", ""),
            ("build/kept.js", ""),
            ("build/deep/kept.js", ""),
            ("nested/.gitignore", "*.gen\n!loud.log\nlocal/\n"),
            ("nested/forced.gen", ""),
            ("glob/a.log", ""),
            ("a1/x.log", ""),
            ("app/src/main.rs", ""),
            ("app/.gitignore", "/cache\n!wanted.log\n"),
            ("partly/forced", ""),
            ("replaced.log", ""),
        ],
        &[
            "a.log",
            "keep.log",
            "plain.txt",
            "with space.log",
            "-dash.log",
            "ñandú.log",
            "ñandú.txt",
            "private.txt",
            "editor.swp",
            "out/a.txt",
            "build/new.js",
            "build/deep/new.js",
            "node_modules/one/index.js",
            "node_modules/two/a.log",
            "node_modules/two/keep.log",
            "nested/a.gen",
            "nested/loud.log",
            "nested/quiet.log",
            "nested/local/a.txt",
            "nested/build/a.txt",
            "partly/shown",
            "partly/hidden",
            "glob/[ab].log",
            "glob/b.log",
            "a[1]/x.log",
            "a[1]/y.txt",
            "app/a.log",
            "app/wanted.log",
            "app/cache/a.txt",
            "app/build/a.txt",
            "app/src/b.log",
            "sub/a.log",
            "sub/a.txt",
            "sub/deep/a.log",
            "module.log/a.txt",
            "module.log/a.log",
            "inner/.gitignore",
            "inner/a.log",
            "inner/a.own",
            "inner.log/a.txt",
        ],
    );
    let root = dir.path();
    write(root, ".git/info/exclude", "private*\n");
    write(root, ".git/global", "*.swp\n");
    let global = root.join(".git/global");
    git(
        root,
        &["config", "core.excludesFile", global.to_str().unwrap()],
    );
    // A tracked file that is a folder now.
    fs::remove_file(root.join("replaced.log")).unwrap();
    write(root, "replaced.log/a.txt", "");
    let head = git(root, &["rev-parse", "HEAD"]);
    for module in ["sub", "module.log"] {
        let entry = format!("160000,{head},{module}");
        git(root, &["update-index", "--add", "--cacheinfo", &entry]);
    }
    write(root, "inner/.gitignore", "*.own\n");
    for nested in ["inner", "inner.log"] {
        git(&root.join(nested), &["init", "-q"]);
    }
    #[cfg(unix)]
    {
        for name in [
            "\"quoted\".log",
            "'single'.log",
            "new\nline.log",
            "new\nline.txt",
            "back\\slash.log",
            ":colon.log",
            "glob/*.log",
            "glob/:colon.log",
            "build/:(bad)",
            ":dir/a.log",
            ":dir/a.txt",
            ":/a.log",
            ":/a.txt",
        ] {
            write(root, name, "");
        }
        for (target, link) in [
            ("README.md", "link.log"),
            ("missing", "broken.log"),
            ("build", "linked"),
            ("build", "node_modules/linked"),
        ] {
            std::os::unix::fs::symlink(target, root.join(link)).unwrap();
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        for name in [&b"bad\xff.log"[..], b"bad\xff.txt", b"build/bad\xff"] {
            fs::write(root.join(std::ffi::OsStr::from_bytes(name)), "").unwrap();
        }
    }
    dir
}

#[tokio::test]
async fn answers_as_one_command_does_in_every_folder() {
    let dir = awkward();
    let root = dir.path();
    assert!(comparable_entries(root).is_some());

    assert!(same_everywhere(root).await > 20);
    // The project may be a folder of the repository.
    assert!(comparable_entries(&root.join("app")).is_some());
    same_everywhere(&root.join("app")).await;
    same_everywhere(&root.join("node_modules")).await;

    let top = same(root, "").await;
    for ignored in ["a.log", "node_modules", "private.txt", "editor.swp", "out"] {
        assert!(top.iter().any(|path| path == ignored), "{ignored}: {top:?}");
    }
    for shown in ["forced.log", "build", "keep.log", "module.log", "sub"] {
        assert!(!top.iter().any(|path| path == shown), "{shown}: {top:?}");
    }
    let build = same(root, "build").await;
    assert!(build.contains(&"build/new.js".to_owned()), "{build:?}");
    assert!(!build.contains(&"build/kept.js".to_owned()), "{build:?}");
    assert!(same(root, "node_modules").await.len() >= 2);
    assert_eq!(same(root, "sub").await, Vec::<String>::new());
}

/// The repository is the one of the folder a link leads to.
#[cfg(unix)]
#[tokio::test]
async fn a_linked_project_is_read_where_it_really_is() {
    let dir = repository(
        &[(".gitignore", "*.log\n"), ("app/a.rs", "")],
        &["app/a.log"],
    );
    let other = repository(&[("README.md", "")], &[]);
    let link = other.path().join("app");
    std::os::unix::fs::symlink(dir.path().join("app"), &link).unwrap();
    assert_eq!(comparable_entries(&link), Some(2));
    assert_eq!(same(&link, "").await, ["a.log"]);
}

/// Git refuses this name at the root of the repository, and with it the list.
#[cfg(unix)]
#[tokio::test]
async fn a_name_git_refuses_leaves_nothing_ignored() {
    let dir = repository(&[(".gitignore", "*.log\n")], &["a.log", ":(bad).log"]);
    assert_eq!(same(dir.path(), "").await, Vec::<String>::new());
}

/// The rules of a sparse checkout may be only in the index.
#[tokio::test]
async fn reads_the_rules_that_are_only_in_the_index() {
    let dir = repository(
        &[
            (".gitignore", "*.log\n"),
            ("src/.gitignore", "*.gen\n"),
            ("src/a.rs", ""),
        ],
        &["a.log", "src/a.gen", "src/b.log"],
    );
    let root = dir.path();
    git(root, &["sparse-checkout", "set", "--no-cone", "/src/a.rs"]);
    assert!(!root.join("src/.gitignore").exists());
    assert_eq!(comparable_entries(root), None);
    assert_eq!(same(root, "").await, ["a.log"]);
    assert_eq!(same(root, "src").await, ["src/a.gen", "src/b.log"]);
}

#[tokio::test]
async fn other_kinds_of_index_answer_the_same() {
    for (setting, value) in [("index.version", "4"), ("core.splitIndex", "true")] {
        let dir = repository(
            &[(".gitignore", "*.log\nbuild/\n"), ("forced.log", "")],
            &["a.log", "build/a.js"],
        );
        let root = dir.path();
        assert_eq!(comparable_entries(root), Some(2));
        git(root, &["config", setting, value]);
        write(root, "b.log", "");
        git(root, &["add", "-f", "b.log"]);
        if setting == "index.version" {
            git(root, &["update-index", "--index-version", "4"]);
        }
        assert_eq!(comparable_entries(root), None, "{setting}");
        assert_eq!(same(root, "").await, ["a.log", "build"], "{setting}");
        assert_eq!(same(root, "build").await, ["build/a.js"], "{setting}");
    }
}

#[tokio::test]
async fn a_worktree_is_read_through_its_own_index() {
    let dir = repository(&[(".gitignore", "*.log\n"), ("forced.log", "")], &[]);
    let place = tempdir().unwrap();
    let worktree = place.path().join("copy");
    git(
        dir.path(),
        &["worktree", "add", "-q", worktree.to_str().unwrap()],
    );
    write(&worktree, "second.log", "");
    git(&worktree, &["add", "-f", "second.log"]);
    write(&worktree, "a.log", "");
    assert_eq!(comparable_entries(dir.path()), Some(2));
    assert_eq!(comparable_entries(&worktree), Some(3));
    assert_eq!(same(&worktree, "").await, ["a.log"]);
}

#[tokio::test]
async fn nothing_is_ignored_where_git_cannot_answer() {
    let plain = tempdir().unwrap();
    write(plain.path(), "a.log", "");
    assert!(same(plain.path(), "").await.is_empty());

    let bare = tempdir().unwrap();
    git(bare.path(), &["init", "-q", "--bare"]);
    assert!(same(bare.path(), "").await.is_empty());

    // The header is whole and nothing follows it.
    let broken = repository(&[(".gitignore", "*.log\n")], &["a.log", "a.txt"]);
    let index = broken.path().join(".git/index");
    let bytes = fs::read(&index).unwrap();
    fs::write(&index, &bytes[..20]).unwrap();
    assert!(comparable_entries(broken.path()).is_some());
    assert!(same(broken.path(), "").await.is_empty());

    fs::remove_file(broken.path().join(".git/HEAD")).unwrap();
    assert!(same(broken.path(), "").await.is_empty());
}

/// A rules file that never ends keeps the first command waiting.
#[cfg(unix)]
#[tokio::test]
async fn stops_when_it_is_cancelled() {
    let dir = repository(&[("README.md", "")], &["a.log"]);
    let root = dir.path();
    let status = Command::new("mkfifo")
        .arg(root.join(".gitignore"))
        .status()
        .unwrap();
    assert!(status.success());
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        stop.cancel();
    });
    let error = ignored_from(
        &GitWorkspace::new(),
        root,
        "",
        &["a.log".to_owned()],
        0,
        &cancel,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
}
