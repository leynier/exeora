//! A throwaway probe, never to be merged: main's rule and the new one for
//! closing a terminal, at the same time on the same machine. Counts only.
//!
//! cargo test --locked -p exeora-cli --lib -- workspace::close_probe::both --exact --ignored --nocapture
//!
//! CLOSE_SHELLS (bash,zsh), CLOSE_EACH (2016 closings per shell and rule),
//! CLOSE_MINUTES (9, then it prints what it has), CLOSE_BUSY (busy threads, one per core).
use super::terminal::TerminalRegistry;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use tempfile::{TempDir, tempdir};
use tokio::sync::mpsc::{self, Receiver};

const RULES: [&str; 2] = ["main", "fix"];
const TERMINALS: usize = 24;
const PATIENCE: Duration = Duration::from_secs(3);
const KINDS: [&str; 4] = [
    "a command",
    "a command with &",
    "a command, ^C",
    "^C, a command",
];
/// What is typed, line by line. MARK is a command that can be found again, and
/// OTHER is one that only keeps the front busy.
const LEFT: [(&str, &[&str]); 15] = [
    ("job with &", &["MARK &\n"]),
    ("& and disown", &["MARK &\n", "disown\n"]),
    ("& in a script that is over", &["sh ./background\n"]),
    ("nohup and &", &["nohup MARK > /dev/null 2>&1 &\n"]),
    (
        "a session of its own",
        &["perl -MPOSIX -e 'fork and exit; setsid; exec @ARGV' MARK\n"],
    ),
    ("stopped with ^Z", &["MARK\n", "\x1a"]),
    ("set +m, &", &["set +m\n", "MARK &\n"]),
    ("set +m, &, disown", &["set +m\n", "MARK &\n", "disown\n"]),
    (
        "set +m, &, set -m, one in front",
        &["set +m\n", "MARK &\n", "set -m\n", "OTHER\n"],
    ),
    ("nohup and & in a script in front", &["sh ./nohup\n"]),
    ("& in a script in front", &["sh ./plain\n"]),
    (
        "in front, ignores the hangup",
        &["sh -c \"trap '' HUP; MARK; :\"\n"],
    ),
    ("in front, a plain command", &["MARK\n"]),
    (
        "tmux server",
        &["tmux -S ./tm -f /dev/null new-session -d 'MARK'\n"],
    ),
    ("in front, saved for 1 s", &["sh ./saves\n"]),
];

fn random(below: u64) -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let state = std::collections::hash_map::RandomState::new();
    state.build_hasher().finish() % below
}

fn setting(name: &str, otherwise: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(otherwise)
}

