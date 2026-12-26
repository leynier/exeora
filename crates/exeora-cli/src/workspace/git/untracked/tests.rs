//! One `git diff` for many untracked files against a process for each, on
//! everything that could tell the two apart.

use super::{super::tests_v2::init, *};
use crate::workspace::git::{
    diff::PATCH_FLAGS,
    run::{bounded_patch, ensure_success},
    tests_v2::git,
};
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::fs;
use tempfile::tempdir;

fn write(root: &Path, name: &str, content: impl AsRef<[u8]>) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// Enough plain files, named to sort before the rest, for a batch.
fn plain(root: &Path, folder: &str) {
    for file in 0..MIN_BATCH {
        write(root, &format!("{folder}/{file}.txt"), format!("{file}\n"));
    }
}

async fn listed(workspace: &GitWorkspace, root: &Path) -> Vec<u8> {
    let args = [
        "ls-files",
        "--others",
        "--exclude-standard",
        "-z",
        "--",
        ".",
    ];
    let cancel = CancellationToken::new();
    workspace
        .run(root, &args, None, &cancel)
        .await
        .unwrap()
        .stdout
}

/// `diff_all` as it was: a process for each untracked file.
async fn one_by_one(workspace: &GitWorkspace, root: &Path) -> Result<Value, ExeoraError> {
    let cancel = CancellationToken::new();
    let mut args = vec!["diff"];
    args.extend(PATCH_FLAGS);
    args.extend(["--", "."]);
    let output = workspace
        .run_patch(MAX_GIT_OUTPUT, root, &args, &cancel)
        .await?;
    ensure_success(&output)?;
    let mut patch = output.stdout;
    let mut omitted = false;
    let listed = listed(workspace, root).await;
    let files = listed.split(|byte| *byte == 0).filter(|e| !e.is_empty());
    // Several at a time, only so that the tests end sooner; read in order.
    'files: for some in files.collect::<Vec<_>>().chunks(16) {
        let shown = join_all(some.iter().map(async |entry| {
            let relative = String::from_utf8_lossy(entry);
            workspace.untracked_patch(root, &relative, &cancel).await
        }));
        for file in shown.await {
            if patch.len() >= MAX_GIT_OUTPUT {
                omitted = true;
                break 'files;
            }
            patch.extend_from_slice(&file?.stdout);
        }
    }
    let (patch, truncated) = bounded_patch(&patch, MAX_GIT_OUTPUT);
    Ok(json!({
        "kind": "diff_all",
        "area": "working",
        "patch": patch,
        "truncated": truncated,
        "untrackedOmitted": omitted,
    }))
}

/// Both ways must answer the same, and `batched` says whether the first files
/// that may go together do.
async fn same(root: &Path, batched: bool, case: &str) -> Result<Value, String> {
    let workspace = GitWorkspace::new();
    let cancel = CancellationToken::new();
    let before = one_by_one(&workspace, root)
        .await
        .map_err(|error| error.message);
    let after = workspace
        .diff_all(root, "working", &cancel)
        .await
        .map_err(|error| error.message);
    assert!(before == after, "{case}: {before:#?}\n{after:#?}");

    let batching = workspace.batching(root, &cancel).await.unwrap();
    let mut shown = false;
    if let Some(Batching { empty_blob, .. }) = batching {
        let listed = listed(&workspace, root).await;
        let files = listed
            .split(|byte| *byte == 0)
            .filter(|entry| root.join(String::from_utf8_lossy(entry).as_ref()).is_file())
            .take(MIN_BATCH)
            .collect::<Vec<_>>();
        shown = workspace
            .batch_patch(root, empty_blob, &files, MAX_GIT_OUTPUT - 1, &cancel)
            .await
            .unwrap()
            .is_some();
    }
    assert_eq!(shown, batched, "{case}");
    after
}

