//! What meets what, and that what meets never runs at the same time.

use super::{MAX_REMOTE, Turns, reach::*};
use crate::{error::ErrorCode, protocol::now_ms, testing::git};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::{TempDir, tempdir};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// A folder for repositories, by a path that git takes as well.
fn place() -> (TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let path = fs::canonicalize(dir.path()).unwrap();
    (dir, text(&path).into())
}

fn text(path: &Path) -> String {
    // Git does not take the `\\?\` that Windows puts before a canonical path.
    let text = path.to_str().unwrap();
    text.strip_prefix(r"\\?\").unwrap_or(text).to_owned()
}

/// A repository with one commit.
fn repository(root: &Path) {
    fs::create_dir_all(root.join("folder")).unwrap();
    fs::write(root.join("folder/file"), "one\n").unwrap();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "Exeora Test"]);
    git(root, &["config", "user.email", "test@exeora.dev"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "one"]);
}

fn worktree(root: &Path, at: &Path, branch: &str) {
    git(root, &["worktree", "add", "-q", "-b", branch, &text(at)]);
}

fn submodule(root: &Path, source: &Path, path: &str) {
    let allow = "protocol.file.allow=always";
    let source = text(source);
    git(
        root,
        &["-c", allow, "submodule", "--quiet", "add", &source, path],
    );
    git(root, &["commit", "-q", "-m", "submodule"]);
}

fn reach(root: &Path) -> Reach {
    Reach::look(root, &Remotes::Unused)
}

#[track_caller]
fn meet(places: &[&Path]) {
    for one in places {
        for other in places {
            assert_ne!(reach(one), Reach::Everything, "{one:?}");
            assert!(reach(one).meets(&reach(other)), "{one:?} {other:?}");
        }
    }
}

#[track_caller]
fn apart(one: &Path, other: &Path) {
    assert!(!reach(one).meets(&reach(other)), "{one:?} {other:?}");
    assert!(!reach(other).meets(&reach(one)), "{other:?} {one:?}");
}

#[test]
fn worktrees_and_folders_of_one_repository_meet() {
    let (_dir, at) = place();
    let [main, other] = ["app", "app2"].map(|name| at.join(name));
    repository(&main);
    repository(&other);
    let [first, second] = ["first", "second"].map(|name| at.join("trees").join(name));
    worktree(&main, &first, "first");
    worktree(&main, &second, "second");
    fs::create_dir(main.join("empty")).unwrap();

    meet(&[
        &main,
        &main.join("folder"),
        &main.join("empty"),
        &first,
        &second.join("folder"),
    ]);
    for place in [&main, &main.join("folder"), &first, &second] {
        apart(place, &other);
    }
}

#[test]
fn a_bare_repository_meets_its_worktrees() {
    let (_dir, at) = place();
    repository(&at.join("seed"));
    let project = at.join("project");
    fs::create_dir(&project).unwrap();
    let [seed, bare] = [at.join("seed"), project.join(".bare")].map(|path| text(&path));
    git(&at, &["clone", "-q", "--bare", &seed, &bare]);
    let bare = project.join(".bare");
    worktree(&bare, &at.join("one"), "one");
    worktree(&bare, &at.join("two"), "two");
    fs::write(project.join(".git"), "gitdir: ./.bare\n").unwrap();

    meet(&[&bare, &at.join("one"), &at.join("two"), &project]);
    apart(&at.join("one"), &at.join("seed"));
}

#[test]
fn a_submodule_meets_the_repositories_that_have_it() {
    let (_dir, at) = place();
    let [source, main] = ["source", "main"].map(|name| at.join(name));
    repository(&source);
    repository(&main);
    submodule(&main, &source, "module");
    let tree = at.join("tree");
    worktree(&main, &tree, "tree");
    let allow = "protocol.file.allow=always";
    git(
        &tree,
        &["-c", allow, "submodule", "--quiet", "update", "--init"],
    );

    meet(&[&main, &main.join("folder"), &main.join("module"), &tree]);
    meet(&[&main, &tree, &tree.join("module"), &tree.join("folder")]);
    apart(&source, &main);

    // One whose git directory is not inside the outer one.
    let loose = at.join("loose");
    worktree(&source, &loose, "loose");
    let inside = main.join("inside");
    worktree(&source, &inside, "inside");
    let modules = fs::read_to_string(main.join(".gitmodules")).unwrap();
    let inside = "[submodule \"inside\"]\n\tpath = \"inside\" ; here\n\turl = ../source\n";
    fs::write(main.join(".gitmodules"), modules + inside).unwrap();
    meet(&[&main.join("folder"), &loose, &source]);
}

