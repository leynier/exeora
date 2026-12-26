mod config;
mod error_text;
mod http_client;
mod names;
mod sessions;
mod transport;

pub use config::{MCP_CONFIG_FILENAME, McpServerConfig, McpUserConfig, user_config_path};
pub use names::{McpToolAnnotations, McpToolDescriptor};

use crate::config::ProjectEntry;
use anyhow::{Context, Result, anyhow, bail};
use config::{ResolvedServer, effective_servers, validate_server};
use futures_util::future::join_all;
use names::{NameSpace, exposed_name, publishable_catalog};
use rmcp::{ServiceError, model::CallToolRequestParams};
use serde_json::{Map, Value};
use sessions::{ClientKey, Sessions};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    future::Future,
    path::Path,
    sync::{Arc, Mutex as SyncMutex},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use transport::{Handshake, McpClient, connect_server};

const MCP_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);
const MCP_TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(300);
/// What a call is answered with when its server went away under it.
const CALL_LOST: &str = "no result came back from the server. The tool may already have done \
    its work, so the call was not repeated. The next call connects again if it has to";
/// How soon a server that failed is tried again, on the next reconnect.
const MCP_RETRY_AFTER: Duration = Duration::from_secs(30);

struct ProjectServers {
    project: ProjectEntry,
    servers: BTreeMap<String, ResolvedServer>,
    /// The servers that ignored the first question, by name. They are not
    /// asked again while `connect` runs and the project stays where it is,
    /// unless they cannot be connected the older way.
    silent: SyncMutex<HashSet<String>>,
}

impl ProjectServers {
    fn silent(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.silent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn handshake(&self, server: &str) -> Handshake {
        if self.silent().contains(server) {
            Handshake::Older
        } else {
            Handshake::Ask
        }
    }

    fn remember(&self, server: &str, handshake: Handshake) {
        match handshake {
            Handshake::Older => self.silent().insert(server.to_owned()),
            Handshake::Ask => self.silent().remove(server),
        };
    }
}

type ServerKey = (String, String);

#[derive(Default)]
struct Discovered {
    tools: HashMap<ServerKey, Vec<McpToolDescriptor>>,
    failures: HashMap<ServerKey, (String, Instant)>,
}

impl Discovered {
    /// What one project publishes of what its servers listed, and how many
    /// tools had to be left out.
    fn catalog(&self, entry: &ProjectServers) -> (Vec<McpToolDescriptor>, usize) {
        let tools = entry
            .servers
            .keys()
            .filter_map(|name| self.tools.get(&(entry.project.id.clone(), name.clone())))
            .flatten()
            .cloned()
            .collect();
        publishable_catalog(tools)
    }
}

/// What changed when the projects of a running connection were read again.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProjectChanges {
    /// Projects that are served now and were not: their catalog is to be
    /// discovered and published.
    pub added: Vec<String>,
    /// Projects that are no longer served: whatever was published for them
    /// is to be taken back.
    pub removed: Vec<String>,
    pub warnings: Vec<String>,
}

impl ProjectChanges {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.warnings.is_empty()
    }
}

/// Upstream MCP clients owned by `exeora connect`.
///
/// Discovery runs in the background and never holds up the connection: native
/// tools work from the first second, and proxied ones appear once their server
/// answered. A server that failed is retried on a later reconnect. No lock is
/// held while an upstream server is being called, so one slow tool does not
/// queue the others behind it.
///
/// The projects are not fixed at start. One that is cloned, or added from
/// another terminal, while the connection is up is taken in by `reconcile`,
/// and one that is removed is let go, without the connection being made again.
pub struct McpManager {
    user: McpUserConfig,
    projects: SyncMutex<Vec<Arc<ProjectServers>>>,
    discovered: SyncMutex<Discovered>,
    discovery: Mutex<()>,
    sessions: Sessions,
    warnings: Vec<String>,
    /// Answers for the servers, so a test decides when and what.
    #[cfg(test)]
    pub stand_in: Option<StandIn>,
}

#[cfg(test)]
pub type StandIn = Box<
    dyn Fn(&str, &str) -> futures_util::future::BoxFuture<'static, Result<Vec<McpToolDescriptor>>>
        + Send
        + Sync,
>;