/// A repository with attributes, a tracked change and awkward new files.
fn awkward(root: &Path, format: &str) {
    let format = format!("--object-format={format}");
    git(root, &["init", "-q", "-b", "main", &format]);
    write(
        root,
        ".gitattributes",
        "*.crlf text eol=crlf\n*.text text\n*.auto text=auto\n*.nodiff -diff\n*.bin binary\n\
         *.driver diff=driver\n*.ident ident\n*.wide working-tree-encoding=UTF-16LE\n",
    );
    write(root, "tracked.txt", "one\n");
    write(root, "sub/tracked.txt", "one\n");
    git(root, &["add", "."]);
    write(root, "tracked.txt", "two\n");

    for name in [
        "a.txt",
        "a/b.txt",
        "a-b.txt",
        "-dash",
        "--stat",
        "sp ace",
        "ñandú 日本.txt",
        "[glob]",
        "#hash",
        "!bang",
        "diff",
        "sub/deep/er/file",
    ] {
        write(root, name, "line\n");
    }
    #[cfg(unix)]
    for name in [
        "-",
        ":colon",
        ":(top)magic",
        "tab\tbed",
        "new\nline",
        "quo\"te",
        "back\\slash",
        "gl*b?",
        "nul",
    ] {
        write(root, name, "line\n");
    }
    for name in ["x.crlf", "x.text", "x.auto", "x.none"] {
        write(root, name, "one\r\ntwo\r\n");
        write(root, &format!("mixed.{name}"), "one\r\ntwo\nthree");
        write(root, &format!("lf.{name}"), "one\ntwo\n");
    }
    write(root, "x.wide", [b'h', 0, b'i', 0, b'\n', 0]);
    write(root, "x.ident", "$Id: 123 $\n");
    write(root, "sub/.gitattributes", "*.own -diff\n");
    write(root, "sub/x.own", "line\n");
    write(root, "sub/x.nodiff", "line\n");
    write(root, "empty", "");
    write(root, "blank", "\n\n\n");
    write(root, "no-final", "one\ntwo");
    write(root, "binary", b"a\0b");
    write(root, "latin1", b"\xe9t\xe9\n");
    for name in ["x.nodiff", "x.bin", "x.driver"] {
        write(root, name, "line\n");
    }
    write(
        root,
        "patch",
        "diff --git a/a b/a\ndeleted file mode 100644\n--- a/a\n\rdiff --git\n",
    );
    write(root, "copy-of-patch", "one\n");
    // Repositories inside, with and without a commit, listed as `path/`.
    for name in ["nested", "zz-nested"] {
        write(root, &format!("{name}/file"), "line\n");
        init(&root.join(name));
    }
    git(&root.join("nested"), &["add", "."]);
    git(&root.join("nested"), &["commit", "-q", "-m", "inside"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        symlink("nowhere", root.join("m-dangling")).unwrap();
        symlink("a", root.join("m-folder")).unwrap();
        symlink("a.txt", root.join("m-file")).unwrap();
        write(root, "run.sh", "#!/bin/sh\n");
        fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[tokio::test]
async fn awkward_files_read_the_same_under_every_setting() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    awkward(root, "sha1");
    let all = same(root, true, "no commit yet").await.unwrap();
    let patch = all["patch"].as_str().unwrap();
    assert!(patch.contains("+++ b/a.txt\n") && patch.contains("Binary files /dev/null"));
    assert!(patch.contains("tracked.txt"));
    git(root, &["commit", "-q", "-m", "first"]);
    same(root, true, "a commit").await.unwrap();
    fs::write(root.join(".git/info/attributes"), "blank -diff\n").unwrap();
    same(root, true, "attributes of the clone").await.unwrap();

    for (name, value, batched) in [
        ("diff.noprefix", "true", true),
        ("diff.mnemonicPrefix", "true", false),
        ("diff.srcPrefix", "old/", true),
        ("diff.dstPrefix", "new/", true),
        ("diff.external", "false", true),
        ("diff.driver.command", "false", true),
        ("diff.driver.textconv", "false", true),
        ("diff.driver.binary", "true", true),
        ("diff.driver.xfuncname", "^l", true),
        ("diff.renames", "copies", true),
        ("diff.relative", "true", true),
        ("diff.context", "9", true),
        ("diff.algorithm", "patience", true),
        ("diff.suppressBlankEmpty", "true", true),
        ("diff.autoRefreshIndex", "false", true),
        ("diff.orderFile", "order", false),
        ("core.quotePath", "false", true),
        ("core.autocrlf", "true", true),
        ("core.autocrlf", "input", true),
        ("core.autocrlf", "false", true),
        ("core.eol", "crlf", true),
        ("core.safecrlf", "true", true),
        ("core.safecrlf", "warn", true),
        ("core.fileMode", "false", true),
        ("core.symlinks", "false", true),
        ("core.ignoreCase", "true", true),
        ("core.abbrev", "40", true),
        ("core.abbrev", "4", true),
        ("core.bigFileThreshold", "1", true),
        ("core.preloadIndex", "false", true),
        ("core.untrackedCache", "true", true),
        ("core.fsmonitor", "false", true),
        ("core.splitIndex", "true", true),
        ("index.version", "4", true),
        ("color.ui", "always", true),
    ] {
        // Each starts git a hundred times or so, which takes Windows half a
        // minute. There, the ones that have to do with its files are enough.
        let of_files = matches!(
            name,
            "core.autocrlf" | "core.eol" | "core.fileMode" | "core.symlinks"
        );
        if cfg!(windows) && !of_files {
            continue;
        }
        write(root, "order", "sub/*\n");
        // Before the change to it, so that the first diff works under it too.
        git(root, &["config", name, value]);
        let _ = same(root, batched, &format!("{name}={value}")).await;
        git(root, &["config", "--unset", name]);
    }
}

#[tokio::test]
async fn other_kinds_of_repository_read_the_same() {
    let dir = tempdir().unwrap();
    let sha256 = dir.path().join("sha256");
    fs::create_dir(&sha256).unwrap();
    awkward(&sha256, "sha256");
    same(&sha256, true, "sha256").await.unwrap();

    let main = dir.path().join("main");
    fs::create_dir(&main).unwrap();
    awkward(&main, "sha1");
    git(&main, &["commit", "-q", "-m", "first"]);
    // Below the top of the repository, `--no-index` sees no attributes of it.
    plain(&main, "sub");
    same(&main.join("sub"), false, "a subdirectory")
        .await
        .unwrap();

    // Entries that the user's own index holds as intent to add.
    git(&main, &["add", "-N", "a.txt", "empty", "sub/deep"]);
    same(&main, true, "intent to add").await.unwrap();
    git(&main, &["update-index", "--split-index"]);
    same(&main, true, "split index").await.unwrap();

    let linked = dir.path().join("linked");
    git(
        &main,
        &["worktree", "add", "-q", linked.to_str().unwrap(), "HEAD"],
    );
    plain(&linked, "new");
    write(&linked, "x.crlf", "one\r\n");
    same(&linked, true, "a linked worktree").await.unwrap();

    // The attributes are in the index and not on disk.
    for index in ["--no-sparse-index", "--sparse-index"] {
        git(&linked, &["sparse-checkout", "set", "--cone", index, "new"]);
        write(&linked, "sub/x.nodiff", "outside\n");
        same(&linked, true, index).await.unwrap();
        git(&linked, &["sparse-checkout", "disable"]);
    }
    git(
        &linked,
        &["sparse-checkout", "set", "--no-cone", "/new/", "/sub/"],
    );
    assert!(!linked.join(".gitattributes").exists());
    write(&linked, "new/x.nodiff", "line\n");
    write(&linked, "new/x.crlf", "line\r\n");
    same(&linked, true, "attributes not checked out")
        .await
        .unwrap();

    let outer = dir.path().join("outer");
    fs::create_dir(&outer).unwrap();
    init(&outer);
    git(
        &outer,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "--quiet",
            "add",
            main.to_str().unwrap(),
            "module",
        ],
    );
    plain(&outer, "a");
    plain(&outer, "z");
    plain(&outer.join("module"), "inside");
    same(&outer, true, "with a submodule").await.unwrap();
    same(&outer.join("module"), true, "in a submodule")
        .await
        .unwrap();
}

/// Lines of `size` bytes in all.
fn text(size: usize) -> Vec<u8> {
    let mut text = b"0123456789abcde\n".repeat(size / 16 + 1);
    text.truncate(size);
    text
}

#[tokio::test]
async fn stops_at_the_same_file_and_byte_when_the_cap_is_reached() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    let flags = |all: &Value| {
        (
            all["truncated"].as_bool().unwrap(),
            all["untrackedOmitted"].as_bool().unwrap(),
        )
    };
    for file in 10..30 {
        write(root, &format!("{file}.txt"), text(60_000));
    }
    let all = same(root, true, "files left out").await.unwrap();
    assert_eq!(flags(&all), (true, true));
    // The last file is the one that passes the cap.
    let last = all["patch"].as_str().unwrap().rfind("+++ b/").unwrap();
    let last: u32 = all["patch"].as_str().unwrap()[last + 6..last + 8]
        .parse()
        .unwrap();
    for file in last + 1..30 {
        fs::remove_file(root.join(format!("{file}.txt"))).unwrap();
    }
    let all = same(root, true, "the last one passes").await.unwrap();
    assert_eq!(flags(&all), (true, false));

    // To the byte: at the cap, one short of it and one past it, with and
    // without another file after it.
    let name = format!("{last}.txt");
    write(root, &name, "x");
    let without = same(root, true, "short of the cap").await.unwrap();
    // One line and no newline at its end: each byte more is one byte more.
    let short = MAX_GIT_OUTPUT - without["patch"].as_str().unwrap().len();
    for (extra, cut) in [(0, false), (1, false), (2, true)] {
        write(root, &name, "x".repeat(short + extra));
        for (after, omitted) in [(false, false), (true, extra > 0)] {
            if after {
                write(root, "zz.txt", "after\n");
            }
            let case = format!("{extra} more, another after: {after}");
            let all = same(root, true, &case).await.unwrap();
            // Another file after one that stops short of the cap passes it.
            let cut = cut || (after && extra == 0);
            assert_eq!(flags(&all), (cut, omitted), "{case}");
        }
        fs::remove_file(root.join("zz.txt")).unwrap();
    }

    // Large files on their own, first and in between, and large binaries.
    write(root, "00.txt", text(1_000_000));
    same(root, true, "one file fills it").await.unwrap();
    write(root, "00.txt", text(700_000));
    write(root, "15.txt", text(1_200_000));
    same(root, true, "a large file in between").await.unwrap();
    for file in 10..30 {
        write(root, &format!("{file}.txt"), vec![0; 200_000]);
    }
    same(root, true, "binaries").await.unwrap();

    // The tracked changes alone reach the cap.
    git(root, &["add", "00.txt"]);
    write(root, "00.txt", vec![b'\n'; 1_000_000]);
    let all = same(root, true, "tracked changes fill it").await.unwrap();
    assert_eq!(flags(&all), (true, true));
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_that_cannot_be_shown_ends_the_same() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    plain(root, "a");
    plain(root, "z");
    let secret = root.join("m.txt");
    write(root, "m.txt", "secret\n");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it all the same.
    if fs::read(&secret).is_err() {
        let error = same(root, true, "unreadable").await.unwrap_err();
        assert!(error.contains("m.txt"), "{error}");
    }
    fs::remove_file(&secret).unwrap();

    // Not every filesystem takes a name that is not UTF-8.
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::OsStr::from_bytes(b"m\xff.txt");
    if fs::write(root.join(name), "line\n").is_ok() {
        same(root, true, "invalid UTF-8").await.unwrap();
    }
}

