//! The walk against `git log --date-order`, on many histories at once: they
//! are branches of one repository, and each is read twice from git and then
//! asked for in memory at every length.

use super::Walk;
use crate::workspace::git::tests_v2::init;
use std::{
    fmt::Write as _,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::tempdir;

/// Repeatable numbers, so that a failure can be looked at again.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
}

/// The date of each commit and its parents, by place, oldest first.
type History = Vec<(usize, Vec<usize>)>;

/// Equal dates, clocks wrong both ways, merges, octopuses and new roots.
fn random_history(random: &mut Random) -> History {
    let mut clock = 1_000_000;
    let length = 1 + random.below(40);
    let roots = random.below(3) == 0;
    let straight = random.below(4) == 0;
    (0..length)
        .map(|place| {
            clock += random.below(3);
            let date = match random.below(12) {
                0 => clock - random.below(900_000),
                1 => clock + random.below(900_000),
                _ => clock,
            };
            let count = match random.below(12) {
                _ if place == 0 => 0,
                0 if roots => 0,
                1..=3 if !straight => 2,
                4 if !straight => 4,
                _ => 1,
            };
            let reach = if straight { 1 } else { place.min(6) };
            let mut parents = (0..count)
                .map(|_| place - 1 - random.below(reach))
                .collect::<Vec<_>>();
            parents.sort_unstable();
            parents.dedup();
            (date, parents)
        })
        .collect()
}

