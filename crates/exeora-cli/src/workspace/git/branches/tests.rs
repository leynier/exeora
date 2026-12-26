//! `status` against the way it was put together before, a git process for each
//! question, on everything that could tell the two apart.

use super::{super::status::empty_status, *};
use crate::workspace::git::{
    status::parse_status,
    tests_v2::{cloned, git, init},
};
use std::{fmt::Write as _, fs, io::Write as _, process::Stdio};
use tempfile::tempdir;

/// Fails quietly, for the commands that stop on a conflict.
fn git_stops(cwd: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
        .args(args)
        .output()
        .unwrap();
    assert!(!output.status.success(), "git {args:?} did not stop");
}

fn git_reads(cwd: &Path, args: &[&str], input: &str) -> String {
    let mut child = std::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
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

fn commit(cwd: &Path, message: &str) {
    git(cwd, &["commit", "-q", "--allow-empty", "-m", message]);
}

/// The status as it was assembled before.
async fn before(workspace: &GitWorkspace, root: &Path) -> Result<Value, ExeoraError> {
    let cancel = &CancellationToken::new();
    let status = [
        "status",
        "--porcelain=v2",
        "-z",
        "--branch",
        "--show-stash",
        "--untracked-files=all",
        "--",
        ".",
    ];
    let output = workspace.run(root, &status, None, cancel).await?;
    if !output.success {
        return Ok(empty_status());
    }
    let prefix = workspace.prefix(root, cancel).await?;
    let mut result = parse_status(&output.stdout, &prefix)?;
    let refs = [
        "for-each-ref",
        "--format=%(refname)%09%(objectname:short)%09%(upstream:short)%09%(upstream:track)",
        "refs/heads",
        "refs/remotes",
    ];
    let refs = workspace.run(root, &refs, None, cancel).await?;
    ensure_success(&refs)?;
    let current = workspace.current_branch(root, cancel).await?;
    result["branches"] = parse_branches(&refs.stdout, current.as_deref());
    result["remotes"] = workspace.remotes(root, cancel).await?;
    result["operation"] = Value::Null;
    for (name, marker) in [
        ("merge", "MERGE_HEAD"),
        ("rebase", "rebase-merge"),
        ("rebase", "rebase-apply"),
        ("cherry-pick", "CHERRY_PICK_HEAD"),
        ("revert", "REVERT_HEAD"),
        ("bisect", "BISECT_LOG"),
    ] {
        let path = ["rev-parse", "--git-path", marker];
        let path = workspace.text(root, &path, cancel).await?;
        if root.join(path.trim()).exists() {
            result["operation"] = json!(name);
            break;
        }
    }
    result["gitWorkspaces"] = workspace.git_worktrees(root, cancel).await?;
    Ok(result)
}

/// Two reads, the second with what the first one left, both as before.
async fn same(workspace: &GitWorkspace, root: &Path) -> Value {
    let expected = before(workspace, root).await.unwrap();
    for read in ["first", "repeated"] {
        let status = workspace.status(root, &CancellationToken::new()).await;
        assert_eq!(status.unwrap(), expected, "{read} read");
    }
    expected
}

fn branch<'a>(status: &'a Value, name: &str) -> &'a Value {
    let branches = status["branches"].as_array().unwrap();
    let found = branches.iter().find(|branch| branch["name"] == name);
    found.unwrap_or_else(|| panic!("{name} is not in {status}"))
}

fn pairs(workspace: &GitWorkspace) -> usize {
    let kept = workspace.compared.0.lock().unwrap();
    kept.iter().map(|(_, known)| known.tracks.len()).sum()
}