#[tokio::test]
async fn a_file_gone_since_the_listing_is_left_out_as_before() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    plain(root, "a");
    plain(root, "b");
    let workspace = GitWorkspace::new();
    let cancel = CancellationToken::new();
    let listed = listed(&workspace, root).await;
    fs::remove_file(root.join("a/3.txt")).unwrap();
    fs::remove_file(root.join("b/3.txt")).unwrap();
    fs::create_dir(root.join("b/3.txt")).unwrap();
    write(root, "b/4.txt", "changed\n");

    let mut before = Vec::new();
    let files = listed.split(|byte| *byte == 0).filter(|e| !e.is_empty());
    let files = files.collect::<Vec<_>>();
    for file in &files {
        let relative = String::from_utf8_lossy(file);
        let output = workspace.untracked_patch(root, &relative, &cancel).await;
        before.extend(output.unwrap().stdout);
    }
    let mut after = Vec::new();
    let omitted = workspace.append_untracked(root, &listed, &mut after, &cancel);
    assert!(!omitted.await.unwrap());
    assert_eq!(before, after);

    // Gone after they were looked at: the batch says so and takes nothing.
    for room in [MAX_GIT_OUTPUT - 1, 700] {
        let batch = workspace.batch_patch(root, &EMPTY_BLOB_SHA1, &files, room, &cancel);
        assert!(batch.await.unwrap().is_none());
    }
}