#[test]
fn nested_repositories_meet_only_the_outer_one() {
    let (_dir, at) = place();
    let outer = at.join("outer");
    let [one, two] = ["one", "deep/two"].map(|name| outer.join(name));
    repository(&one);
    repository(&two);
    fs::create_dir(outer.join("plain")).unwrap();

    // First a folder that is no repository, and then one that is.
    for made in [false, true] {
        if made {
            repository(&outer);
        }
        meet(&[&outer, &one]);
        meet(&[&outer, &two]);
        meet(&[&outer.join("deep"), &two]);
        apart(&one, &two);
        apart(&outer.join("plain"), &at.join("elsewhere"));
    }
    // The outer one changes files anywhere under it.
    meet(&[&outer.join("plain"), &one]);
}

#[test]
fn a_repository_meets_the_ones_it_borrows_objects_from() {
    let (_dir, at) = place();
    let [first, second, third] = ["first", "second", "third"].map(|name| at.join(name));
    repository(&first);
    git(&at, &["clone", "-q", "--shared", &text(&first), "second"]);
    git(&at, &["clone", "-q", "--shared", &text(&second), "third"]);
    meet(&[&first, &second, &third]);

    // And one that borrows from itself is read to its end.
    let own = text(&first.join(".git/objects"));
    fs::write(first.join(".git/objects/info/alternates"), own).unwrap();
    meet(&[&first, &second]);
}

#[test]
fn a_git_directory_and_a_working_tree_may_be_elsewhere() {
    let (_dir, at) = place();
    let [root, away] = ["root", "away.git"].map(|name| at.join(name));
    fs::create_dir(&root).unwrap();
    git(&root, &["init", "-q", "--separate-git-dir", &text(&away)]);
    meet(&[&root, &away]);

    let [moved, tree] = ["moved", "tree"].map(|name| at.join(name));
    repository(&moved);
    fs::create_dir(&tree).unwrap();
    apart(&moved, &tree);
    git(&moved, &["config", "core.worktree", &text(&tree)]);
    meet(&[&moved, &tree]);
}

#[test]
fn names_that_a_file_system_may_take_for_one_meet() {
    let (_dir, at) = place();
    fs::create_dir(at.join("project")).unwrap();
    fs::create_dir(at.join("caf\u{e9}")).unwrap();
    meet(&[&at.join("project"), &at.join("PROJECT")]);
    meet(&[&at.join("caf\u{e9}"), &at.join("Cafe\u{301}/inside")]);
    // One that folds to a slash is still inside its parent.
    meet(&[&at.join("none"), &at.join("none/\u{ff0f}name/inside")]);
}

#[cfg(unix)]
#[test]
fn a_link_is_the_place_it_leads_to() {
    use std::os::unix::fs::symlink;

    let (_dir, at) = place();
    let [root, link, copy] = ["root", "link", "copy"].map(|name| at.join(name));
    repository(&root);
    symlink(&root, &link).unwrap();
    assert_eq!(reach(&link), reach(&root));
    assert_eq!(reach(&link.join("folder")), reach(&root.join("folder")));

    // A second working tree made of links, as `git-new-workdir` does it.
    fs::create_dir_all(copy.join(".git")).unwrap();
    for name in ["config", "refs", "objects"] {
        symlink(root.join(".git").join(name), copy.join(".git").join(name)).unwrap();
    }
    fs::copy(root.join(".git/HEAD"), copy.join(".git/HEAD")).unwrap();
    meet(&[&root, &copy]);

    let whole = at.join("whole");
    fs::create_dir(&whole).unwrap();
    symlink(root.join(".git"), whole.join(".git")).unwrap();
    meet(&[&root, &whole]);
}