#[tokio::test]
async fn lists_every_kind_of_branch_as_before() {
    let dir = tempdir().unwrap();
    let [origin, _, clone] = cloned(dir.path());
    let workspace = GitWorkspace::new();
    git(
        &clone,
        &["remote", "add", "other", origin.to_str().unwrap()],
    );
    git(&clone, &["fetch", "-q", "other"]);
    commit(&clone, "shared");
    git(
        &clone,
        &["push", "-q", "origin", "main", "main:gone", "main:Cased"],
    );
    for (name, upstream) in [
        ("ahead", "origin/main"),
        ("behind", "origin/main"),
        ("both", "origin/main"),
        ("level", "origin/main"),
        ("gone", "origin/gone"),
        ("cased", "origin/Cased"),
        ("elsewhere", "other/main"),
        ("local", "main"),
        ("ñandú-日本", "origin/main"),
        (QUOTED, "origin/main"),
        ("deep/er/name", "origin/main"),
    ] {
        git(&clone, &["branch", "-q", "--track", name, upstream]);
    }
    git(&clone, &["branch", "-q", "--no-track", "alone"]);
    git(&clone, &["update-ref", "-d", "refs/remotes/origin/gone"]);
    // Spelled in another way, which some file systems do not tell apart.
    git(
        &clone,
        &["config", "branch.cased.merge", "refs/heads/cased"],
    );
    git(
        &clone,
        &["symbolic-ref", "refs/heads/alias", "refs/heads/ahead"],
    );
    // An upstream that is neither a branch nor a remote's.
    git(&clone, &["tag", "v1", "HEAD~1"]);
    git(&clone, &["branch", "-q", "tagged"]);
    git(&clone, &["config", "branch.tagged.remote", "."]);
    git(&clone, &["config", "branch.tagged.merge", "refs/tags/v1"]);
    git(&clone, &["branch", "-q", "-f", "behind", "HEAD~1"]);
    git(&clone, &["branch", "-q", "-f", "elsewhere", "main"]);
    for (name, from) in [("ahead", "main"), ("both", "main~1")] {
        git(&clone, &["checkout", "-q", "--no-track", "-B", name, from]);
        commit(&clone, name);
    }
    let status = same(&workspace, &clone).await;
    assert_eq!(branch(&status, "ahead")["ahead"], 1);
    assert_eq!(branch(&status, "both")["ahead"], 1);
    assert_eq!(branch(&status, "both")["current"], true);
    assert_eq!(branch(&status, "behind")["ahead"], 0);
    assert_eq!(branch(&status, "elsewhere")["ahead"], 1);
    assert_eq!(branch(&status, "tagged")["ahead"], 1);
    assert_eq!(branch(&status, "gone")["ahead"], Value::Null);
    assert_eq!(branch(&status, "gone")["upstream"], "origin/gone");
    assert_eq!(branch(&status, "alone")["upstream"], Value::Null);
    assert!(pairs(&workspace) > 0);

    git(&clone, &["pack-refs", "--all"]);
    same(&workspace, &clone).await;
    git(&clone, &["checkout", "-q", "alias"]);
    same(&workspace, &clone).await;
    git(&clone, &["checkout", "-q", "--detach"]);
    let detached = same(&workspace, &clone).await;
    assert!(detached["head"].is_null());
    git(&clone, &["checkout", "-q", "--orphan", "unborn"]);
    same(&workspace, &clone).await;
    git(&clone, &["remote", "remove", "other"]);
    same(&workspace, &clone).await;
}

#[tokio::test]
async fn sees_each_operation_under_way_as_before() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let workspace = GitWorkspace::new();
    init(root);
    let write = |text: &str| fs::write(root.join("file"), text).unwrap();
    write("base\n");
    git(root, &["add", "."]);
    commit(root, "base");
    git(root, &["checkout", "-q", "-b", "side"]);
    write("side\n");
    git(root, &["commit", "-qam", "side"]);
    git(root, &["checkout", "-q", "main"]);
    write("main\n");
    git(root, &["commit", "-qam", "main"]);
    write("last\n");
    git(root, &["commit", "-qam", "last"]);
    git(root, &["branch", "-q", "--set-upstream-to=side"]);
    for (operation, start, end) in [
        ("merge", vec!["merge", "side"], vec!["merge", "--abort"]),
        (
            "rebase",
            vec!["rebase", "--merge", "side"],
            vec!["rebase", "--abort"],
        ),
        (
            "rebase",
            vec!["rebase", "--apply", "side"],
            vec!["rebase", "--abort"],
        ),
        (
            "cherry-pick",
            vec!["cherry-pick", "side"],
            vec!["cherry-pick", "--abort"],
        ),
        (
            "revert",
            vec!["revert", "--no-edit", "HEAD~1"],
            vec!["revert", "--abort"],
        ),
    ] {
        git_stops(root, &start);
        assert_eq!(same(&workspace, root).await["operation"], operation);
        git(root, &end);
        assert!(same(&workspace, root).await["operation"].is_null());
    }
    git(root, &["bisect", "start", "HEAD", "HEAD~2"]);
    assert_eq!(same(&workspace, root).await["operation"], "bisect");
}