#[test]
fn takes_a_batch_only_if_every_file_is_new() {
    let one = b"diff --git a/a b/a\nnew file mode 100644\nindex 0..1\n".to_vec();
    let gone = b"diff --git a/a b/a\ndeleted file mode 100644\nindex 1..0\n".to_vec();
    let two = [one.clone(), one.clone()].concat();
    let size = one.len();
    assert_eq!(cut_batch(two.clone(), 2, 900), Some((two.clone(), 2)));
    assert_eq!(cut_batch(two.clone(), 2, size), Some((one.clone(), 1)));
    assert_eq!(
        cut_batch(two.clone(), 2, size + 1),
        Some((two.clone(), 2)),
        "the file that passes the room is whole"
    );
    // One is missing, one too many, one was deleted.
    assert_eq!(cut_batch(two.clone(), 3, 900), None);
    assert_eq!(cut_batch(two.clone(), 3, two.len()), None);
    assert_eq!(cut_batch(two, 1, 900), None);
    assert_eq!(cut_batch([one, gone].concat(), 2, 900), None);
    assert_eq!(cut_batch(Vec::new(), 2, 900), None);
}

/// A clean filter that logs each run and changes what it is given.
#[cfg(unix)]
#[tokio::test]
async fn a_filter_runs_as_often_as_before() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("repository");
    let log = dir.path().join("log");
    fs::create_dir(&root).unwrap();
    init(&root);
    plain(&root, "a");
    plain(&root, "b");
    plain(&root, "c");
    write(&root, "b/large.pack", "filtered\n");
    write(&root, "c/3.pack", "filtered\n");
    // A name that is an attribute's value elsewhere.
    write(&root, "unspecified", "line\n");
    write(&root, ".gitattributes", "*.pack filter=log\n");
    let clean = format!("sh -c 'echo run >> \"{}\"; tr a-z A-Z'", log.display());
    for required in ["false", "true"] {
        git(&root, &["config", "filter.log.clean", &clean]);
        git(&root, &["config", "filter.log.required", required]);
        let workspace = GitWorkspace::new();
        let _ = fs::remove_file(&log);
        let before = one_by_one(&workspace, &root).await.unwrap();
        let runs = fs::read(&log).unwrap();
        assert!(!runs.is_empty());
        fs::remove_file(&log).unwrap();
        let cancel = CancellationToken::new();
        let after = workspace.diff_all(&root, "working", &cancel).await.unwrap();
        assert_eq!(before, after);
        assert_eq!(runs, fs::read(&log).unwrap());
        assert!(after["patch"].as_str().unwrap().contains("+FILTERED"));

        // One that fails, which only a required one passes on.
        git(&root, &["config", "filter.log.clean", "false"]);
        let failed = same(&root, true, required).await;
        assert_eq!(failed.is_err(), required == "true");
    }
}