/// The number, the parent and the command line of everything that runs.
fn processes() -> Vec<(i32, i32, String)> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,ppid=,args="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (pid, parent) = (words.next()?.parse().ok()?, words.next()?.parse().ok()?);
            Some((pid, parent, words.collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

fn mark(process: u32, index: usize) -> String {
    format!("sleep 30.{process:08}{index:03}")
}

/// Which of the commands of this process still run. They are ended here.
fn found(process: u32) -> Vec<usize> {
    let (ours, other) = (
        format!("sleep 30.{process:08}"),
        format!("sleep 31.{process:08}"),
    );
    let mut indices = Vec::new();
    for (pid, _, line) in processes() {
        if let Some(index) = line.strip_prefix(&ours) {
            indices.extend(index.parse::<usize>());
        } else if !line.starts_with(&other) {
            continue;
        }
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    indices
}

struct Open {
    name: String,
    directory: TempDir,
    incoming: Receiver<Value>,
}

/// A shell at its prompt.
async fn open(registry: TerminalRegistry, index: usize) -> Open {
    let directory = tempdir().unwrap();
    let (outgoing, incoming) = mpsc::channel(4096);
    let name = format!("t{index}");
    registry
        .open(name.clone(), directory.path(), 80, 24, outgoing)
        .await
        .unwrap();
    'ready: for _ in 0..10 {
        registry.input(&name, b"echo > ready\n").await.unwrap();
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if directory.path().join("ready").exists() {
                break 'ready;
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(250)).await;
    Open {
        name,
        directory,
        incoming,
    }
}

async fn all_open(registry: &TerminalRegistry, count: usize) -> Vec<Open> {
    let mut set = tokio::task::JoinSet::new();
    for index in 0..count {
        set.spawn(open(registry.clone(), index));
    }
    let mut terminals = set.join_all().await;
    terminals.sort_by_key(|terminal| terminal.name[1..].parse::<usize>().unwrap());
    terminals
}

fn pause(most_micros: u64) {
    // More often soon than late.
    let part = random(1000);
    let pause = Duration::from_micros(most_micros * part * part / 1_000_000);
    let started = Instant::now();
    while started.elapsed() < pause {
        std::hint::spin_loop();
    }
}

/// Each terminal is closed up to 5 ms after a command was typed.
async fn close_each(registry: &TerminalRegistry) {
    let me = std::process::id();
    let mut terminals = all_open(registry, TERMINALS).await;
    let mut closed = Vec::new();
    for (index, terminal) in terminals.iter().enumerate() {
        let command = mark(me, index);
        let line = match index % KINDS.len() {
            0 => format!("{command}\n"),
            1 => format!("{command} &\n"),
            2 => format!("{command}\n\x03"),
            _ => format!("\x03{command}\n"),
        };
        registry
            .input(&terminal.name, line.as_bytes())
            .await
            .unwrap();
        pause(5000);
        let started = Instant::now();
        registry.close(&terminal.name).await;
        closed.push((started, started.elapsed()));
    }
    let mut over = Vec::new();
    for (terminal, (started, _)) in terminals.iter_mut().zip(&closed) {
        let end = async { while terminal.incoming.recv().await.is_some() {} };
        let ended = tokio::time::timeout_at((*started + PATIENCE).into(), end)
            .await
            .is_ok();
        over.push((ended, started.elapsed()));
    }
    let shells = processes()
        .iter()
        .filter(|(_, parent, line)| *parent == me as i32 && !line.contains("ps -axo"))
        .count();
    let alive = found(me);
    println!("\nONE 9 {shells}");
    for index in 0..TERMINALS {
        println!(
            "ONE {} {} {} {} {}",
            index % KINDS.len(),
            u8::from(alive.contains(&index)),
            u8::from(!over[index].0),
            over[index].1.as_micros(),
            closed[index].1.as_micros(),
        );
    }
}

/// What was started on purpose, and what is in front.
async fn leave_running(registry: &TerminalRegistry) {
    let me = std::process::id();
    let terminals = all_open(registry, LEFT.len()).await;
    let mut set = tokio::task::JoinSet::new();
    for (index, terminal) in terminals.iter().enumerate() {
        let command = mark(me, index);
        let other = command.replace("sleep 30", "sleep 31");
        let write = |name: &str, text: String| {
            std::fs::write(terminal.directory.path().join(name), text).unwrap()
        };
        write("background", format!("{command} &\n"));
        write(
            "nohup",
            format!("nohup {command} > /dev/null 2>&1 &\n{other}\n"),
        );
        write("plain", format!("{command} &\n{other}\n"));
        write(
            "saves",
            "trap 'sleep 1; echo > saved; exit' HUP\nwhile :; do sleep 0.1; done\n".into(),
        );
        let (registry, name) = (registry.clone(), terminal.name.clone());
        set.spawn(async move {
            for line in LEFT[index].1 {
                let line = line.replace("MARK", &command).replace("OTHER", &other);
                registry.input(&name, line.as_bytes()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
        });
    }
    set.join_all().await;
    for terminal in &terminals {
        registry.close(&terminal.name).await;
    }
    tokio::time::sleep(PATIENCE).await;
    let alive = found(me);
    println!();
    for (index, terminal) in terminals.iter().enumerate() {
        let saved = terminal.directory.path().join("saved").exists();
        println!("LEFT {index} {}", u8::from(alive.contains(&index) || saved));
    }
}

/// Everything ends at once, as when the connection or the CLI does.
async fn end_all(registry: &TerminalRegistry) {
    let terminals = all_open(registry, TERMINALS).await;
    for (index, terminal) in terminals.iter().enumerate() {
        let line = format!("{}\n", mark(std::process::id(), index));
        registry
            .input(&terminal.name, line.as_bytes())
            .await
            .unwrap();
    }
    pause(600);
    registry.kill_all().await;
    println!("\nENDED");
    std::mem::forget(terminals);
}

/// Closed while 300 lines wait, each with a Ctrl+C behind it: when is the thread
/// that writes them over?
#[cfg(target_os = "linux")]
async fn keys_waiting(registry: &TerminalRegistry) {
    let threads = || std::fs::read_dir("/proc/self/task").unwrap().count();
    let terminal = open(registry.clone(), 0).await;
    for _ in 0..300 {
        for keys in [&b"echo typed >> typed\n"[..], b"\x03"] {
            registry.input(&terminal.name, keys).await.unwrap();
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = threads();
    let started = Instant::now();
    registry.close(&terminal.name).await;
    while threads() >= before && started.elapsed() < Duration::from_secs(80) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    println!("\nKEYS {}", started.elapsed().as_millis());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore]
fn keys_end() {
    let shells = ["bash".to_owned(), "zsh".to_owned()];
    let all: Vec<_> = (0..3).flat_map(|_| round("keys", &shells)).collect();
    let mut took = BTreeMap::<_, Vec<_>>::new();
    for Round {
        shell,
        rule,
        child,
        _home,
    } in all
    {
        took.entry((shell, rule))
            .or_default()
            .push(numbers(child, "KEYS")[0][0]);
    }
    for ((shell, rule), took) in took {
        println!("CLOSE {shell} {rule:4} the writer of the keys ends after ms: {took:?}");
    }
}

/// One round, in a process of its own that has the rule in its environment.
#[test]
#[ignore]
fn one() {
    let Ok(way) = std::env::var("CLOSE_WAY") else {
        return;
    };
    // As `main` does it.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_keep_alive(Duration::from_secs(120))
        .build()
        .unwrap();
    let registry = TerminalRegistry::with_limits(None);
    match way.as_str() {
        "close" => runtime.block_on(close_each(&registry)),
        "left" => runtime.block_on(leave_running(&registry)),
        #[cfg(target_os = "linux")]
        "keys" => runtime.block_on(keys_waiting(&registry)),
        _ => runtime.block_on(end_all(&registry)),
    }
    if way == "stop" {
        drop(registry);
        drop(runtime);
    }
    if way == "error" && std::env::var("CLOSE_RULE").is_ok_and(|rule| rule != "main") {
        // As the new main does it.
        super::finish_closing();
    }
    std::process::exit(0);
}

fn start(way: &str, shell: &str, rule: &str, home: &Path) -> Child {
    for file in [
        ".zshenv",
        ".zprofile",
        ".zshrc",
        ".bash_profile",
        ".bashrc",
        ".profile",
    ] {
        std::fs::write(home.join(file), "").unwrap();
    }
    Command::new(std::env::current_exe().unwrap())
        .args([
            "workspace::close_probe::one",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .envs([("HOME", home), ("ZDOTDIR", home), ("TMPDIR", home)])
        .envs([
            ("HISTFILE", "/dev/null"),
            ("SHELL", &format!("/bin/{shell}")),
        ])
        .envs([("CLOSE_WAY", way), ("CLOSE_RULE", rule)])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

struct Round {
    shell: String,
    rule: &'static str,
    child: Child,
    _home: TempDir,
}

/// One round of every shell and rule, all at the same time.
fn round(way: &str, shells: &[String]) -> Vec<Round> {
    let mut children = Vec::new();
    for shell in shells {
        for rule in RULES {
            let home = tempdir().unwrap();
            let child = start(way, shell, rule, home.path());
            children.push(Round {
                shell: shell.clone(),
                rule,
                child,
                _home: home,
            });
        }
    }
    children
}

/// The lines of its output that begin with this word, as numbers.
fn numbers(child: Child, word: &str) -> Vec<Vec<u64>> {
    let output = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_prefix(word)?.strip_prefix(' '))
        .map(|line| {
            line.split(' ')
                .map(|number| number.parse().unwrap())
                .collect()
        })
        .collect()
}

fn at(sorted: &[u64], part: usize) -> f64 {
    sorted
        .get((sorted.len() * part / 1000).min(sorted.len().saturating_sub(1)))
        .map_or(0.0, |micros| *micros as f64 / 1000.0)
}

#[test]
#[ignore]
fn both() {
    let started = Instant::now();
    let shells: Vec<String> = std::env::var("CLOSE_SHELLS")
        .unwrap_or("bash,zsh".into())
        .split(',')
        .map(Into::into)
        .collect();
    let cores = std::thread::available_parallelism().unwrap().get();
    let (each, busy) = (setting("CLOSE_EACH", 2016), setting("CLOSE_BUSY", cores));
    let limit = Duration::from_secs(60 * setting("CLOSE_MINUTES", 9) as u64);
    println!(
        "\nCLOSE {} {}, {cores} cores, {busy} busy threads",
        std::env::consts::OS,
        std::env::consts::ARCH
    );

    let mut left = BTreeMap::<(usize, String, &str), u64>::new();
    let repeats = 5;
    let all: Vec<_> = (0..repeats).flat_map(|_| round("left", &shells)).collect();
    for Round {
        shell,
        rule,
        child,
        _home,
    } in all
    {
        for line in numbers(child, "LEFT") {
            *left
                .entry((line[0] as usize, shell.clone(), rule))
                .or_default() += line[1];
        }
    }
    println!(
        "CLOSE lives on (or saved), of {repeats}: {}",
        shells
            .iter()
            .map(|shell| format!("{shell} main, {shell} fix"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    for (index, (name, _)) in LEFT.iter().enumerate() {
        let of = |shell: &String, rule| {
            left.get(&(index, shell.clone(), rule))
                .map_or("?".into(), ToString::to_string)
        };
        let counts: Vec<_> = shells
            .iter()
            .flat_map(|shell| RULES.map(|rule| of(shell, rule)))
            .collect();
        let same = counts.chunks(2).all(|pair| pair[0] == pair[1]);
        println!(
            "CLOSE   {name:36} {} {}",
            counts.join("  "),
            if same { "" } else { "<-- differs" }
        );
    }

    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..busy {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    std::hint::spin_loop()
                }
            });
        }
        for (way, name) in [
            ("stop", "the CLI stops"),
            ("error", "the CLI ends with an error"),
        ] {
            let mut counts = BTreeMap::<(String, String), [usize; 3]>::new();
            for _ in 0..12 {
                let mut children = round(way, &shells);
                for Round { child, .. } in &mut children {
                    // Until its commands were typed and its terminals ended.
                    use std::io::BufRead;
                    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
                    while lines
                        .next()
                        .is_some_and(|line| line.is_ok_and(|line| line != "ENDED"))
                    {
                    }
                }
                std::thread::sleep(Duration::from_secs(2));
                for Round {
                    shell, rule, child, ..
                } in &mut children
                {
                    let held = child.try_wait().unwrap().is_none();
                    let alive = found(child.id()).len();
                    let count = counts.entry((shell.clone(), (*rule).into())).or_default();
                    *count = [
                        count[0] + alive,
                        count[1] + TERMINALS,
                        count[2] + usize::from(held),
                    ];
                }
                for Round { child, .. } in &mut children {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            for ((shell, rule), [alive, all, held]) in counts {
                println!(
                    "CLOSE {name}: {shell} {rule:4} lives on {alive} of {all}, end of the CLI held up {held} of {}",
                    all / TERMINALS
                );
            }
        }
        type Counts = ([usize; 3], Vec<u64>, Vec<u64>);
        let mut counts = BTreeMap::<(String, String, usize), Counts>::new();
        let mut stays = BTreeMap::<(String, String), usize>::new();
        for _ in 0..each.div_ceil(TERMINALS) {
            if started.elapsed() > limit {
                println!("CLOSE the time is over");
                break;
            }
            for Round {
                shell,
                rule,
                child,
                _home,
            } in round("close", &shells)
            {
                for line in numbers(child, "ONE") {
                    if line[0] == 9 {
                        *stays.entry((shell.clone(), rule.into())).or_default() += line[1] as usize;
                        continue;
                    }
                    let count = counts
                        .entry((shell.clone(), rule.into(), line[0] as usize))
                        .or_default();
                    count.0 = [
                        count.0[0] + 1,
                        count.0[1] + line[1] as usize,
                        count.0[2] + line[2] as usize,
                    ];
                    count.1.push(line[3]);
                    count.2.push(line[4]);
                }
            }
        }
        for shell in &shells {
            for rule in RULES {
                let (mut sum, mut ends, mut calls) = ([0; 3], Vec::new(), Vec::new());
                for (kind, name) in KINDS.iter().enumerate() {
                    let Some((count, end, call)) = counts.get(&(shell.clone(), rule.into(), kind))
                    else {
                        continue;
                    };
                    println!(
                        "CLOSE   {shell} {rule:4} {name:18} lives on {:3} of {}",
                        count[1], count[0]
                    );
                    sum = [sum[0] + count[0], sum[1] + count[1], sum[2] + count[2]];
                    ends.extend(end);
                    calls.extend(call);
                }
                ends.sort();
                calls.sort();
                println!(
                    "CLOSE {shell} {rule:4} lives on {} of {}, terminal still open {}, shell still there {}; over after ms: median {:.1} p99 {:.1}; the call itself ms: median {:.3} max {:.3}",
                    sum[1],
                    sum[0],
                    sum[2],
                    stays.get(&(shell.clone(), rule.into())).unwrap_or(&0),
                    at(&ends, 500),
                    at(&ends, 990),
                    at(&calls, 500),
                    at(&calls, 1000),
                );
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    println!("CLOSE took {} s", started.elapsed().as_secs());
}