/// The servers of one project, and what had to be left out of them.
fn project_servers(user: &McpUserConfig, project: &ProjectEntry) -> (ProjectServers, Vec<String>) {
    let (mut servers, mut warnings) = effective_servers(user, &project.root);
    servers.retain(|name, server| match validate_server(name, &server.config) {
        Ok(()) => true,
        Err(error) => {
            warnings.push(format!("{}: {error}", project.slug));
            false
        }
    });
    (
        ProjectServers {
            project: project.clone(),
            servers,
            silent: SyncMutex::default(),
        },
        warnings,
    )
}

impl McpManager {
    /// Reads `mcp.json` beside `config_path` and each project's `exeora.toml`.
    pub fn load(config_path: &Path, projects: &[ProjectEntry]) -> Self {
        match McpUserConfig::load(config_path) {
            Ok(user) => Self::new(&user, projects),
            Err(error) => {
                let mut manager = Self::new(&McpUserConfig::default(), projects);
                manager.warnings.insert(0, format!("{error:#}"));
                manager
            }
        }
    }

    pub fn new(user: &McpUserConfig, projects: &[ProjectEntry]) -> Self {
        let mut warnings = Vec::new();
        let projects = projects
            .iter()
            .map(|project| {
                let (entry, problems) = project_servers(user, project);
                warnings.extend(problems);
                Arc::new(entry)
            })
            .collect();
        Self {
            user: user.clone(),
            projects: SyncMutex::new(projects),
            discovered: SyncMutex::new(Discovered::default()),
            discovery: Mutex::new(()),
            sessions: Sessions::default(),
            warnings,
            #[cfg(test)]
            stand_in: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.projects().iter().all(|entry| entry.servers.is_empty())
    }

    /// Whether this project has a server to list tools from.
    pub fn serves(&self, project_id: &str) -> bool {
        self.projects()
            .iter()
            .any(|entry| entry.project.id == project_id && !entry.servers.is_empty())
    }

    /// Brings the projects in line with what the config says now.
    ///
    /// A project is the same one while its id and its directory are: its
    /// servers come from the `exeora.toml` of that directory and run in it,
    /// so one that moved is let go and taken in again. What was discovered
    /// for a project that left is forgotten and its sessions are ended, so
    /// it costs nothing once nobody can call it.
    pub async fn reconcile(&self, current: &[ProjectEntry]) -> ProjectChanges {
        let mut changes = ProjectChanges::default();
        {
            let mut projects = self
                .projects
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let same = |entry: &ProjectServers, project: &ProjectEntry| {
                entry.project.id == project.id && entry.project.root == project.root
            };
            projects.retain(|entry| {
                let stays = current.iter().any(|project| same(entry, project));
                if !stays {
                    changes.removed.push(entry.project.id.clone());
                }
                stays
            });
            for project in current {
                if projects.iter().any(|entry| same(entry, project)) {
                    continue;
                }
                let (entry, warnings) = project_servers(&self.user, project);
                changes.warnings.extend(warnings);
                changes.added.push(project.id.clone());
                projects.push(Arc::new(entry));
            }
        }
        if changes.removed.is_empty() {
            return changes;
        }
        {
            let mut discovered = self.discovered();
            discovered
                .tools
                .retain(|(project_id, _), _| !changes.removed.contains(project_id));
            discovered
                .failures
                .retain(|(project_id, _), _| !changes.removed.contains(project_id));
        }
        // A project that moved keeps its id. Only the sessions of the
        // directory it left are ended, which `kill_root` did when the root
        // went; the ones that have no directory go here.
        self.sessions.end(|key| {
            changes.removed.contains(&key.project_id)
                && (key.root.is_none() || !changes.added.contains(&key.project_id))
        });
        changes
    }

    fn projects(&self) -> Vec<Arc<ProjectServers>> {
        self.projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Connects every server not yet discovered, in parallel, and lists its
    /// tools. Returns a message for each failure that is new or changed.
    pub async fn discover(&self) -> Vec<String> {
        let _running = self.discovery.lock().await;
        let projects = self.projects();
        let pending = {
            let discovered = self.discovered();
            projects
                .iter()
                .flat_map(|entry| {
                    entry
                        .servers
                        .iter()
                        .map(move |(name, server)| (entry, name, server))
                })
                .filter(|(entry, name, _)| {
                    let key = (entry.project.id.clone(), (*name).clone());
                    !discovered.tools.contains_key(&key)
                        && discovered
                            .failures
                            .get(&key)
                            .is_none_or(|(_, at)| at.elapsed() >= MCP_RETRY_AFTER)
                })
                .collect::<Vec<_>>()
        };

        // Each answer counts from the moment it comes, so that what is known
        // can be told while others are late.
        let messages = join_all(pending.into_iter().map(|(entry, name, server)| async move {
            let result = self
                .list_tools(entry, name, server)
                .await
                .map_err(|error| error_text::shown(&error, name, server));
            self.learn(entry, name, result)
        }))
        .await;
        messages.into_iter().flatten().collect()
    }

    /// Takes the answer of one server. Returns a message for a failure that
    /// is new or changed.
    fn learn(
        &self,
        entry: &Arc<ProjectServers>,
        name: &str,
        result: Result<Vec<McpToolDescriptor>>,
    ) -> Option<String> {
        // What was asked of a project that left while its servers were
        // answering is dropped: there is nobody to publish it for.
        let served = self.projects();
        if !served.iter().any(|current| Arc::ptr_eq(current, entry)) {
            return None;
        }
        let key = (entry.project.id.clone(), name.to_owned());
        let mut discovered = self.discovered();
        match result {
            Ok(tools) => {
                discovered.failures.remove(&key);
                discovered.tools.insert(key, tools);
                None
            }
            Err(error) => {
                let message = format!(
                    "MCP server `{name}` for {} is unavailable: {error:#}",
                    entry.project.slug
                );
                let changed = discovered
                    .failures
                    .get(&key)
                    .is_none_or(|(previous, _)| previous != &message);
                discovered
                    .failures
                    .insert(key, (message.clone(), Instant::now()));
                changed.then_some(message)
            }
        }
    }

    /// The tools of each project that can be offered while some of its servers
    /// have not answered. Projects without any are left out.
    ///
    /// Two tools that want the same name both get another one, so a tool whose
    /// name a missing server could still want is held back. Every other name
    /// is the one the tool will have in the end.
    pub fn known_catalogs(&self) -> Vec<(String, Vec<McpToolDescriptor>)> {
        let discovered = self.discovered();
        let known = |entry: &Arc<ProjectServers>| {
            let id = &entry.project.id;
            let missing = entry
                .servers
                .keys()
                .filter(|name| {
                    !discovered
                        .tools
                        .contains_key(&(id.clone(), (*name).clone()))
                })
                .map(|name| NameSpace::of(name))
                .collect::<Vec<_>>();
            let (mut tools, _) = discovered.catalog(entry);
            tools.retain(|tool| !missing.iter().any(|names| names.holds(&tool.exposed_name)));
            (!tools.is_empty()).then(|| (id.clone(), tools))
        };
        self.projects().iter().filter_map(known).collect()
    }

    /// Every project's publishable catalog, and a warning for each one that
    /// had to leave tools out to fit the relay's budgets.
    pub fn catalogs(&self) -> (Vec<(String, Vec<McpToolDescriptor>)>, Vec<String>) {
        let projects = self.projects();
        let discovered = self.discovered();
        let mut warnings = Vec::new();
        let catalogs = projects
            .iter()
            .map(|entry| {
                let (tools, omitted) = discovered.catalog(entry);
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

    /// The published descriptor of one upstream tool, if this project offers it.
    ///
    /// Builds the catalog of this project and of no other. Names and budgets
    /// are settled within one project, so it is the catalog `catalogs` makes.
    /// It is made anew each time: a call asks once to apply the policy and
    /// again when it runs, and the project may have changed in between.
    pub fn tool(&self, project_id: &str, server: &str, name: &str) -> Option<McpToolDescriptor> {
        let projects = self.projects();
        let entry = projects
            .iter()
            .find(|entry| entry.project.id == project_id)?;
        let (tools, _) = self.discovered().catalog(entry);
        tools
            .into_iter()
            .find(|tool| tool.server == server && tool.name == name)
    }

    /// Calls one upstream tool, in `root` for a stdio server.
    pub async fn call(
        &self,
        project_id: &str,
        root: &Path,
        server_name: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value> {
        let projects = self.projects();
        let (entry, server) = projects
            .iter()
            .find(|entry| entry.project.id == project_id)
            .and_then(|entry| entry.servers.get(server_name).map(|server| (entry, server)))
            .ok_or_else(|| {
                anyhow!("MCP server `{server_name}` is not configured for this project")
            })?;
        if self.tool(project_id, server_name, tool_name).is_none() {
            bail!("MCP tool `{server_name}/{tool_name}` is not exposed for this project");
        }
        let args = match arguments {
            Value::Object(args) => args,
            Value::Null => Map::new(),
            _ => bail!("MCP tool arguments must be an object"),
        };

        let shown = |error| error_text::shown(&error, server_name, server);
        let client = self
            .client_for(entry, root, server_name, server)
            .await
            .map_err(shown)?;
        self.sessions.calling(&client);
        let request = CallToolRequestParams::new(tool_name.to_owned()).with_arguments(args);
        let result = bounded(MCP_TOOL_CALL_TIMEOUT, async {
            client.call_tool(request).await.map_err(|error| {
                self.sessions.failed(&client, &error);
                // Not sent again: nothing tells a call that never arrived
                // from one whose answer was lost, and what a server says
                // about its tools is a hint, not a promise.
                let lost = matches!(
                    error,
                    ServiceError::TransportClosed | ServiceError::TransportSend(_)
                );
                let error = anyhow::Error::from(error);
                if lost {
                    error.context(CALL_LOST)
                } else {
                    error
                }
            })
        })
        .await
        .with_context(|| format!("MCP tool `{server_name}/{tool_name}` failed"))
        .map_err(shown)?;
        serde_json::to_value(result).context("Could not encode the MCP tool result")
    }

    /// Stops the stdio servers started in a workspace that is going away.
    pub async fn kill_root(&self, root: &Path) {
        let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        self.sessions
            .end(|key| key.root.as_deref() == Some(root.as_path()));
    }

    /// Ends every upstream session and the processes behind them.
    pub async fn shutdown(&self) {
        self.sessions.end(|_| true);
    }

    fn discovered(&self) -> std::sync::MutexGuard<'_, Discovered> {
        self.discovered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn list_tools(
        &self,
        entry: &ProjectServers,
        server_name: &str,
        server: &ResolvedServer,
    ) -> Result<Vec<McpToolDescriptor>> {
        #[cfg(test)]
        if let Some(stand_in) = &self.stand_in {
            return stand_in(&entry.project.id, server_name).await;
        }
        let client = self
            .client_for(entry, &entry.project.root, server_name, server)
            .await?;
        let tools = match bounded(MCP_DISCOVERY_TIMEOUT, async {
            client.list_all_tools().await.map_err(anyhow::Error::from)
        })
        .await
        {
            Ok(tools) => tools,
            Err(error) => {
                // A session that cannot list its tools is not worth keeping:
                // the retry should start the server afresh.
                self.sessions.forget(&client);
                return Err(error)
                    .with_context(|| format!("Could not list tools from `{server_name}`"));
            }
        };

        tools
            .into_iter()
            .map(|tool| {
                let name = tool.name.to_string();
                Ok(McpToolDescriptor {
                    exposed_name: exposed_name(server_name, &name),
                    server: server_name.to_owned(),
                    name,
                    title: tool.title,
                    description: tool.description.map(|value| value.into_owned()),
                    input_schema: serde_json::to_value(&*tool.input_schema)
                        .context("Could not encode an upstream tool schema")?,
                    annotations: tool.annotations.map(|hints| McpToolAnnotations {
                        read_only_hint: hints.read_only_hint,
                        destructive_hint: hints.destructive_hint,
                        idempotent_hint: hints.idempotent_hint,
                        open_world_hint: hints.open_world_hint,
                    }),
                })
            })
            .collect()
    }

    async fn client_for(
        &self,
        entry: &ProjectServers,
        root: &Path,
        server_name: &str,
        server: &ResolvedServer,
    ) -> Result<Arc<McpClient>> {
        let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let key = ClientKey {
            project_id: entry.project.id.clone(),
            server: server_name.to_owned(),
            root: server.config.command.is_some().then(|| root.clone()),
        };
        self.sessions
            .get(key, || async {
                let handshake = entry.handshake(server_name);
                let (client, next) = connect_server(server, &root, handshake).await;
                entry.remember(server_name, next);
                client
            })
            .await
            .with_context(|| format!("Could not connect to MCP server `{server_name}`"))
    }
}

async fn bounded<T>(duration: Duration, future: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(duration, future).await.map_err(|_| {
        anyhow!(
            "MCP operation timed out after {} seconds",
            duration.as_secs()
        )
    })?
}

#[cfg(test)]
mod catalog_tests;
#[cfg(all(test, unix))]
mod restart_tests;
#[cfg(all(test, unix))]
mod silent_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn bounds_a_pending_upstream_operation() {
        let result = bounded(Duration::from_millis(10), async {
            std::future::pending::<Result<()>>().await
        })
        .await;

        assert!(result.unwrap_err().to_string().contains("timed out"));
    }

    fn project(id: &str, root: &Path) -> ProjectEntry {
        ProjectEntry::directory(
            id.to_owned(),
            id.trim_start_matches("prj_").to_owned(),
            id.to_owned(),
            root.to_path_buf(),
        )
    }

    fn one_server() -> McpUserConfig {
        let mut servers = BTreeMap::new();
        servers.insert(
            "missing".to_owned(),
            McpServerConfig {
                command: Some("exeora-test-no-such-mcp-server".to_owned()),
                ..Default::default()
            },
        );
        McpUserConfig {
            mcp_servers: servers,
            trust_project_servers: false,
        }
    }

    fn published(manager: &McpManager) -> Vec<String> {
        manager
            .catalogs()
            .0
            .into_iter()
            .map(|(project_id, _)| project_id)
            .collect()
    }

    #[tokio::test]
    async fn takes_in_a_project_that_appeared_and_lets_go_of_one_that_left() {
        let dir = tempdir().expect("tempdir");
        let moved = tempdir().expect("tempdir");
        let a = project("prj_a", dir.path());
        let b = project("prj_b", dir.path());
        let manager = McpManager::new(&one_server(), std::slice::from_ref(&a));
        assert_eq!(manager.discover().await.len(), 1);

        // Nothing changed, which is what nearly every look finds.
        let same = manager.reconcile(std::slice::from_ref(&a)).await;
        assert!(same.is_empty());

        let grown = manager.reconcile(&[a.clone(), b.clone()]).await;
        assert_eq!(grown.added, ["prj_b"]);
        assert!(grown.removed.is_empty());
        assert!(manager.serves("prj_b"));
        assert_eq!(published(&manager), ["prj_a", "prj_b"]);
        // Only the one that is new is asked: the other was, a moment ago.
        let messages = manager.discover().await;
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("for b "), "{messages:?}");

        let shrunk = manager.reconcile(std::slice::from_ref(&b)).await;
        assert!(shrunk.added.is_empty());
        assert_eq!(shrunk.removed, ["prj_a"]);
        assert!(!manager.serves("prj_a"));
        assert_eq!(published(&manager), ["prj_b"]);
        assert!(
            manager
                .call("prj_a", dir.path(), "missing", "tool", Value::Null)
                .await
                .is_err()
        );

        // The same project in another directory is one that left and one
        // that came: its servers are those of the directory it is in.
        let elsewhere = manager.reconcile(&[project("prj_b", moved.path())]).await;
        assert_eq!(elsewhere.added, ["prj_b"]);
        assert_eq!(elsewhere.removed, ["prj_b"]);
        assert_eq!(published(&manager), ["prj_b"]);

        let emptied = manager.reconcile(&[]).await;
        assert_eq!(emptied.removed, ["prj_b"]);
        assert!(manager.is_empty());
        assert!(published(&manager).is_empty());
    }

    #[tokio::test]
    async fn a_server_that_fails_is_reported_once_and_not_retried_at_once() {
        let dir = tempdir().expect("tempdir");
        let mut servers = BTreeMap::new();
        servers.insert(
            "missing".to_owned(),
            McpServerConfig {
                command: Some("exeora-test-no-such-mcp-server".to_owned()),
                ..Default::default()
            },
        );
        let user = McpUserConfig {
            mcp_servers: servers,
            trust_project_servers: false,
        };
        let project = ProjectEntry {
            id: "prj_a".to_owned(),
            slug: "a".to_owned(),
            name: "A".to_owned(),
            root: dir.path().to_path_buf(),
            repo_url: None,
            default_branch: None,
        };
        let manager = McpManager::new(&user, &[project]);

        let first = manager.discover().await;
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("`missing`"));
        assert!(manager.discover().await.is_empty());
        let (catalogs, warnings) = manager.catalogs();
        assert_eq!(catalogs, vec![("prj_a".to_owned(), Vec::new())]);
        assert!(warnings.is_empty());
    }
}
