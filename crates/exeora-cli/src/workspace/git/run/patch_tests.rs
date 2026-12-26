//! A patch that stops at its cap is the start of the whole one, says whether
//! it was cut, and leaves nothing running.

use super::super::tests_v2::{git, init};
use super::*;
use std::{fs, time::Instant};
use tempfile::tempdir;

/// Numbers that look random and are the same on every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }

    fn content(&mut self) -> Vec<u8> {
        const PIECES: [&[u8]; 9] = [
            b"let value = 1;",
            b"a",
            "é日本😀".as_bytes(),
            b"\xff\xc3",
            b"\r",
            b"@@ -1 +1 @@",
            b"diff --git a/x b/x",
            b"Binary files a and b differ",
            b" ",
        ];
        let mut content = Vec::new();
        for _ in 0..self.roll(40) {
            for _ in 0..self.roll(6) {
                content.extend(PIECES[self.roll(PIECES.len())]);
            }
            content.push(b'\n');
        }
        match self.roll(8) {
            0 => content.push(0),
            1 => content.extend(b"no line end"),
            _ => {}
        }
        content
    }
}

/// Two commits, staged and unstaged changes, and a new file.
fn repository(root: &Path, dice: &mut Dice) {
    init(root);
    let names = ["a.txt", "b c.txt", "é.txt", "dir/d.txt", "dir/e.bin", "f"];
    fs::create_dir(root.join("dir")).unwrap();
    for step in 0..4 {
        for name in names {
            match dice.roll(5) {
                0 if step > 0 => drop(fs::remove_file(root.join(name))),
                1 => {}
                _ => fs::write(root.join(name), dice.content()).unwrap(),
            }
        }
        fs::write(root.join("always.txt"), format!("{step}\n")).unwrap();
        if step < 3 {
            git(root, &["add", "-A"]);
        }
        if step < 2 {
            git(root, &["commit", "-qm", "step"]);
        }
    }
    fs::write(root.join("new.txt"), dice.content()).unwrap();
}

#[tokio::test]
async fn is_the_start_of_the_whole_patch_at_any_limit() {
    const FLAGS: [&str; 5] = [
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "-M",
        "--relative",
    ];
    let commands: [&[&str]; 5] = [
        &["diff"],
        &["diff", "--cached"],
        &["diff", "HEAD~", "HEAD"],
        &["diff-tree", "-r", "-p", "--no-commit-id", "--root", "HEAD~"],
        &["diff", "--no-index", NULL_DEVICE, "new.txt"],
    ];
    let workspace = GitWorkspace::new();
    let cancel = CancellationToken::new();
    let mut dice = Dice(0x10);
    let mut cut = 0;
    for round in 0..6 {
        let dir = tempdir().unwrap();
        let root = dir.path();
        repository(root, &mut dice);
        for command in commands {
            let (name, rest) = command.split_first().unwrap();
            // The flags go before the paths.
            let args = [&[*name][..], &FLAGS, rest].concat();
            let whole = workspace.run(root, &args, None, &cancel).await.unwrap();
            let length = whole.stdout.len();
            let near = [length.saturating_sub(1), length, length + 1];
            let limits = near
                .into_iter()
                .chain((0..4).map(|_| dice.roll(length + 1)));
            for limit in limits.collect::<Vec<_>>() {
                let case = format!("round {round}, {args:?}, {limit} of {length}");
                let part = workspace
                    .run_patch(limit, root, &args, &cancel)
                    .await
                    .unwrap();
                assert!(
                    part.stdout == whole.stdout[..length.min(limit + 1)],
                    "{case}"
                );
                let (text, truncated) = bounded_patch(&part.stdout, limit);
                let start = &whole.stdout[..length.min(limit)];
                assert_eq!(text, String::from_utf8_lossy(start), "{case}");
                assert_eq!(truncated, length > limit, "{case}");
                if truncated {
                    assert!(part.success, "{case}");
                    cut += 1;
                } else {
                    assert_eq!(part.success, whole.success, "{case}");
                    assert_eq!(part.code, whole.code, "{case}");
                    assert_eq!(part.stderr, whole.stderr, "{case}");
                }
            }
        }
    }
    assert!(cut > 60, "only {cut} were cut");
}

