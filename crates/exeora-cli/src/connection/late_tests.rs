//! What the relay is told while servers are late, against what it was told
//! before anything was told early. The clock stands still between events, so
//! each run is the same.

use super::*;
use crate::mcp::McpToolDescriptor;
use std::collections::BTreeMap;
use tempfile::{TempDir, tempdir};
use tokio::{sync::mpsc::UnboundedReceiver, time::sleep};

/// The publisher as it was, word for word, but for its name.
async fn publish_as_before(
    mcp: Arc<McpManager>,
    outgoing: mpsc::UnboundedSender<Value>,
    json_output: bool,
    only: Option<Vec<String>>,
) {
    for message in mcp.discover().await {
        mcp_notice(json_output, &message);
    }
    let (catalogs, warnings) = mcp.catalogs();
    for warning in warnings {
        mcp_notice(json_output, &warning);
    }
    for (project_id, tools) in catalogs {
        if only.as_ref().is_some_and(|ids| !ids.contains(&project_id)) {
            continue;
        }
        if outgoing
            .send(catalog_frame(&project_id, json!(tools)))
            .is_err()
        {
            return;
        }
    }
}

/// How long a server takes in one project, and how many tools it has. `None`
/// is one that fails.
type Answers = HashMap<(String, String), (u64, Option<usize>)>;

/// How many times each server is being asked right now, and was at most.
type Asked = Arc<StdMutex<HashMap<(String, String), (usize, usize)>>>;

struct Fixture {
    directory: TempDir,
    mcp: Arc<McpManager>,
    asked: Asked,
}

fn millis(count: u64) -> Duration {
    Duration::from_millis(count)
}

fn listed(server: &str, count: usize) -> Vec<McpToolDescriptor> {
    (0..count)
        .map(|index| McpToolDescriptor {
            exposed_name: format!("mcp__{server}__t{index}"),
            server: server.to_owned(),
            name: format!("t{index}"),
            title: None,
            description: None,
            input_schema: json!({ "type": "object" }),
            annotations: None,
        })
        .collect()
}

impl Fixture {
    fn new(projects: &[&str], servers: &[&str], answers: Answers) -> Self {
        let directory = tempdir().unwrap();
        let servers = servers
            .iter()
            .map(|name| ((*name).to_owned(), json!({ "command": "never-started" })))
            .collect::<BTreeMap<_, _>>();
        std::fs::write(
            directory.path().join("mcp.json"),
            json!({ "mcpServers": servers }).to_string(),
        )
        .unwrap();
        let mut fixture = Self {
            mcp: Arc::new(McpManager::load(&directory.path().join("config.json"), &[])),
            directory,
            asked: Asked::default(),
        };
        for id in projects {
            fixture.place(id, "here");
        }
        let config = ConfigStore::load_from(fixture.config()).unwrap();
        let mut mcp = McpManager::load(&fixture.config(), &config.data().projects);
        let asked = fixture.asked.clone();
        mcp.stand_in = Some(Box::new(move |project, server| {
            let key = (project.to_owned(), server.to_owned());
            let (delay, count) = answers.get(&key).copied().unwrap_or((0, Some(1)));
            let asked = asked.clone();
            Box::pin(async move {
                {
                    let mut asked = asked.lock().unwrap();
                    let (now, most) = asked.entry(key.clone()).or_default();
                    *now += 1;
                    *most = (*most).max(*now);
                }
                sleep(millis(delay)).await;
                asked.lock().unwrap().get_mut(&key).unwrap().0 -= 1;
                count
                    .map(|count| listed(&key.1, count))
                    .ok_or_else(|| anyhow!("unavailable"))
            })
        }));
        fixture.mcp = Arc::new(mcp);
        fixture
    }

    fn config(&self) -> PathBuf {
        self.directory.path().join("config.json")
    }

    fn place(&self, id: &str, folder: &str) {
        let root = self.directory.path().join(folder).join(id);
        std::fs::create_dir_all(&root).unwrap();
        let mut config = ConfigStore::load_from(self.config()).unwrap();
        config.upsert_project(ProjectEntry::directory(
            id.to_owned(),
            id.to_owned(),
            id.to_owned(),
            root,
        ));
        config.save().unwrap();
    }

    fn remove(&self, id: &str) {
        let mut config = ConfigStore::load_from(self.config()).unwrap();
        config.remove_project(id);
        config.save().unwrap();
    }

    /// The look at the config that a connection takes every second.
    async fn look(&self, outgoing: &mpsc::UnboundedSender<Value>) {
        let _ = reconcile_projects(&self.config(), &self.mcp, outgoing, true).await;
    }
}

