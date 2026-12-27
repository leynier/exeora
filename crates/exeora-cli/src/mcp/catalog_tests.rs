//! Looking up one tool against building the catalogs of every project, which
//! is how it was found before, over configurations made to tell them apart.

use super::{names::CATALOGS_BUILT, *};
use crate::{
    policy::POLICY_FILENAME,
    protocol::{MAX_MCP_CATALOG_BYTES, MAX_MCP_TOOLS_PER_PROJECT},
};
use std::fmt::Write as _;
use tempfile::{TempDir, tempdir};

/// The catalogs as they were built before a project's could be built alone.
fn every_catalog(manager: &McpManager) -> (Vec<(String, Vec<McpToolDescriptor>)>, Vec<String>) {
    let projects = manager.projects();
    let discovered = manager.discovered();
    let mut warnings = Vec::new();
    let catalogs = projects
        .iter()
        .map(|entry| {
            let tools = entry
                .servers
                .keys()
                .filter_map(|name| {
                    discovered
                        .tools
                        .get(&(entry.project.id.clone(), name.clone()))
                })
                .flatten()
                .cloned()
                .collect();
            let (tools, omitted) = publishable_catalog(tools);
            if omitted > 0 {
                warnings.push(format!(
                    "{} has more MCP tools than one project can publish; {omitted} were left out.",
                    entry.project.slug
                ));
            }
            (entry.project.id.clone(), tools)
        })
        .collect();
    (catalogs, warnings)
}

/// The lookup as it was: every catalog, then the project, then the tool.
fn found_in_every_catalog<'a>(
    catalogs: &'a [(String, Vec<McpToolDescriptor>)],
    project_id: &str,
    server: &str,
    name: &str,
) -> Option<&'a McpToolDescriptor> {
    catalogs
        .iter()
        .find(|(id, _)| id == project_id)?
        .1
        .iter()
        .find(|tool| tool.server == server && tool.name == name)
}

/// The same numbers on every run, so a failure can be run again.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, end: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 >> 33).unwrap() % end
    }

    fn one_in(&mut self, end: usize) -> bool {
        self.below(end) == 0
    }

    fn pick<'a>(&mut self, values: &'a [String]) -> &'a str {
        &values[self.below(values.len())]
    }
}

const PROJECTS: [&str; 4] = ["prj_a", "prj_A", "prj_b", "prj_aa"];

/// Names that become the same once sanitized, that differ in case only, that
/// are longer than an exposed name may be, and that no server may have.
fn server_names() -> Vec<String> {
    let mut names = ["fs", "FS", "a.b", "a/b", "a_b", "a_b__c", "", "é"].map(str::to_owned);
    names.sort();
    let mut names = names.to_vec();
    names.extend(["s".repeat(64), "s".repeat(65)]);
    names
}

fn tool_names() -> Vec<String> {
    let mut names = [
        "read", "Read", "re.ad", "re/ad", "re_ad", "c__read", "", "ñ",
    ]
    .map(str::to_owned)
    .to_vec();
    names.extend([
        "t".repeat(64),
        "t".repeat(300),
        format!("{}x", "t".repeat(300)),
    ]);
    names
}

fn listed(numbers: &mut Numbers, project_id: &str, server: &str) -> Vec<McpToolDescriptor> {
    let pool = tool_names();
    let names = (0..numbers.below(5))
        .map(|_| numbers.pick(&pool).to_owned())
        .collect::<Vec<_>>();
    names
        .into_iter()
        .enumerate()
        .map(|(index, name)| McpToolDescriptor {
            exposed_name: exposed_name(server, &name),
            server: server.to_owned(),
            name,
            title: numbers.one_in(3).then(|| format!("Title {index}")),
            // Whose tool it is, and which of two with one name.
            description: Some(format!("{project_id} {index}")),
            input_schema: serde_json::json!({ "type": "object", "n": index }),
            annotations: numbers.one_in(2).then(|| McpToolAnnotations {
                read_only_hint: [None, Some(true), Some(false)][numbers.below(3)],
                ..Default::default()
            }),
        })
        .collect()
}

fn user_config(numbers: &mut Numbers) -> McpUserConfig {
    let mut mcp_servers = BTreeMap::new();
    for name in server_names() {
        if numbers.one_in(3) {
            continue;
        }
        let config = McpServerConfig {
            enabled: !numbers.one_in(6),
            command: (!numbers.one_in(8)).then(|| "never-started".to_owned()),
            url: numbers
                .one_in(8)
                .then(|| "http://127.0.0.1:9/mcp".to_owned()),
            ..Default::default()
        };
        mcp_servers.insert(name, config);
    }
    McpUserConfig {
        mcp_servers,
        trust_project_servers: numbers.one_in(2),
    }
}