#[tokio::test]
async fn every_patch_says_that_it_was_cut_only_past_the_cap() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    git(root, &["commit", "-qm", "empty", "--allow-empty"]);
    fs::write(root.join("a.txt"), "old").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "old"]);
    let workspace = GitWorkspace::new();
    let act = async |action: Value| {
        let cancel = CancellationToken::new();
        workspace.execute(root, action, cancel).await.unwrap()
    };
    const CONTEXT: usize = 200_000;
    let working = |action| json!({ "action": action, "area": "working", "path": "a.txt" });
    let new = |action| json!({ "action": action, "area": "working", "path": "new.txt" });
    let reset = "reset -q --hard";
    let uncommit = "reset -q --hard HEAD~";
    // The question and its cap, git's step after the file is written, and the
    // way back.
    let cases = [
        (working("diff"), MAX_GIT_OUTPUT, "status", reset),
        (working("diff_all"), MAX_GIT_OUTPUT, "status", reset),
        (new("diff"), MAX_GIT_OUTPUT, "status", "clean -qf"),
        (new("diff_all"), MAX_GIT_OUTPUT, "status", "clean -qf"),
        (
            json!({ "action": "diff_all", "area": "staged" }),
            MAX_GIT_OUTPUT,
            "add .",
            reset,
        ),
        (
            json!({ "action": "staged_context" }),
            CONTEXT,
            "add .",
            reset,
        ),
        (
            json!({ "action": "commit_diff" }),
            MAX_GIT_OUTPUT,
            "commit -qam big",
            uncommit,
        ),
        (
            json!({ "action": "range_diff", "base": "HEAD~" }),
            MAX_GIT_OUTPUT,
            "commit -qam big",
            uncommit,
        ),
        (
            json!({ "action": "range_context", "base": "HEAD~" }),
            CONTEXT,
            "commit -qam big",
            uncommit,
        ),
    ];
    let step = |line: &str| git(root, &line.split(' ').collect::<Vec<_>>());
    for (action, cap, before, after) in cases {
        let file = action["path"].as_str().unwrap_or("a.txt").to_owned();
        let ask = async |bytes: usize| {
            // One line without an end: each byte more is one byte more.
            fs::write(root.join(&file), "x".repeat(bytes)).unwrap();
            step(before);
            let mut action = action.clone();
            if action["action"] == "commit_diff" {
                let cancel = CancellationToken::new();
                let head = workspace.resolve(root, "HEAD", &cancel).await.unwrap();
                action["oid"] = json!(head);
            }
            let answer = act(action).await;
            step(after);
            answer
        };
        let one = ask(1).await["patch"].as_str().unwrap().len();
        for (length, truncated) in [
            (cap - 1, false),
            (cap, false),
            (cap + 1, true),
            (2 * cap, true),
        ] {
            let answer = ask(1 + length - one).await;
            let case = format!("{action} with {length} bytes");
            let kept = answer["patch"].as_str().unwrap().len();
            assert_eq!(kept, length.min(cap), "{case}");
            assert_eq!(answer["truncated"], truncated, "{case}");
        }
    }
}

/// A folder for scripts that would go on. Nothing but the test ends them
/// early, and if it fails to, they end themselves: they stop when a file says
/// so, which this one writes for a test that failed, and after a while anyway.
struct Folder(tempfile::TempDir);