fn answers(all: &[(&str, &str, u64, Option<usize>)]) -> Answers {
    all.iter()
        .map(|(project, server, delay, count)| {
            (
                ((*project).to_owned(), (*server).to_owned()),
                (*delay, *count),
            )
        })
        .collect()
}

/// Every frame, and when it was sent.
async fn record(
    mut results: UnboundedReceiver<Value>,
    start: tokio::time::Instant,
) -> Vec<(u128, String)> {
    let mut frames = Vec::new();
    while let Some(frame) = results.recv().await {
        frames.push((start.elapsed().as_millis(), frame.to_string()));
    }
    frames
}

/// The servers of a catalog, in short.
fn servers(frame: &Value) -> Vec<String> {
    let tools = frame["tools"].as_array().unwrap();
    let mut servers = tools
        .iter()
        .map(|tool| tool["server"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    servers.dedup();
    servers
}

/// When each frame came, for which project, and with which servers.
async fn sent(fixture: &Fixture, during: Duration) -> Vec<(u128, String, Vec<String>)> {
    let (outgoing, results) = mpsc::unbounded_channel();
    let recording = tokio::spawn(record(results, tokio::time::Instant::now()));
    publish_mcp_catalogs(fixture.mcp.clone(), outgoing, true);
    sleep(during).await;
    recording
        .await
        .unwrap()
        .into_iter()
        .map(|(at, frame)| {
            let frame: Value = serde_json::from_str(&frame).unwrap();
            let project = frame["projectId"].as_str().unwrap().to_owned();
            (at, project, servers(&frame))
        })
        .collect()
}

fn row(at: u128, project: &str, servers: &[&str]) -> (u128, String, Vec<String>) {
    let servers = servers.iter().map(|name| (*name).to_owned()).collect();
    (at, project.to_owned(), servers)
}

#[tokio::test(start_paused = true)]
async fn a_server_that_hangs_holds_back_nobody_for_long() {
    let late = [
        ("prj_a", "ok", 100, Some(2)),
        ("prj_a", "hangs", 20_000, None),
        ("prj_b", "ok", 100, Some(2)),
        ("prj_b", "hangs", 20_000, None),
    ];
    let fixture = Fixture::new(&["prj_a", "prj_b"], &["hangs", "ok"], answers(&late));
    // The relay is not told again what it has.
    assert_eq!(
        sent(&fixture, millis(60_000)).await,
        [row(1_000, "prj_a", &["ok"]), row(1_000, "prj_b", &["ok"])]
    );
}

#[tokio::test(start_paused = true)]
async fn servers_that_come_late_are_added_when_they_answer() {
    let late = [
        ("prj_a", "a", 100, Some(1)),
        ("prj_a", "b", 2_500, Some(1)),
        ("prj_a", "c", 9_000, Some(1)),
    ];
    let fixture = Fixture::new(&["prj_a"], &["a", "b", "c"], answers(&late));
    assert_eq!(
        sent(&fixture, millis(60_000)).await,
        [
            row(1_000, "prj_a", &["a"]),
            row(3_000, "prj_a", &["a", "b"]),
            row(9_000, "prj_a", &["a", "b", "c"]),
        ]
    );
}

/// A project that moved is told once, as before: what its old directory
/// offered would otherwise go away and come back.
#[tokio::test(start_paused = true)]
async fn a_project_that_moves_beside_a_late_server_is_told_once() {
    let late = [("prj_a", "a", 100, Some(1)), ("prj_a", "b", 5_000, Some(1))];
    let fixture = Fixture::new(&["prj_a"], &["a", "b"], answers(&late));
    assert!(fixture.mcp.discover().await.is_empty());
    let (outgoing, results) = mpsc::unbounded_channel();
    let recording = tokio::spawn(record(results, tokio::time::Instant::now()));
    fixture.place("prj_a", "elsewhere");
    fixture.look(&outgoing).await;
    drop(outgoing);
    let frames = recording.await.unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].0, 5_000);
}

/// What a server says about a directory the project has left says nothing
/// about the one it is in, which is asked for itself.
#[tokio::test(start_paused = true)]
async fn an_answer_for_a_directory_the_project_has_left_is_dropped() {
    let late = [("prj_a", "a", 5_000, Some(1))];
    let fixture = Fixture::new(&["prj_a"], &["a"], answers(&late));
    let (outgoing, results) = mpsc::unbounded_channel();
    let recording = tokio::spawn(record(results, tokio::time::Instant::now()));
    publish_mcp_catalogs(fixture.mcp.clone(), outgoing.clone(), true);
    sleep(millis(500)).await;
    fixture.place("prj_a", "elsewhere");
    fixture.look(&outgoing).await;
    drop(outgoing);
    let frames = recording.await.unwrap();
    let frames = frames
        .into_iter()
        .map(|(at, frame)| (at, servers(&serde_json::from_str(&frame).unwrap()).len()))
        .collect::<Vec<_>>();
    // Nothing when the old answer comes, and the tools when the new one does.
    assert_eq!(frames, [(5_000, 0), (10_000, 1)]);
}