#[tokio::test]
async fn the_next_status_sees_every_change() {
    let dir = tempdir().unwrap();
    let [origin, seed, clone] = cloned(dir.path());
    let workspace = GitWorkspace::new();
    let ahead = |status: Value| branch(&status, "main")["ahead"].clone();
    assert_eq!(ahead(same(&workspace, &clone).await), 0);
    commit(&clone, "one");
    assert_eq!(ahead(same(&workspace, &clone).await), 1);
    commit(&clone, "two");
    assert_eq!(ahead(same(&workspace, &clone).await), 2);
    git(
        &clone,
        &["commit", "-q", "--amend", "--allow-empty", "-m", "2"],
    );
    assert_eq!(ahead(same(&workspace, &clone).await), 2);
    git(&clone, &["reset", "-q", "--hard", "HEAD~1"]);
    assert_eq!(ahead(same(&workspace, &clone).await), 1);
    git(&clone, &["push", "-q"]);
    assert_eq!(ahead(same(&workspace, &clone).await), 0);
    git(&seed, &["pull", "-q", origin.to_str().unwrap(), "main"]);
    commit(&seed, "elsewhere");
    git(&seed, &["push", "-q", origin.to_str().unwrap(), "main"]);
    git(&clone, &["fetch", "-q"]);
    let status = same(&workspace, &clone).await;
    assert_eq!(
        (&status["behind"], ahead(status.clone())),
        (&json!(1), json!(0))
    );
    git(
        &clone,
        &["checkout", "-q", "-b", "next", "--track", "origin/main"],
    );
    assert_eq!(same(&workspace, &clone).await["head"], "next");
    commit(&clone, "on next");
    same(&workspace, &clone).await;
    git(&clone, &["branch", "-m", "next", "renamed"]);
    let status = same(&workspace, &clone).await;
    assert_eq!(branch(&status, "renamed")["ahead"], 1);
    git(&clone, &["branch", "-q", "--unset-upstream"]);
    same(&workspace, &clone).await;
    git(&clone, &["checkout", "-q", "main"]);
    git(&clone, &["branch", "-q", "-D", "renamed"]);
    same(&workspace, &clone).await;
    // Another repository at the same path.
    fs::rename(&clone, dir.path().join("old")).unwrap();
    assert_eq!(
        same(&workspace, &clone.parent().unwrap().join("seed")).await["repository"],
        true
    );
    fs::create_dir(&clone).unwrap();
    assert_eq!(same(&workspace, &clone).await["repository"], false);
    init(&clone);
    same(&workspace, &clone).await;
    commit(&clone, "fresh");
    git(&clone, &["branch", "-q", "--track", "side"]);
    commit(&clone, "fresh too");
    git(&clone, &["branch", "-q", "--set-upstream-to=side"]);
    assert_eq!(ahead(same(&workspace, &clone).await), 1);
}

#[tokio::test]
async fn history_that_is_not_what_commits_say_is_never_remembered() {
    let dir = tempdir().unwrap();
    let [origin, _, clone] = cloned(dir.path());
    let workspace = GitWorkspace::new();
    let ahead = |status: Value| branch(&status, "main")["ahead"].clone();
    for message in ["1", "2", "3", "4"] {
        commit(&clone, message);
    }
    assert_eq!(ahead(same(&workspace, &clone).await), 4);
    assert_eq!(pairs(&workspace), 1);
    // The same two commits, further apart or closer.
    git(&clone, &["replace", "--graft", "HEAD~1", "origin/main"]);
    assert_eq!(ahead(same(&workspace, &clone).await), 2);
    git(&clone, &["pack-refs", "--all"]);
    assert_eq!(ahead(same(&workspace, &clone).await), 2);
    let replaced = git_reads(&clone, &["rev-parse", "HEAD~1"], "");
    git(&clone, &["replace", "-d", &replaced]);
    assert_eq!(ahead(same(&workspace, &clone).await), 4);
    let grafts = clone.join(".git/info/grafts");
    fs::create_dir_all(grafts.parent().unwrap()).unwrap();
    let base = git_reads(&clone, &["rev-parse", "origin/main"], "");
    fs::write(&grafts, format!("{replaced} {base}\n")).unwrap();
    assert_eq!(ahead(same(&workspace, &clone).await), 2);
    fs::remove_file(&grafts).unwrap();
    assert_eq!(ahead(same(&workspace, &clone).await), 4);

    // A shallow clone, then the same commits with more behind them.
    git(
        &clone,
        &["push", "-q", "origin", "main", "main~2:refs/heads/side"],
    );
    let shallow = dir.path().join("shallow");
    let url = format!("file://{}", origin.to_str().unwrap().replace('\\', "/"));
    let target = shallow.to_str().unwrap();
    git(
        dir.path(),
        &[
            "clone",
            "-q",
            "--depth=1",
            "--no-single-branch",
            &url,
            target,
        ],
    );
    git(&shallow, &["branch", "-q", "--set-upstream-to=origin/side"]);
    let kept = pairs(&workspace);
    let cut_off = ahead(same(&workspace, &shallow).await);
    assert_eq!(pairs(&workspace), kept);
    git(&shallow, &["fetch", "-q", "--deepen=1"]);
    same(&workspace, &shallow).await;
    git(&shallow, &["fetch", "-q", "--unshallow"]);
    let whole = ahead(same(&workspace, &shallow).await);
    assert_eq!((cut_off, whole), (json!(1), json!(2)));
    assert_eq!(pairs(&workspace), kept + 1);
}