/// What a project may say in `exeora.toml`: a server switched off, one of
/// its own, one that replaces the user's, or something that is not TOML.
fn write_policy(numbers: &mut Numbers, root: &Path) {
    let mut text = String::from("mode = \"allow_all\"\n");
    for name in server_names() {
        match numbers.below(6) {
            0 => write!(text, "[mcp.servers.\"{name}\"]\nenabled = false\n").unwrap(),
            1 => write!(text, "[mcp.servers.\"{name}\"]\ncommand = \"own\"\n").unwrap(),
            _ => {}
        }
    }
    if numbers.one_in(10) {
        text.push_str("[mcp");
    }
    fs::write(root.join(POLICY_FILENAME), text).unwrap();
}

fn some_projects(numbers: &mut Numbers, roots: &[TempDir]) -> Vec<ProjectEntry> {
    // The same id twice, with two directories, is a config nobody should
    // have; the first of them is the one that answers.
    (0..numbers.below(5))
        .map(|_| {
            let id = PROJECTS[numbers.below(PROJECTS.len())];
            let root = roots[numbers.below(roots.len())].path().to_path_buf();
            ProjectEntry::directory(id.to_owned(), id.to_owned(), id.to_owned(), root)
        })
        .collect()
}

/// Some servers answer, some fail, some are still starting and some that had
/// answered answer something else.
fn discover_some(numbers: &mut Numbers, manager: &McpManager) {
    for project_id in PROJECTS {
        for server in server_names() {
            let key = (project_id.to_owned(), server.clone());
            match numbers.below(6) {
                0..3 => {
                    let tools = listed(numbers, project_id, &server);
                    manager.discovered().tools.insert(key, tools);
                }
                3 => {
                    let mut discovered = manager.discovered();
                    discovered.tools.remove(&key);
                    let failure = ("unavailable".to_owned(), Instant::now());
                    discovered.failures.insert(key, failure);
                }
                _ => {}
            }
        }
    }
}

#[derive(Debug, Default)]
struct Seen {
    found: usize,
    missed: usize,
    hashed: usize,
}

/// Asks both ways for one tool, and says what came of it.
fn same_answer(
    manager: &McpManager,
    catalogs: &[(String, Vec<McpToolDescriptor>)],
    (project_id, server, name): (&str, &str, &str),
    seen: &mut Seen,
) {
    let expected = found_in_every_catalog(catalogs, project_id, server, name);
    let actual = manager.tool(project_id, server, name);
    assert_eq!(
        actual.as_ref(),
        expected,
        "{project_id} {server:?} {name:?}"
    );
    let Some(tool) = actual else {
        seen.missed += 1;
        return;
    };
    seen.found += 1;
    seen.hashed += usize::from(tool.exposed_name != exposed_name(server, name));
    let owner = tool.description.unwrap();
    assert_eq!(owner.split(' ').next(), Some(project_id));
}

fn same_answers(numbers: &mut Numbers, manager: &McpManager, seen: &mut Seen) {
    let (catalogs, warnings) = every_catalog(manager);
    // What goes to the relay, and in which order.
    let published = manager.catalogs();
    assert_eq!(published.1, warnings);
    assert_eq!(
        serde_json::to_string(&published.0).unwrap(),
        serde_json::to_string(&catalogs).unwrap()
    );

    let mut projects = PROJECTS.map(str::to_owned).to_vec();
    projects.extend(["", "prj_none", "PRJ_A"].map(str::to_owned));
    let mut servers = server_names();
    servers.extend(["Fs", "none"].map(str::to_owned));
    let mut names = tool_names();
    names.extend(["READ", "none"].map(str::to_owned));
    names.push("t".repeat(10_000));
    for _ in 0..6 {
        let asked = (
            numbers.pick(&projects),
            numbers.pick(&servers),
            numbers.pick(&names),
        );
        same_answer(manager, &catalogs, asked, seen);
    }
    // What is published is found, but not by the name it is exposed under
    // nor from another project.
    for (project_id, tools) in &catalogs {
        if !tools.is_empty() {
            let tool = &tools[numbers.below(tools.len())];
            let other = numbers.pick(&projects);
            for asked in [
                (project_id.as_str(), &*tool.server, &*tool.name),
                (project_id, &tool.server, &tool.exposed_name),
                (other, &tool.server, &tool.name),
            ] {
                same_answer(manager, &catalogs, asked, seen);
            }
        }
    }
}

const ROUNDS: u64 = 30;