/// The same numbers on every run, so a failure can be run again.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, end: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 33) % end
    }

    fn one_in(&mut self, end: u64) -> bool {
        self.below(end) == 0
    }
}

const PROJECTS: [&str; 4] = ["prj_a", "prj_b", "prj_c", "prj_d"];
const SERVERS: [&str; 4] = ["a", "a__b", "c", "d"];

fn some_answers(numbers: &mut Numbers, delay: impl Fn(&mut Numbers) -> u64) -> Answers {
    let mut answers = Answers::new();
    for project in PROJECTS {
        for server in SERVERS {
            let count = usize::try_from(numbers.below(4)).unwrap();
            let count = (!numbers.one_in(6)).then_some(count);
            let key = (project.to_owned(), server.to_owned());
            answers.insert(key, (delay(numbers), count));
        }
    }
    answers
}

/// Servers that answer in time are the everyday case: the same frames, byte
/// for byte, in the same order and at the same moment as before.
#[tokio::test(start_paused = true)]
async fn servers_that_answer_in_time_are_published_exactly_as_before() {
    for round in 1..=100_u64 {
        let numbers = &mut Numbers(round.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let projects = &PROJECTS[..usize::try_from(numbers.below(5)).unwrap()];
        let names = &SERVERS[..usize::try_from(numbers.below(5)).unwrap()];
        let answers = some_answers(numbers, |numbers| numbers.below(999));
        let mut runs = Vec::new();
        for before in [true, false] {
            let fixture = Fixture::new(projects, names, answers.clone());
            let (outgoing, results) = mpsc::unbounded_channel();
            let recording = tokio::spawn(record(results, tokio::time::Instant::now()));
            if !before {
                publish_mcp_catalogs(fixture.mcp.clone(), outgoing, true);
            } else if fixture.mcp.is_empty() {
                drop(outgoing);
            } else {
                publish_as_before(fixture.mcp.clone(), outgoing, true, None).await;
            }
            runs.push(recording.await.unwrap());
        }
        assert_eq!(runs[0], runs[1], "round {round}");
    }
}

/// Servers that are late, fail or have nothing, while projects come, go and
/// move and the connection drops. Once all is quiet the relay has what the
/// projects offer, nothing of a project that is gone, and no server was asked
/// twice at the same time.
#[tokio::test(start_paused = true)]
async fn whatever_happens_on_the_way_the_relay_ends_with_what_is_offered() {
    let mut early = 0;
    for round in 1..=300_u64 {
        let numbers = &mut Numbers(round.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let delays = [50, 400, 1_000, 1_700, 4_000, 20_000];
        let answers = some_answers(numbers, |numbers| {
            delays[usize::try_from(numbers.below(6)).unwrap()] + numbers.below(3)
        });
        let fixture = Fixture::new(&PROJECTS[..2], &SERVERS, answers);
        let (mut outgoing, mut results) = mpsc::unbounded_channel();
        publish_mcp_catalogs(fixture.mcp.clone(), outgoing.clone(), true);
        for _ in 0..numbers.below(8) {
            sleep(millis(numbers.below(6_000))).await;
            let id = PROJECTS[usize::try_from(numbers.below(4)).unwrap()];
            match numbers.below(4) {
                0 => fixture.remove(id),
                1 => fixture.place(id, "here"),
                2 => fixture.place(id, "elsewhere"),
                _ => {
                    // The relay forgets every catalog when it hears hello.
                    (outgoing, results) = mpsc::unbounded_channel();
                    publish_mcp_catalogs(fixture.mcp.clone(), outgoing.clone(), true);
                }
            }
            fixture.look(&outgoing).await;
        }
        sleep(Duration::from_secs(300)).await;

        let mut relay = HashMap::new();
        while let Ok(frame) = results.try_recv() {
            let id = frame["projectId"].as_str().unwrap().to_owned();
            early += usize::from(relay.contains_key(&id));
            relay.insert(id, frame["tools"].clone());
        }
        relay.retain(|_, tools| *tools != json!([]));
        let offered = fixture.mcp.catalogs().0;
        let offered = offered
            .into_iter()
            .filter(|(_, tools)| !tools.is_empty())
            .map(|(id, tools)| (id, json!(tools)))
            .collect::<HashMap<_, _>>();
        assert_eq!(relay, offered, "round {round}");
        let asked = fixture.asked.lock().unwrap();
        assert!(asked.values().all(|asked| *asked == (0, 1)), "{asked:?}");
    }
    assert!(early > 0);
}