impl Folder {
    fn new() -> Self {
        Self(tempdir().unwrap())
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    /// Fails while a script goes on, or when it came to its own end.
    async fn assert_ended_early(&self) {
        let size = || fs::metadata(self.root().join("alive")).map_or(0, |file| file.len());
        let before = size();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(size(), before, "it is still running");
        assert!(!self.root().join("finished").exists(), "nothing ended it");
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        // No signal: the id of its group could belong to somebody else by now.
        let _ = fs::write(self.root().join("stop"), "");
        let asked = Instant::now();
        while !self.root().join("finished").exists() && asked.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Goes on for at least twenty seconds, far more than a test needs, and
/// `print`s all the while.
fn goes_on(print: &str) -> String {
    format!(
        "i=0; while [ $i -lt 200 ] && [ ! -e stop ]; do {print} echo x >> alive; sleep 0.1; \
         i=$((i+1)); done; echo x > finished"
    )
}

/// Runs a script as git's own child, which is how a filter runs.
async fn script(
    root: &Path,
    script: &str,
    kept: Kept,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<GitOutput, ExeoraError> {
    let alias = format!("alias.script=!{script}");
    let args = ["-c", alias.as_str(), "script"];
    let run = run_git_keeping(kept, root, &args, None, &[], timeout, cancel);
    tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .expect("git was not stopped")
}

const LONG: Duration = Duration::from_secs(300);

#[tokio::test]
async fn git_that_goes_on_is_stopped_at_the_limit_with_what_it_started() {
    let folder = Folder::new();
    let cancel = CancellationToken::new();
    // The second one goes on when nobody reads it any more.
    for ignores in ["", "trap '' PIPE; "] {
        let printed = "0123456789".repeat(100);
        let prints = goes_on("echo 0123456789 2>/dev/null;");
        let long = format!("{ignores}echo {printed}; {prints}");
        let output = script(folder.root(), &long, Kept::StopAt(1_000), LONG, &cancel)
            .await
            .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout.len(), 1_000);
        folder.assert_ended_early().await;
    }
}

#[tokio::test]
async fn a_failure_counts_unless_the_limit_was_reached() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let cancel = CancellationToken::new();
    let fails = "printf 0123456789; echo broken >&2; exit 3";
    for limit in [11, 1_000] {
        let output = script(root, fails, Kept::StopAt(limit), LONG, &cancel)
            .await
            .unwrap();
        assert!(!output.success);
        assert_eq!(output.stdout, b"0123456789");
        let error = ensure_success(&output).unwrap_err();
        assert!(error.message.contains("broken"), "{}", error.message);
    }
    // Whichever is seen first, its end or the limit.
    for _ in 0..20 {
        for limit in [1, 10] {
            let output = script(root, fails, Kept::StopAt(limit), LONG, &cancel)
                .await
                .unwrap();
            assert!(output.success);
            assert_eq!(output.stdout, b"0123456789"[..limit]);
        }
    }
    // Much on stderr does not hold it up.
    let noisy = "i=0; while [ $i -lt 5000 ]; do echo 'warning: something about a file' >&2; i=$((i+1)); done; printf 0123456789";
    let output = script(root, noisy, Kept::StopAt(10), LONG, &cancel)
        .await
        .unwrap();
    assert!(output.success);
    assert_eq!(output.stdout, b"0123456789");
}

#[tokio::test]
async fn the_timeout_and_a_cancel_still_end_it_before_the_limit() {
    let folder = Folder::new();
    let root = folder.root();
    let quiet = format!("printf 0123456789; {}", goes_on(""));
    let cancel = CancellationToken::new();
    let started = Instant::now();
    let second = Duration::from_secs(1);
    let error = script(root, &quiet, Kept::StopAt(11), second, &cancel)
        .await
        .err()
        .expect("no timeout");
    assert_eq!(error.code, ErrorCode::ToolTimeout);
    assert!(started.elapsed() >= second);
    folder.assert_ended_early().await;

    tokio::spawn({
        let cancel = cancel.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel.cancel();
        }
    });
    let error = script(root, &quiet, Kept::StopAt(11), LONG, &cancel)
        .await
        .err()
        .expect("no cancel");
    assert_eq!(error.code, ErrorCode::Cancelled);
    folder.assert_ended_early().await;
}