#[test]
fn what_cannot_be_read_reaches_everything() {
    let (_dir, at) = place();
    let [root, broken] = ["root", "broken"].map(|name| at.join(name));
    repository(&root);
    fs::create_dir(&broken).unwrap();
    fs::write(broken.join(".git"), "something else").unwrap();
    assert_eq!(reach(&broken), Reach::Everything);
    assert!(reach(&broken).meets(&reach(&root)));
    assert!(reach(&root).meets(&reach(&broken)));

    let lenders = root.join(".git/objects/info/alternates");
    fs::write(&lenders, "\"quoted\\n\"\n").unwrap();
    assert_eq!(reach(&root), Reach::Everything);
    fs::remove_file(lenders).unwrap();
    assert_ne!(reach(&root), Reach::Everything);

    // One git does not take leaves the outer one to be used.
    let inner = root.join("inner");
    fs::create_dir_all(inner.join(".git")).unwrap();
    let tree = at.join("tree");
    worktree(&root, &tree, "tree");
    meet(&[&inner, &tree]);
}

#[test]
fn a_repository_that_is_gone_keeps_its_place() {
    let (_dir, at) = place();
    let [root, tree] = ["root", "tree"].map(|name| at.join(name));
    repository(&root);
    worktree(&root, &tree, "tree");
    fs::remove_dir_all(&root).unwrap();
    meet(&[&root, &tree]);
}

#[test]
fn talking_to_a_folder_as_a_remote_meets_it() {
    let (_dir, at) = place();
    let [origin, clone] = ["origin", "clone"].map(|name| at.join(name));
    repository(&origin);
    git(&at, &["clone", "-q", &text(&origin), "clone"]);
    let talk = |action: Value| Reach::look(&clone, &Remotes::of(&action));
    let origin = reach(&origin);

    assert!(!talk(json!({ "action": "file_write" })).meets(&origin));
    for action in ["fetch", "pull", "push", "sync"] {
        assert!(talk(json!({ "action": action })).meets(&origin), "{action}");
    }
    let set = |url: &str| git(&clone, &["config", "remote.origin.url", url]);
    set("../origin");
    assert!(talk(json!({ "action": "push" })).meets(&origin));
    set("host:origin");
    assert!(!talk(json!({ "action": "push" })).meets(&origin));
    set("https://host.example/origin");
    assert!(!talk(json!({ "action": "push", "remote": "origin" })).meets(&origin));
    assert!(talk(json!({ "action": "push", "remote": "../origin" })).meets(&origin));
    let url = format!("file://{}", text(&at.join("origin")).replace('\\', "/"));
    assert!(talk(json!({ "action": "push", "remote": url })).meets(&origin));

    set("~/origin");
    assert_eq!(talk(json!({ "action": "push" })), Reach::Everything);
    set("https://host.example/origin");
    git(
        &clone,
        &["config", "url.../.insteadOf", "https://host.example/"],
    );
    assert_eq!(talk(json!({ "action": "push" })), Reach::Everything);
    assert_ne!(talk(json!({ "action": "stage" })), Reach::Everything);
}

const SHORT: Duration = Duration::from_millis(80);
const LONG: Duration = Duration::from_secs(20);

/// An action that takes its turn in a task of its own, and then waits until
/// it is let go.
struct Action {
    go: CancellationToken,
    began: CancellationToken,
    task: JoinHandle<Result<(), ErrorCode>>,
}

impl Action {
    fn start(turns: &Arc<Turns>, root: &Path, action: &str) -> Self {
        Self::with(turns, root, action, None, CancellationToken::new())
    }

    fn with(
        turns: &Arc<Turns>,
        root: &Path,
        action: &str,
        expires_at: Option<u64>,
        cancel: CancellationToken,
    ) -> Self {
        let [go, began] = [CancellationToken::new(), CancellationToken::new()];
        let (turns, root, action) = (turns.clone(), root.to_owned(), json!({ "action": action }));
        let (let_go, begins) = (go.clone(), began.clone());
        let task = tokio::spawn(async move {
            let turn = turns.take(&root, &action, expires_at, &cancel).await;
            let _turn = turn.map_err(|error| error.code)?;
            begins.cancel();
            let_go.cancelled().await;
            Ok(())
        });
        Self { go, began, task }
    }

    async fn begins(&self) {
        soon(self.began.cancelled()).await;
    }

    async fn waits(&self) {
        tokio::time::sleep(SHORT).await;
        assert!(!self.began.is_cancelled());
    }

    async fn ends(self) {
        self.go.cancel();
        soon(self.task).await.unwrap().unwrap();
    }
}

async fn soon<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(LONG, work).await.expect("in time")
}

fn places(turns: &Turns) -> usize {
    turns.queue().places.len()
}