#[tokio::test]
async fn worktrees_folders_and_submodules_read_as_before() {
    let dir = tempdir().unwrap();
    let [origin, _, clone] = cloned(dir.path());
    let workspace = GitWorkspace::new();
    assert_eq!(same(&workspace, dir.path()).await["repository"], false);
    let linked = dir.path().join("linked");
    let args = ["worktree", "add", "-q", "-b", "linked"];
    let target = linked.to_str().unwrap();
    git(&clone, &[&args[..], &[target, "origin/main"]].concat());
    commit(&linked, "in the worktree");
    let main = same(&workspace, &clone).await;
    let other = same(&workspace, &linked).await;
    assert_eq!(branch(&main, "main")["current"], true);
    assert_eq!(branch(&other, "linked")["current"], true);
    assert_eq!(branch(&main, "linked")["ahead"], 1);
    // One repository, whichever worktree asks.
    assert_eq!(workspace.compared.0.lock().unwrap().len(), 1);

    let folder = clone.join("a folder");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("new"), "").unwrap();
    assert_eq!(same(&workspace, &folder).await["files"][0]["path"], "new");
    let origin = origin.to_str().unwrap();
    let args = ["-c", "protocol.file.allow=always", "submodule", "--quiet"];
    git(&clone, &[&args[..], &["add", origin, "sub"]].concat());
    commit(&clone.join("sub"), "in the submodule");
    same(&workspace, &clone).await;
    let sub = same(&workspace, &clone.join("sub")).await;
    assert_eq!(branch(&sub, "main")["ahead"], 1);
    assert_eq!(workspace.compared.0.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_reftable_repository_reads_as_before() {
    let dir = tempdir().unwrap();
    let made = std::process::Command::new("git")
        .current_dir(dir.path())
        .args(["init", "-q", "-b", "main", "--ref-format=reftable"])
        .output()
        .unwrap();
    if !made.status.success() {
        return; // Before git 2.45.
    }
    let workspace = GitWorkspace::new();
    same(&workspace, dir.path()).await;
    commit(dir.path(), "one");
    git(dir.path(), &["branch", "-q", "base"]);
    git(dir.path(), &["branch", "-q", "--set-upstream-to=base"]);
    for ahead in 1..3 {
        commit(dir.path(), "more");
        let status = same(&workspace, dir.path()).await;
        assert_eq!(branch(&status, "main")["ahead"], ahead);
    }
}

/// Windows takes no double quote in the name of a file, which a branch is.
const QUOTED: &str = if cfg!(windows) {
    "it's-quoted"
} else {
    "it's-\"quoted\""
};

/// `count` branches with long names that track one another's first commit.
fn many(root: &Path, count: usize) {
    init(root);
    commit(root, "base");
    git(root, &["branch", "-q", "base"]);
    commit(root, "ahead");
    let head = git_reads(root, &["rev-parse", "HEAD"], "");
    let mut refs = String::new();
    let mut config = String::new();
    for index in 0..count {
        let name = format!("a-branch-with-a-long-name-as-tools-make-them/{index:05}");
        writeln!(refs, "create refs/heads/{name} {head}").unwrap();
        write!(
            config,
            "[branch \"{name}\"]\n\tremote = .\n\tmerge = refs/heads/base\n"
        )
        .unwrap();
    }
    git_reads(root, &["update-ref", "--stdin"], &refs);
    git(root, &["pack-refs", "--all"]);
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(root.join(".git/config"))
        .unwrap();
    file.write_all(config.as_bytes()).unwrap();
}

#[tokio::test]
// The listing it compares with asks git about each branch, which on Windows
// can take longer than the five minutes a command has. Nothing in what is
// tested depends on the system.
#[cfg_attr(windows, ignore = "git needs minutes for so many branches")]
async fn no_branch_is_lost_or_added_past_the_output_caps() {
    let dir = tempdir().unwrap();
    // The listing passes the usual cap and what is made from it does not.
    many(dir.path(), 6_000);
    let workspace = GitWorkspace::new();
    let status = same(&workspace, dir.path()).await;
    assert_eq!(status["branches"].as_array().unwrap().len(), 6_002);
    // One in the middle moves: only that one is asked about, by name.
    let name = "a-branch-with-a-long-name-as-tools-make-them/03000";
    git(dir.path(), &["branch", "-q", "-f", name, "base"]);
    assert_eq!(
        branch(&same(&workspace, dir.path()).await, name)["ahead"],
        0
    );

    // Both pass it, and are cut at the same byte.
    let dir = tempdir().unwrap();
    many(dir.path(), 12_000);
    let workspace = GitWorkspace::new();
    let status = same(&workspace, dir.path()).await;
    assert!(status["branches"].as_array().unwrap().len() < 12_000);
}

#[test]
fn what_is_remembered_is_bounded_and_goes_stale() {
    let compared = Compared::default();
    let known = |pairs: usize| Known {
        since: Instant::now(),
        tracks: Arc::new(
            (0..pairs)
                .map(|pair| ((pair.to_string(), String::new()), "[ahead 1]".to_owned()))
                .collect(),
        ),
    };
    let path = |index: usize| PathBuf::from(format!("/{index}"));
    for index in 0..=MAX_REPOSITORIES {
        compared.remember(&path(index), known(index + 1));
        assert_eq!(compared.recall(&path(0)).tracks.len(), 1);
    }
    // The one used longest ago made room; no other answers for it.
    assert_eq!(compared.recall(&path(1)).tracks.len(), 0);
    assert_eq!(compared.recall(&path(2)).tracks.len(), 3);
    compared.remember(&path(2), known(MAX_PAIRS + 1));
    assert_eq!(compared.recall(&path(2)).tracks.len(), 0);
    if let Some(since) = Instant::now().checked_sub(MAX_AGE) {
        compared.remember(&path(3), Known { since, ..known(1) });
        assert_eq!(compared.recall(&path(3)).tracks.len(), 0);
    }
}

#[tokio::test]
async fn a_branch_that_moves_during_the_comparison_is_not_remembered() {
    let dir = tempdir().unwrap();
    let [_, _, clone] = cloned(dir.path());
    git(&clone, &["branch", "-q", "--track", "still", "origin/main"]);
    let workspace = GitWorkspace::new();
    let cancel = CancellationToken::new();
    let place = workspace.place(&clone, &cancel).await.unwrap();
    let listed = workspace.list_refs(&clone, &cancel).await.unwrap();
    commit(&clone, "between the listing and the comparison");
    let branches = workspace.branches(&clone, &place, &listed, &cancel).await;
    branches.unwrap();
    assert_eq!(pairs(&workspace), 1, "only the branch that stayed");
    same(&workspace, &clone).await;
    git(&clone, &["reset", "-q", "--hard", "HEAD~1"]);
    let status = same(&workspace, &clone).await;
    assert_eq!(branch(&status, "main")["ahead"], 0);
}

#[tokio::test]
async fn a_cancel_or_a_failure_ends_the_status() {
    let dir = tempdir().unwrap();
    let [_, _, clone] = cloned(dir.path());
    let workspace = GitWorkspace::new();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = workspace.status(&clone, &cancel).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Cancelled);
    // A ref whose commit is not there fails the listing, now as before.
    let missing = "1234567890123456789012345678901234567890\n";
    fs::write(clone.join(".git/refs/heads/broken"), missing).unwrap();
    let expected = before(&workspace, &clone).await;
    let status = workspace.status(&clone, &CancellationToken::new()).await;
    match (expected, status) {
        (Ok(expected), Ok(status)) => assert_eq!(status, expected),
        (Err(expected), Err(status)) => assert_eq!(status.message, expected.message),
        (expected, status) => panic!("{expected:?} before, {status:?} now"),
    }
    assert!(!clone.join(".git/index.lock").exists());
}