/// Puts each history on a branch: its last commit on `h<n>`, and the one in
/// the middle on `u<n>`.
fn import(root: &Path, histories: &[History]) {
    let mut stream = String::new();
    let mut first_mark = 1;
    for (number, history) in histories.iter().enumerate() {
        for (place, (date, parents)) in history.iter().enumerate() {
            let mark = first_mark + place;
            // A ref of its own for each: on one already there, a commit
            // without parents would get its last commit as one.
            let subject = format!("{number}-{place}");
            write!(
                stream,
                "commit refs/tags/{subject}\nmark :{mark}\ncommitter T <t@example.test> {date} +0000\ndata {}\n{subject}\n",
                subject.len(),
            )
            .unwrap();
            for (index, parent) in parents.iter().enumerate() {
                let word = if index == 0 { "from" } else { "merge" };
                writeln!(stream, "{word} :{}", first_mark + parent).unwrap();
            }
        }
        for (name, place) in [("h", history.len() - 1), ("u", history.len() / 2)] {
            let mark = first_mark + place;
            write!(stream, "reset refs/heads/{name}{number}\nfrom :{mark}\n\n").unwrap();
        }
        first_mark += history.len();
    }
    let mut child = Command::new("git")
        .current_dir(root)
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(stream.as_bytes()).unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

fn log(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .current_dir(root)
        .arg("log")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git log {args:?}");
    output.stdout
}

/// Compares every length of every history, and answers how many lengths were
/// proven before the end of theirs.
fn compare(seed: u64, count: usize) -> usize {
    let dir = tempdir().unwrap();
    let root = dir.path();
    init(root);
    let random = &mut Random(seed);
    let histories = (0..count)
        .map(|_| random_history(random))
        .collect::<Vec<_>>();
    import(root, &histories);
    let mut early = 0;
    for (number, history) in histories.iter().enumerate() {
        let tips = [format!("h{number}"), format!("u{number}")];
        let tips = &tips.each_ref().map(String::as_str)[..1 + number % 2];
        let walked = log(
            root,
            &[&["--format=%ct%x1f%H%x1f%h%x1f%P%x1f%s%x1e"], tips].concat(),
        );
        let expected = log(root, &[&["--date-order", "--format=%H"], tips].concat());
        let expected = String::from_utf8(expected).unwrap();
        let expected = expected.lines().collect::<Vec<_>>();
        let oids = log(
            root,
            &[&["--no-walk=unsorted", "--format=%H"], tips].concat(),
        );
        let oids = String::from_utf8(oids).unwrap();
        for needed in 1..=expected.len() + 1 {
            let mut walk = Walk::new(oids.lines(), needed);
            let chunks = walked.chunks(1 + random.below(300));
            let mut stopped = false;
            for chunk in chunks {
                stopped = walk.read(chunk);
                if stopped {
                    break;
                }
            }
            early += usize::from(stopped && walk.commits.len() < expected.len());
            let order = walk.finish(true).expect("the whole history was there");
            let order = order.iter().map(|record| &record[..expected[0].len()]);
            assert_eq!(
                order.collect::<Vec<_>>(),
                expected[..needed.min(expected.len())],
                "seed {seed}, history {number}, {needed} commits: {history:?}"
            );
        }
    }
    early
}

#[test]
fn sorts_as_git_does_as_soon_as_the_order_is_proven() {
    assert!(compare(0x9e37_79b9_7f4a_7c15, 24) > 50);
}

fn walk(tips: &[&str], needed: usize, commits: &[(&str, u64, &str)]) -> Option<Vec<String>> {
    let mut walk = Walk::new(tips.iter().copied(), needed);
    for (oid, date, parents) in commits {
        let record = format!("{date}\u{1f}{oid}\u{1f}{oid}\u{1f}{parents}\u{1f}s\u{1e}\n");
        if walk.read(record.as_bytes()) {
            break;
        }
    }
    let order = walk.finish(true)?;
    let oid = |record: &String| record.split('\u{1f}').next().unwrap().to_owned();
    Some(order.iter().map(oid).collect())
}

#[test]
fn proves_nothing_while_a_child_could_still_come() {
    // `old` may turn out to be a child of `b`: it takes the commit where the
    // two lines meet to know.
    let start = [("m", 9, "b old"), ("b", 8, "c"), ("c", 7, "d")];
    assert_eq!(walk(&["m"], 2, &start), None);
    let met = [&start[..], &[("d", 6, "e"), ("old", 1, "e")]].concat();
    assert_eq!(walk(&["m"], 2, &met).unwrap(), ["m", "b"]);
    let child = [&start[..], &[("d", 6, "e"), ("old", 1, "b"), ("e", 5, "")]].concat();
    assert_eq!(walk(&["m"], 3, &child).unwrap(), ["m", "old", "b"]);

    // A root leads nowhere, so what is left may be above it.
    let root = [("m", 9, "r x"), ("r", 8, ""), ("x", 7, "y")];
    assert_eq!(walk(&["m"], 2, &root), None);
    let above = [&root[..], &[("y", 6, "r")]].concat();
    assert_eq!(walk(&["m"], 4, &above).unwrap(), ["m", "x", "y", "r"]);

    // Two tips are two lines until they meet.
    assert_eq!(walk(&["a", "b"], 1, &[("a", 9, "c")]), None);
    let both = [("a", 9, "c"), ("b", 8, "c")];
    assert_eq!(walk(&["a", "b"], 1, &both).unwrap(), ["a"]);
}

#[test]
fn leaves_to_git_what_it_cannot_read() {
    let sound = [("a", 2, "b"), ("b", 1, "")];
    assert_eq!(walk(&["a"], 9, &sound).unwrap(), ["a", "b"]);
    // Cut short, not reached from the tip, and no history at all.
    assert_eq!(walk(&["a"], 9, &sound[..1]), None);
    assert_eq!(walk(&["z"], 1, &sound), None);
    for text in [
        "\u{1e}",
        "noise\u{1e}",
        "\u{1f}a\u{1f}a\u{1f}b\u{1f}s\u{1e}",
    ] {
        let mut walk = Walk::new(["a"].into_iter(), 1);
        assert!(walk.read(text.as_bytes()));
        assert!(walk.finish(true).is_none());
    }
    let mut failed = Walk::new(["a"].into_iter(), 1);
    assert!(failed.read("1\u{1f}a\u{1f}a\u{1f}b\u{1f}s\u{1e}".as_bytes()));
    assert!(failed.finish(false).is_none());
}