#[tokio::test]
async fn one_repository_is_first_come_first_served() {
    let (_dir, at) = place();
    let [root, tree, other] = ["root", "tree", "other"].map(|name| at.join(name));
    repository(&root);
    repository(&other);
    worktree(&root, &tree, "tree");
    let turns = Arc::new(Turns::new());

    let mut actions = Vec::new();
    for round in 0..8 {
        let root = if round % 2 == 0 { &root } else { &tree };
        actions.push(Action::start(&turns, root, "stage"));
    }
    for index in 0..actions.len() {
        actions[0].begins().await;
        assert!(
            actions[1..].iter().all(|it| !it.began.is_cancelled()),
            "{index}"
        );
        // Another repository goes on, however many wait for this one.
        let elsewhere = Action::start(&turns, &other, "stage");
        elsewhere.begins().await;
        elsewhere.ends().await;
        actions.remove(0).ends().await;
    }
    assert_eq!(places(&turns), 0);
}

#[tokio::test]
async fn an_action_over_two_repositories_waits_for_both_and_keeps_its_place() {
    let (_dir, at) = place();
    let outer = at.join("outer");
    let [one, two] = ["one", "two"].map(|name| outer.join(name));
    repository(&one);
    repository(&two);
    let turns = Arc::new(Turns::new());

    let [first, second] = [&one, &two].map(|root| Action::start(&turns, root, "stage"));
    first.begins().await;
    second.begins().await;
    let both = Action::start(&turns, &outer, "file_delete");
    let behind = Action::start(&turns, &one, "stage");
    both.waits().await;
    first.ends().await;
    both.waits().await;
    assert!(!behind.began.is_cancelled());
    second.ends().await;
    both.begins().await;
    behind.waits().await;
    both.ends().await;
    behind.begins().await;
    behind.ends().await;
    assert_eq!(places(&turns), 0);
}

#[tokio::test]
async fn a_folder_that_becomes_a_repository_while_an_action_waits_is_seen() {
    let (_dir, at) = place();
    let [one, two] = ["one", "two"].map(|name| at.join(name));
    fs::create_dir(&one).unwrap();
    fs::create_dir(&two).unwrap();
    let turns = Arc::new(Turns::new());

    let first = Action::start(&turns, &one, "file_write");
    let elsewhere = Action::start(&turns, &two, "file_write");
    first.begins().await;
    elsewhere.begins().await;
    let waiting = Action::start(&turns, &one, "file_write");
    waiting.waits().await;
    // Both folders are now in one repository.
    repository(&at);
    first.ends().await;
    waiting.waits().await;
    elsewhere.ends().await;
    waiting.begins().await;
    waiting.ends().await;
    assert_eq!(places(&turns), 0);
}

#[tokio::test]
async fn a_folder_that_moves_to_another_repository_while_an_action_waits_is_seen() {
    let (_dir, at) = place();
    let [first, second, tree] = ["first", "second", "tree"].map(|name| at.join(name));
    repository(&first);
    repository(&second);
    worktree(&first, &tree, "tree");
    let turns = Arc::new(Turns::new());

    let [held, elsewhere] = [&first, &second].map(|root| Action::start(&turns, root, "stage"));
    held.begins().await;
    elsewhere.begins().await;
    let waiting = Action::start(&turns, &tree, "stage");
    waiting.waits().await;
    git(&first, &["worktree", "remove", "--force", &text(&tree)]);
    worktree(&second, &tree, "tree");
    held.ends().await;
    waiting.waits().await;
    elsewhere.ends().await;
    waiting.begins().await;
    waiting.ends().await;
}

#[tokio::test]
async fn an_action_that_gives_up_leaves_its_place_to_the_next() {
    let (_dir, root) = place();
    let turns = Arc::new(Turns::new());
    let first = Action::start(&turns, &root, "stage");
    first.begins().await;

    let cancel = CancellationToken::new();
    let cancelled = Action::with(&turns, &root, "stage", None, cancel.clone());
    let expires_at = Some(now_ms() + 50);
    let late = Action::with(&turns, &root, "stage", expires_at, CancellationToken::new());
    let dropped = Action::start(&turns, &root, "stage");
    let last = Action::start(&turns, &root, "stage");
    last.waits().await;
    // While the first one still runs.
    assert_eq!(soon(late.task).await.unwrap(), Err(ErrorCode::ToolTimeout));
    cancel.cancel();
    let cancelled = soon(cancelled.task).await.unwrap();
    assert_eq!(cancelled, Err(ErrorCode::Cancelled));
    dropped.task.abort();
    assert!(soon(dropped.task).await.unwrap_err().is_cancelled());
    assert_eq!(places(&turns), 2);

    first.ends().await;
    last.begins().await;
    last.ends().await;
    assert_eq!(places(&turns), 0);
}