#[tokio::test]
async fn one_project_answers_what_the_catalogs_of_all_of_them_do() {
    let mut seen = Seen::default();
    for round in 1..=ROUNDS {
        let numbers = &mut Numbers(round.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let roots = [(); 3].map(|()| tempdir().unwrap());
        for root in &roots {
            write_policy(numbers, root.path());
        }
        let manager = McpManager::new(&user_config(numbers), &some_projects(numbers, &roots));
        same_answers(numbers, &manager, &mut seen);
        for _ in 0..2 {
            discover_some(numbers, &manager);
            same_answers(numbers, &manager, &mut seen);
            // Projects come, go and move, and what they had is forgotten
            // before anything of theirs is discovered again.
            manager.reconcile(&some_projects(numbers, &roots)).await;
            same_answers(numbers, &manager, &mut seen);
        }
    }
    assert!(
        seen.found > 0 && seen.missed > 0 && seen.hashed > 0,
        "{seen:?}"
    );
}

fn one_server(projects: &[ProjectEntry]) -> McpManager {
    let server = McpServerConfig {
        command: Some("never-started".to_owned()),
        ..Default::default()
    };
    let user = McpUserConfig {
        mcp_servers: BTreeMap::from([("fs".to_owned(), server)]),
        trust_project_servers: false,
    };
    McpManager::new(&user, projects)
}

fn project(id: &str, root: &Path) -> ProjectEntry {
    ProjectEntry::directory(id.to_owned(), id.to_owned(), id.to_owned(), root.into())
}

/// The budgets are of one project: what another has does not count, and what
/// is over them is not found.
#[test]
fn the_budgets_leave_out_the_same_tools() {
    let root = tempdir().unwrap();
    let manager = one_server(&["prj_many", "prj_large"].map(|id| project(id, root.path())));
    let tool = |name: String, schema: Value| McpToolDescriptor {
        exposed_name: exposed_name("fs", &name),
        server: "fs".to_owned(),
        name,
        title: None,
        description: None,
        input_schema: schema,
        annotations: None,
    };
    let many = (0..MAX_MCP_TOOLS_PER_PROJECT + 2)
        .map(|index| tool(format!("tool{index:03}"), Value::Null))
        .collect();
    // Two of these do not fit together. The small one after them still does.
    let text = Value::String("x".repeat(MAX_MCP_CATALOG_BYTES / 2));
    let large = [("a", &text), ("b", &text), ("c", &Value::Null)]
        .map(|(name, schema)| tool(name.to_owned(), schema.clone()))
        .to_vec();
    for (id, tools) in [("prj_many", many), ("prj_large", large)] {
        let key = (id.to_owned(), "fs".to_owned());
        manager.discovered().tools.insert(key, tools);
    }

    let (catalogs, warnings) = every_catalog(&manager);
    assert_eq!(warnings.len(), 2);
    for (project_id, name, kept) in [
        ("prj_many", "tool000", true),
        ("prj_many", "tool255", true),
        ("prj_many", "tool256", false),
        ("prj_large", "a", true),
        ("prj_large", "b", false),
        ("prj_large", "c", true),
        ("prj_large", "tool000", false),
    ] {
        let found = manager.tool(project_id, "fs", name);
        let expected = found_in_every_catalog(&catalogs, project_id, "fs", name);
        // Not `assert_eq`, which would print the schemas.
        assert!(found.as_ref() == expected, "{project_id} {name}");
        assert_eq!(found.is_some(), kept, "{project_id} {name}");
    }
}

#[test]
fn a_lookup_builds_the_catalog_of_its_own_project_only() {
    let root = tempdir().unwrap();
    let projects = (0..25)
        .map(|index| project(&format!("prj_{index}"), root.path()))
        .collect::<Vec<_>>();
    let manager = one_server(&projects);
    let built = |project_id: &str| {
        let before = CATALOGS_BUILT.get();
        let _ = manager.tool(project_id, "fs", "read");
        CATALOGS_BUILT.get() - before
    };

    assert_eq!(built("prj_0"), 1);
    assert_eq!(built("prj_24"), 1);
    assert_eq!(built("prj_none"), 0);
}

/// Names made to clash: with another server's, with one that is only equal
/// once shortened, and with the hashed name another clash ends in.
fn clashing(numbers: &mut Numbers, server: &str) -> Vec<McpToolDescriptor> {
    let hashed = |server: &str, name: &str| {
        let mut two = ["x", server].map(|server| McpToolDescriptor {
            exposed_name: "mcp__a_b__read".to_owned(),
            server: server.to_owned(),
            name: name.to_owned(),
            title: None,
            description: None,
            input_schema: Value::Null,
            annotations: None,
        });
        super::names::resolve_exposed_name_collisions(&mut two);
        two[1].exposed_name["mcp__a_b__".len()..].to_owned()
    };
    let shortened = exposed_name("a_b", &"t".repeat(300))["mcp__a_b__".len()..].to_owned();
    let mut pool = tool_names();
    pool.extend([
        hashed("a.b", "read"),
        hashed("a/b", "read"),
        hashed("a/b", "re.ad"),
        shortened,
    ]);
    let mut tools = listed(numbers, "prj_a", server);
    for tool in &mut tools {
        numbers.pick(&pool).clone_into(&mut tool.name);
        tool.exposed_name = exposed_name(server, &tool.name);
    }
    if numbers.one_in(4) {
        // Enough to push others over the budget of a project.
        let more = numbers.below(MAX_MCP_TOOLS_PER_PROJECT);
        tools.extend((0..more).map(|index| McpToolDescriptor {
            exposed_name: exposed_name(server, &format!("many{index}")),
            server: server.to_owned(),
            name: format!("many{index}"),
            title: None,
            description: None,
            input_schema: Value::Null,
            annotations: None,
        }));
    }
    tools
}

/// Who a name means: the first tool that has it, which is the one the relay
/// takes.
fn meanings(tools: &[McpToolDescriptor]) -> HashMap<String, (String, String)> {
    let mut meanings = HashMap::new();
    for tool in tools {
        meanings
            .entry(tool.exposed_name.clone())
            .or_insert_with(|| (tool.server.clone(), tool.name.clone()));
    }
    meanings
}

/// Whatever order the servers answer in, the catalog ends as the one that is
/// made from all of them at once, and on the way there no name is offered
/// that ends up meaning another tool, and no tool under a name it loses to a
/// clash.
#[tokio::test]
async fn no_name_offered_on_the_way_means_another_tool_in_the_end() {
    let (mut offered, mut held_back, mut left_out) = (0, 0, 0);
    for round in 1..=400_u64 {
        let numbers = &mut Numbers(round.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let root = tempdir().unwrap();
        let mcp_servers = ["a.b", "a/b", "a_b", "a_b__c", "a", "fs", &"a".repeat(64)]
            .into_iter()
            .filter(|_| !numbers.one_in(4))
            .map(|name| {
                let server = McpServerConfig {
                    command: Some("never-started".to_owned()),
                    ..Default::default()
                };
                (name.to_owned(), server)
            })
            .collect::<BTreeMap<_, _>>();
        let answers = mcp_servers
            .keys()
            .map(|name| {
                let answer = (!numbers.one_in(6)).then(|| clashing(numbers, name));
                (name.clone(), answer)
            })
            .collect::<HashMap<_, _>>();
        let user = McpUserConfig {
            mcp_servers,
            trust_project_servers: false,
        };
        let mut finals = Vec::new();
        for _ in 0..3 {
            let manager = McpManager::new(&user, &[project("prj_a", root.path())]);
            let entry = manager.projects()[0].clone();
            let mut asked = entry.servers.keys().cloned().collect::<Vec<_>>();
            let mut partial = Vec::new();
            while !asked.is_empty() {
                let known = manager.known_catalogs();
                partial.push(
                    known
                        .into_iter()
                        .map(|(_, tools)| tools)
                        .next()
                        .unwrap_or_default(),
                );
                let next = asked.swap_remove(numbers.below(asked.len()));
                let answer = answers[&next].clone();
                let _ = manager.learn(&entry, &next, answer.ok_or_else(|| anyhow!("unavailable")));
            }
            let (every, _) = every_catalog(&manager);
            let last = manager.catalogs().0.remove(0).1;
            assert!(every[0].1 == last, "round {round}");
            let known = manager.discovered().tools.values().map(Vec::len).sum();
            let meant = meanings(&last);
            let names = last
                .iter()
                .map(|tool| ((&tool.server, &tool.name), &tool.exposed_name))
                .collect::<HashMap<_, _>>();
            for partial in partial {
                held_back += usize::from(partial.len() < known);
                for (name, tool) in meanings(&partial) {
                    offered += 1;
                    match meant.get(&name) {
                        Some(end) => assert_eq!(end, &tool, "round {round}: {name}"),
                        // Only the budgets take a tool back, never a clash.
                        None => {
                            left_out += 1;
                            assert!(!names.contains_key(&(&tool.0, &tool.1)), "{name}");
                            assert_eq!(last.len(), MAX_MCP_TOOLS_PER_PROJECT);
                        }
                    }
                }
            }
            finals.push(last);
        }
        assert!(
            finals.iter().all(|last| *last == finals[0]),
            "round {round}"
        );
    }
    assert!(offered > 0 && held_back > 0 && left_out > 0);
}