#[tokio::test]
async fn only_a_few_actions_talk_to_a_remote_at_once() {
    let (_dir, at) = place();
    let turns = Arc::new(Turns::new());
    let roots = (0..MAX_REMOTE + 2)
        .map(|number| at.join(number.to_string()))
        .collect::<Vec<_>>();
    for root in &roots {
        fs::create_dir(root).unwrap();
    }
    let mut actions = roots
        .iter()
        .map(|root| Action::start(&turns, root, "fetch"))
        .collect::<Vec<_>>();
    // Which of them are first is not said: they are different repositories.
    let begun = |actions: &[Action]| actions.iter().filter(|it| it.began.is_cancelled()).count();
    soon(async {
        while begun(&actions) < MAX_REMOTE {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    tokio::time::sleep(SHORT).await;
    assert_eq!(begun(&actions), MAX_REMOTE);
    // The rest does not wait for the network.
    let save = Action::start(&turns, &at.join("elsewhere"), "file_write");
    save.begins().await;
    save.ends().await;

    // One that gives up while it waits for the network leaves nothing.
    let waits = |it: &Action| !it.began.is_cancelled();
    let given_up = actions.remove(actions.iter().position(waits).unwrap());
    given_up.task.abort();
    assert!(given_up.task.await.unwrap_err().is_cancelled());
    let last = actions.remove(actions.iter().position(waits).unwrap());
    actions.remove(0).ends().await;
    last.begins().await;
    for action in actions.into_iter().chain([last]) {
        action.ends().await;
    }
    assert_eq!(places(&turns), 0);
    assert_eq!(turns.remote.available_permits(), MAX_REMOTE);
}

/// Hundreds of actions on places that share repositories in every way, with
/// what each place really touches written down here by hand.
#[tokio::test]
async fn nothing_that_touches_the_same_repository_overlaps() {
    let (_dir, at) = place();
    let outer = at.join("outer");
    let [main, tree, source, lent, other] =
        ["outer/main", "tree", "source", "lent", "other"].map(|name| at.join(name));
    repository(&source);
    repository(&main);
    repository(&other);
    submodule(&main, &source, "module");
    worktree(&main, &tree, "tree");
    git(&at, &["clone", "-q", "--shared", &text(&source), "lent"]);
    let mut roots = vec![
        (outer, vec!["main", "module"]),
        (main.clone(), vec!["main", "module"]),
        (main.join("folder"), vec!["main", "module"]),
        (main.join("module"), vec!["module"]),
        (tree, vec!["main"]),
        (source, vec!["source"]),
        (lent, vec!["lent", "source"]),
        (other.clone(), vec!["other"]),
        (other.join("folder"), vec!["other"]),
    ];
    if cfg!(any(windows, target_os = "macos")) {
        roots.push((at.join("OTHER"), vec!["other"]));
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&main, at.join("link")).unwrap();
        roots.push((at.join("link"), vec!["main", "module"]));
    }

    let turns = Arc::new(Turns::new());
    let inside = Arc::new(Mutex::new((HashSet::new(), 0, 0)));
    let mut tasks = Vec::new();
    let mut random = 7_usize;
    for _ in 0..600 {
        random = random.wrapping_mul(1_103_515_245).wrapping_add(12_345) % (1 << 31);
        let (root, touched) = roots[(random >> 8) % roots.len()].clone();
        let pause = (random >> 4) % 4;
        let (turns, inside) = (turns.clone(), inside.clone());
        tasks.push(tokio::spawn(async move {
            let cancel = CancellationToken::new();
            let action = json!({ "action": "stage" });
            let _turn = turns.take(&root, &action, None, &cancel).await.unwrap();
            {
                let mut inside = inside.lock().unwrap();
                for name in &touched {
                    assert!(inside.0.insert(*name), "{name} is in use, for {root:?}");
                }
                inside.1 += 1;
                inside.2 = inside.2.max(inside.1);
            }
            tokio::time::sleep(Duration::from_millis(pause as u64)).await;
            let mut inside = inside.lock().unwrap();
            inside.1 -= 1;
            for name in &touched {
                inside.0.remove(name);
            }
        }));
    }
    for task in tasks {
        soon(task).await.unwrap();
    }
    assert!(inside.lock().unwrap().2 > 1, "nothing ran side by side");
    assert_eq!(places(&turns), 0);
}

#[cfg(unix)]
mod engine {
    use super::*;
    use crate::workspace::WorkspaceEngine;
    use std::os::unix::fs::PermissionsExt;

    fn hook(root: &Path, name: &str, script: &str) {
        let hooks = root.join(".git/test-hooks");
        fs::create_dir_all(&hooks).unwrap();
        git(root, &["config", "core.hooksPath", &text(&hooks)]);
        let hook = hooks.join(name);
        fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }

    async fn run(engine: &WorkspaceEngine, root: &Path, action: Value) -> Result<Value, String> {
        engine
            .execute(root, action, CancellationToken::new())
            .await
            .map_err(|error| error.message)
    }

    fn save(path: &str) -> Value {
        json!({ "action": "file_write", "path": path, "content": "two\n" })
    }

    #[tokio::test]
    async fn a_slow_action_holds_up_its_own_repository_and_no_other() {
        let (_dir, at) = place();
        let [slow, tree, other] = ["slow", "tree", "other"].map(|name| at.join(name));
        repository(&slow);
        repository(&other);
        worktree(&slow, &tree, "tree");
        let [began, go] = ["began", "go"].map(|name| at.join(name));
        let script = format!(
            "touch '{}'\nfor _ in $(seq 400); do [ -e '{}' ] && exit 0; sleep 0.05; done",
            text(&began),
            text(&go)
        );
        hook(&slow, "pre-commit", &script);
        fs::write(slow.join("folder/file"), "two\n").unwrap();
        git(&slow, &["add", "."]);

        let engine = Arc::new(WorkspaceEngine::new());
        let spawn = |root: &Path, action: Value| {
            let (engine, root) = (engine.clone(), root.to_owned());
            tokio::spawn(async move { run(&engine, &root, action).await })
        };
        let commit = json!({ "action": "commit", "message": "two" });
        let slowly = spawn(&slow, commit.clone());
        soon(async {
            while !began.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let behind = [&slow, &tree].map(|root| spawn(root, save("saved")));

        let stage = json!({ "action": "stage", "paths": ["folder"] });
        for action in [save("folder/file"), stage, commit] {
            soon(run(&engine, &other, action)).await.unwrap();
        }
        assert!(!slowly.is_finished());
        assert!(behind.iter().all(|task| !task.is_finished()));
        assert!(!slow.join("saved").exists() && !tree.join("saved").exists());

        fs::write(go, "").unwrap();
        soon(slowly).await.unwrap().unwrap();
        for task in behind {
            soon(task).await.unwrap().unwrap();
        }
        assert!(slow.join("saved").exists() && tree.join("saved").exists());
    }

    #[tokio::test]
    async fn commits_in_worktrees_of_one_repository_never_overlap() {
        let (_dir, at) = place();
        let main = at.join("main");
        repository(&main);
        let mut roots = vec![main.clone(), main.join("folder"), at.join("link")];
        std::os::unix::fs::symlink(&main, at.join("link")).unwrap();
        for name in ["one", "two"] {
            worktree(&main, &at.join(name), name);
            roots.push(at.join(name));
        }
        let [busy, overlap] = ["busy", "overlap"].map(|name| text(&at.join(name)));
        let script = format!(
            "mkdir '{busy}' || touch '{overlap}'\nsleep 0.02\nrmdir '{busy}' || touch '{overlap}'"
        );
        hook(&main, "pre-commit", &script);

        let engine = Arc::new(WorkspaceEngine::new());
        let mut tasks = Vec::new();
        for round in 0..4 {
            for root in &roots {
                let (engine, root) = (engine.clone(), root.clone());
                tasks.push(tokio::spawn(async move {
                    let path = format!("{round}");
                    // Together with others, a commit may find nothing to do.
                    let stage = json!({ "action": "stage", "paths": [path] });
                    let commit = json!({ "action": "commit", "message": "more" });
                    for action in [save(&path), stage, commit] {
                        if let Err(error) = run(&engine, &root, action).await {
                            assert!(!error.contains(".lock"), "{error}");
                        }
                    }
                }));
            }
        }
        for task in tasks {
            soon(task).await.unwrap();
        }
        assert!(!Path::new(&overlap).exists());
        assert!(!Path::new(&busy).exists());
    }
}
