use crate::{
    CLI_VERSION,
    api::ApiClient,
    auth::{AuthManager, NotSignedIn},
    chatgpt::ChatgptService,
    cloud::hooks::gate::{self, Gate},
    config::{ConfigStore, ProjectEntry, WorkspaceEntry, WorkspaceSyncState},
    error::{ErrorCode, ExeoraError},
    mcp::McpManager,
    policy::{CommandPolicy, effective_policy, mcp_policy_allows, policy_allows},
    print::{err, out},
    protocol::{
        CLOUD_FEATURE, CLOUD_HOOKS_FEATURE, HEARTBEAT_INTERVAL_MS, HEARTBEAT_REQUEST,
        MAX_RESULT_BYTES, PRESENCE_SIGNAL_INTERVAL_MS, PROJECT_CLONE_FEATURE, PROTOCOL_VERSION,
        REJECTED_BACKOFF_MAX_MS, REJECTED_BACKOFF_MIN_MS, SOURCE_CONTROL_V1_FEATURE,
        SOURCE_CONTROL_V2_FEATURE, ToolName, WORKSPACE_V2_FEATURE, now_ms,
    },
    relay::{self, Event},
    tools::{CallScope, ToolEngine},
    workspace::{
        WorkspaceEngine,
        clone::{CloneContext, Repository, prepare_project},
    },
    workspaces::{self, CreateWorkspace, PublicWorkspace},
};
use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, MutexGuard, mpsc};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{
    Error as WebSocketError, Message, client::IntoClientRequest, http::HeaderValue,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use url::Url;

use minute::Minute;

pub struct ActiveCall {
    cancel: CancellationToken,
    /// The directory the call works in. None for the one call that has none
    /// yet: preparing a project is what makes the directory, so there is no
    /// served root whose removal should end it.
    root: Option<PathBuf>,
}

#[derive(Debug)]
struct ResolvedTarget {
    project: ProjectEntry,
    root: PathBuf,
    workspace_id: Option<String>,
    workspace_slug: Option<String>,
}

pub type InFlight = Arc<Mutex<HashMap<String, ActiveCall>>>;

/// The order workspaces are made and unmade in.
#[derive(Clone, Default)]
struct Lifecycle {
    /// Held by the one call that changes the workspaces of this machine, from
    /// before it looks at them until the gateway has been told.
    turn: Arc<Mutex<()>>,
    /// Checkouts being made or taken away that the config does not tell of
    /// yet. Git cannot be stopped half way, so the process waits for these
    /// before it ends: a checkout nobody wrote down is one nobody finds.
    unrecorded: TaskTracker,
}

impl Lifecycle {
    /// Waits for the turn of a call. The wait is as long as another call's
    /// git, and a call nobody waits for any more must not start after it. The
    /// gateway cancels a call it gave up on, but that message can be lost, so
    /// the deadline the call came with counts as well.
    async fn turn_of(
        &self,
        cancel: &CancellationToken,
        expires_at: Option<u64>,
    ) -> Result<MutexGuard<'_, ()>, ExeoraError> {
        let turn = self.turn.lock().await;
        not_cancelled(cancel)?;
        if expires_at.is_some_and(|expires| now_ms() > expires) {
            return Err(ExeoraError::new(
                ErrorCode::ToolTimeout,
                "The call expired before it started.",
            ));
        }
        Ok(turn)
    }

    /// Keeps calls that wait for their turn from starting, and waits until
    /// the config tells of what the current one did.
    async fn settle(&self, in_flight: &InFlight) {
        cancel_all(in_flight).await;
        self.unrecorded.close();
        self.unrecorded.wait().await;
    }
}

/// The frames of terminals whose opening waits at the gate, by session, in
/// the order they came.
type HeldTerminals = Arc<StdMutex<HashMap<String, Vec<Value>>>>;

/// Where the CLI runs, which decides what a lost connection means.
///
/// On a laptop, work started through the relay must not outlive it, so a
/// disconnect kills every terminal and foreground command at once, and what
/// runs in the background unless the connection is back within a minute: see
/// `minute`. On a cloud machine the CLI is
/// the machine's only tenant and its socket drops every time the machine is
/// paused; killing a dev server for that would make the pause visible in the
/// worst way. There the work survives, and only a stop ends it.
pub enum ConnectMode {
    Local,
    Cloud(Arc<crate::cloud::CloudRuntime>),
}

impl ConnectMode {
    fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    fn cloud(&self) -> Option<&Arc<crate::cloud::CloudRuntime>> {
        match self {
            Self::Cloud(runtime) => Some(runtime),
            Self::Local => None,
        }
    }
}

const CLOUD_WORKSPACE_MESSAGE: &str =
    "Cloud workspaces are machines, managed from the dashboard and the gateway, not from here.";
const CLOUD_PREPARE_MESSAGE: &str = "A cloud machine holds the one repository it was created for. Projects are put on Exeora Cloud from the dashboard and the gateway, not cloned from here.";
const CHATGPT_V1_FEATURE: &str = "chatgpt-v1";
/// Terminals that keep to the pace of a viewer that says what it has shown.
const TERMINAL_FLOW_FEATURE: &str = "terminal-flow-v1";
/// The largest valid relay frame is a little above the protocol's 1 MiB
/// result cap (MCP catalogs are larger), while still bounding JSON buffering
/// if a gateway or proxy sends an unexpected message.
const MAX_SOCKET_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SOCKET_FRAME_BYTES: usize = MAX_SOCKET_MESSAGE_BYTES;

fn relay_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_SOCKET_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_SOCKET_FRAME_BYTES))
        .max_write_buffer_size(MAX_SOCKET_MESSAGE_BYTES)
}

/// A frame that is work, and so a reason to keep a cloud machine awake. The
/// acknowledgements are deliberately not: an idle CLI receives those forever.
fn is_work_frame(kind: Option<&str>) -> bool {
    matches!(
        kind,
        Some("tool.call")
            | Some("mcp.call")
            | Some("workspace.call")
            | Some("cancel")
            | Some("approval.request")
            | Some("terminal.open")
            | Some("terminal.input")
            | Some("terminal.resize")
            | Some("terminal.close")
            | Some("cloud.hook.run")
    )
}

/// Whether a frame answers one call, by its id. Its order among the others
/// means nothing, while that of catalogs and of the states of a script does.
fn is_answer(frame: &Value) -> bool {
    matches!(
        frame["type"].as_str(),
        Some("tool.result" | "mcp.result" | "workspace.result")
    )
}

/// The tools that start something, and so wait for a script of the project
/// that is making the checkout ready. Every other tool tells the truth about
/// a checkout in any state, and goes straight through.
fn waits_for_scripts(tool: ToolName) -> bool {
    matches!(tool, ToolName::RunCommand | ToolName::StartCommand)
}

/// Holds a call while a script of the project runs, for as long as the gate
/// allows. Called from the task of the call, once the call is in flight, so
/// a cancel still reaches it and the machine is still held awake for it.
async fn wait_at_gate(
    gate: Option<&Gate>,
    expires_at: Option<u64>,
    cancel: &CancellationToken,
    json_output: bool,
) {
    let Some(gate) = gate.filter(|gate| gate.is_closed()) else {
        return;
    };
    let started = Instant::now();
    let opened = tokio::select! {
        opened = gate.wait(gate::bound(expires_at, now_ms())) => opened,
        _ = cancel.cancelled() => return,
    };
    emit_event(
        json_output,
        "gate",
        json!({ "opened": opened, "waitedMs": started.elapsed().as_millis() as u64 }),
    );
}

/// Ctrl-C or a closed terminal on a laptop; the service runtime's SIGTERM on
/// a machine.
fn spawn_signal_watchers(stop: CancellationToken) {
    let interrupt = stop.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        interrupt.cancel();
    });
    #[cfg(unix)]
    {
        use tokio::signal::unix::SignalKind;
        stop_on(SignalKind::terminate(), stop.clone());
        // Under `nohup` a closed terminal is not a reason to stop.
        if !ignores_hangup() {
            stop_on(SignalKind::hangup(), stop);
        }
    }
}

#[cfg(unix)]
fn stop_on(kind: tokio::signal::unix::SignalKind, stop: CancellationToken) {
    tokio::spawn(async move {
        if let Ok(mut signal) = tokio::signal::unix::signal(kind) {
            signal.recv().await;
            stop.cancel();
        }
    });
}

#[cfg(unix)]
fn ignores_hangup() -> bool {
    let mut action = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: with no new action the call only writes the current one, to
    // memory of that type.
    unsafe {
        libc::sigaction(libc::SIGHUP, std::ptr::null(), action.as_mut_ptr()) == 0
            && action.assume_init().sa_sigaction == libc::SIG_IGN
    }
}

/// Waits out a reconnect delay, unless a stop or a wake request cuts it short.
///
/// A cloud machine goes on looking at the clock while it waits. Without
/// that, the first look of the next connection would find the whole wait
/// since the last one and take it for a pause, and a machine that had only
/// been unable to reach the gateway would run its resume script. A pause
/// that does happen during the wait is seen here, and ends the wait.
async fn wait_before_reconnect(
    delay: Duration,
    stop: &CancellationToken,
    mode: &ConnectMode,
    json_output: bool,
) -> bool {
    let wait = tokio::time::sleep(delay);
    tokio::pin!(wait);
    let mut clock = tokio::time::interval(Duration::from_secs(1));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = &mut wait => return true,
            _ = stop.cancelled() => return false,
            _ = async {
                match mode.cloud() {
                    Some(runtime) => runtime.reconnect_requested().await,
                    None => std::future::pending::<()>().await,
                }
            } => return true,
            _ = clock.tick(), if !mode.is_local() => {
                if let Some(gap_ms) = mode.cloud().and_then(|runtime| runtime.observe_resume()) {
                    emit_event(json_output, "resume", json!({ "gapMs": gap_ms, "source": "clock" }));
                    return true;
                }
            }
        }
    }
}

pub async fn connect_forever(
    config: &ConfigStore,
    api: &ApiClient,
    auth: Arc<AuthManager>,
    device_id: String,
    projects: Vec<ProjectEntry>,
    json_output: bool,
    mode: ConnectMode,
) -> Result<()> {
    let _awake = if mode.is_local() {
        acquire_keep_awake(json_output)
    } else {
        None
    };
    let limits = mode.cloud().and_then(|runtime| runtime.limits.clone());
    let engine = Arc::new(ToolEngine::with_limits(limits.clone())?);
    let workspace = Arc::new(WorkspaceEngine::with_limits(limits));
    let mcp = Arc::new(McpManager::load(config.path(), &projects));
    for warning in mcp.warnings() {
        mcp_notice(json_output, warning);
    }
    // Started now rather than on the first `hello.ack`, so upstream servers
    // boot while the relay connects. Nothing waits for it.
    if !mcp.is_empty() {
        let mcp = mcp.clone();
        tokio::spawn(async move {
            for message in mcp.discover().await {
                mcp_notice(json_output, &message);
            }
        });
    }
    let lifecycle = Lifecycle::default();
    let config_path = config.path().to_path_buf();
    let chatgpt = ChatgptService::new(&config_path, mode.is_local())?;
    let gateway = config.gateway_url();
    let mut delay = Duration::from_secs(1);
    let mut rejected_delay = Duration::from_millis(REJECTED_BACKOFF_MIN_MS);
    let stop = CancellationToken::new();
    spawn_signal_watchers(stop.clone());

    // Created once, above the connection loop, so a terminal or a call that
    // spans a reconnect keeps its channel and its handle.
    let (terminal_tx, mut terminal_rx) = mpsc::channel::<Value>(256);
    let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
    let acked = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    if mode.is_local() {
        tokio::spawn(tend_guard(engine.clone(), json_output));
    }
    if let Some(runtime) = mode.cloud() {
        runtime.spawn_http_server();
        runtime.spawn_keepalive(engine.clone(), workspace.clone(), in_flight.clone());
        runtime.spawn_hook_requests();
    }

    let minute = mode.is_local().then(|| {
        Arc::new(Minute::new(
            engine.clone(),
            auth.clone(),
            config_path.clone(),
            json_output,
        ))
    });
    let _watching = minute.as_ref().map(Minute::watch);

    loop {
        if stop.is_cancelled() {
            break;
        }
        if let Some(runtime) = mode.cloud() {
            runtime.mark_connecting();
        }
        // What was signed in with is no longer what is saved here, so the
        // token in memory is not used to come back.
        if let Some(minute) = &minute {
            let same = tokio::select! {
                same = auth.is_same_sign_in() => same,
                _ = stop.cancelled() => break,
            };
            if same == Some(false) {
                minute.end().await;
                auth.forget_access_token().await;
            }
        }
        let outcome = connect_once(
            &gateway,
            &device_id,
            &projects,
            config_path.clone(),
            chatgpt.clone(),
            auth.clone(),
            api.clone(),
            engine.clone(),
            workspace.clone(),
            mcp.clone(),
            lifecycle.clone(),
            stop.clone(),
            json_output,
            &mode,
            in_flight.clone(),
            terminal_tx.clone(),
            &mut terminal_rx,
            acked.clone(),
            minute.as_deref(),
        )
        .await;
        if let Some(runtime) = mode.cloud() {
            runtime.mark_down();
        }
        // A session that was acknowledged proves the way in works; the next
        // failure starts the backoff over rather than continuing it.
        if acked.swap(false, Ordering::SeqCst) {
            delay = Duration::from_secs(1);
            rejected_delay = Duration::from_millis(REJECTED_BACKOFF_MIN_MS);
        }
        // Background processes go on through a blip, on a person's own machine
        // for a minute at most. Terminals do not: the gateway forgets every
        // terminal when the executor reconnects, and a shell nobody can reach
        // would count as work and hold a cloud machine awake for good.
        workspace.kill_all().await;
        if let Some(minute) = &minute {
            // Before what is left is looked at, so that no call starts anything
            // after that.
            cancel_all(&in_flight).await;
            match &outcome {
                Ok(ConnectOutcome::Disconnected | ConnectOutcome::Resumed) => minute.cut().await,
                Err(error) if !error.is::<NotSignedIn>() => minute.cut().await,
                // Asked to stop, or refused.
                _ => minute.end().await,
            }
        }
        match outcome {
            Ok(ConnectOutcome::Stopped) => break,
            Ok(ConnectOutcome::Rejected(reason)) if mode.is_local() => {
                lifecycle.settle(&in_flight).await;
                engine.settle().await;
                return Err(anyhow!(reason));
            }
            Ok(ConnectOutcome::Rejected(reason)) => {
                // A machine has nobody to read an exit, and the runtime would
                // only start it again at once. Wait, then ask again: the
                // refusal may be a revocation that gets undone, or a device
                // row that is not there yet.
                emit_event(
                    json_output,
                    "rejected",
                    json!({ "reason": reason, "retryInSecs": rejected_delay.as_secs() }),
                );
                if !json_output {
                    err!("{reason} Retrying in {}s.", rejected_delay.as_secs());
                }
                if !wait_before_reconnect(rejected_delay, &stop, &mode, json_output).await {
                    break;
                }
                rejected_delay =
                    (rejected_delay * 2).min(Duration::from_millis(REJECTED_BACKOFF_MAX_MS));
            }
            Ok(ConnectOutcome::Resumed) => {
                emit_event(
                    json_output,
                    "close",
                    json!({ "reason": "Resumed. Reconnecting now." }),
                );
            }
            Ok(ConnectOutcome::Disconnected) => {
                delay = Duration::from_secs(1);
                emit_event(
                    json_output,
                    "close",
                    json!({ "reason": format!("Disconnected. Reconnecting in {}s.", delay.as_secs()) }),
                );
                if !wait_before_reconnect(delay, &stop, &mode, json_output).await {
                    break;
                }
            }
            Err(error) => {
                emit_event(
                    json_output,
                    "close",
                    json!({ "reason": format!("{error}. Reconnecting in {}s.", delay.as_secs()) }),
                );
                if !wait_before_reconnect(delay, &stop, &mode, json_output).await {
                    break;
                }
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        }
    }
    engine.kill_all().await;
    workspace.kill_all().await;
    mcp.shutdown().await;
    lifecycle.settle(&in_flight).await;
    engine.settle().await;
    if let Some(runtime) = mode.cloud() {
        runtime.hooks.stop().await;
    }
    if !json_output {
        out!("Disconnected.");
    }
    Ok(())
}

/// Keeps the list of the guard true for commands that ended by themselves and
/// left something running, and says when there is no guard any more.
#[cfg(unix)]
async fn tend_guard(engine: Arc<ToolEngine>, json_output: bool) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        // Looks at each one, and so notices the ones that ended.
        engine.running_processes().await;
        if !crate::guard::tend() {
            mcp_notice(
                json_output,
                "The process that stops commands if connect is killed has ended. Until connect is started again, they would go on.",
            );
        }
    }
}

fn mcp_notice(json_output: bool, message: &str) {
    emit_event(json_output, "notice", json!({ "message": message }));
    if !json_output {
        err!("warning: {message}");
    }
}

/// Publishes every project's MCP catalog on this connection.
///
/// Run on each `hello.ack`, because the relay forgets catalogs whenever a new
/// executor session says hello. Discovery first retries servers that failed,
/// then the catalogs go out through the same queue as every other frame. The
/// connection loop never waits for it.
fn publish_mcp_catalogs(
    mcp: Arc<McpManager>,
    outgoing: mpsc::UnboundedSender<Value>,
    json_output: bool,
) {
    if mcp.is_empty() {
        return;
    }
    tokio::spawn(publish_catalogs(
        mcp,
        outgoing,
        json_output,
        None,
        Some(LATE),
    ));
}

/// How long servers may take before the tools of the others are told without
/// them. Servers that all answer sooner are published once, together.
const LATE: Duration = Duration::from_secs(1);

/// Discovers what is not discovered yet and sends the catalogs: every
/// project's, or only those of the projects named.
///
/// While servers are later than `late`, what is known goes out before that,
/// and again after two, four and more times as long if it changed. The
/// catalogs at the end are the ones that count, as if there had been no others.
async fn publish_catalogs(
    mcp: Arc<McpManager>,
    outgoing: mpsc::UnboundedSender<Value>,
    json_output: bool,
    only: Option<Vec<String>>,
    late: Option<Duration>,
) {
    let named = |project_id: &String| only.as_ref().is_none_or(|ids| ids.contains(project_id));
    let mut early = HashMap::new();
    let mut wait = late;
    let discovery = mcp.discover();
    tokio::pin!(discovery);
    let messages = loop {
        let too_late = async {
            match wait {
                Some(wait) => tokio::time::sleep(wait).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            messages = &mut discovery => break messages,
            () = too_late => {}
        }
        wait = wait.map(|wait| wait * 2);
        for (project_id, tools) in mcp.known_catalogs() {
            let frame = catalog_frame(&project_id, json!(tools));
            if named(&project_id) && early.get(&project_id) != Some(&frame) {
                let _ = outgoing.send(frame.clone());
                early.insert(project_id, frame);
            }
        }
    };
    for message in messages {
        mcp_notice(json_output, &message);
    }
    let (catalogs, warnings) = mcp.catalogs();
    for warning in warnings {
        mcp_notice(json_output, &warning);
    }
    for (project_id, tools) in catalogs {
        let frame = catalog_frame(&project_id, json!(tools));
        if !named(&project_id) || early.get(&project_id) == Some(&frame) {
            continue;
        }
        if outgoing.send(frame).is_err() {
            return;
        }
    }
}

fn catalog_frame(project_id: &str, tools: Value) -> Value {
    json!({ "type": "mcp.catalog", "projectId": project_id, "tools": tools })
}

/// Follows the projects of the config while the connection is up.
///
/// A project appears when the gateway asks this machine to clone it, and
/// when somebody runs `exeora project add` in another terminal; it goes when
/// it is removed. Either way the relay has to hear about its proxied tools
/// now, not at the next reconnect, which on a healthy connection is days
/// away. The catalog of a project that came is discovered and published the
/// way every catalog is at `hello.ack`. For one that went, an empty catalog
/// replaces what the relay holds, so nothing is offered that nobody serves.
///
/// A config that cannot be read changes nothing: not having been able to
/// look is not the same as having seen the projects gone.
async fn reconcile_projects(
    config_path: &Path,
    mcp: &Arc<McpManager>,
    outgoing: &mpsc::UnboundedSender<Value>,
    json_output: bool,
) -> Option<tokio::task::JoinHandle<()>> {
    let config = ConfigStore::load_from(config_path.to_path_buf()).ok()?;
    let changes = mcp.reconcile(&config.data().projects).await;
    if changes.is_empty() {
        return None;
    }
    for warning in &changes.warnings {
        mcp_notice(json_output, warning);
    }
    for project_id in &changes.removed {
        // One that only moved is published again below, with what its new
        // directory offers.
        if !changes.added.contains(project_id) {
            let _ = outgoing.send(catalog_frame(project_id, json!([])));
        }
    }
    // A project with no server has no catalog, as at connect time. One that
    // moved is the exception: what was published from its old directory has
    // to be replaced even when the new one offers nothing.
    let publish: Vec<String> = changes
        .added
        .iter()
        .filter(|id| mcp.serves(id) || changes.removed.contains(id))
        .cloned()
        .collect();
    if publish.is_empty() {
        return None;
    }
    // What the relay has of a project that moved is replaced once, when it is
    // known what its new directory offers.
    let late = changes.removed.is_empty().then_some(LATE);
    Some(tokio::spawn(publish_catalogs(
        mcp.clone(),
        outgoing.clone(),
        json_output,
        Some(publish),
        late,
    )))
}

fn acquire_keep_awake(json_output: bool) -> Option<keepawake::KeepAwake> {
    match keepawake::Builder::default()
        .idle(true)
        .display(true)
        .reason("Exeora is serving remote tool calls")
        .app_name("Exeora")
        .app_reverse_domain("dev.exeora.cli")
        .create()
    {
        Ok(awake) => {
            emit_event(json_output, "awake", awake_event(true, None));
            if !json_output {
                out!("✓ Keeping the system and display awake while connect runs.");
            }
            Some(awake)
        }
        Err(error) => {
            let reason = error.to_string();
            emit_event(json_output, "awake", awake_event(false, Some(&reason)));
            if !json_output {
                err!(
                    "warning: Could not keep the system and display awake: {reason}. Continuing to connect."
                );
            }
            None
        }
    }
}

fn awake_event(active: bool, reason: Option<&str>) -> Value {
    let mut fields = json!({
        "active": active,
        "system": active,
        "display": active,
    });
    if let (Some(fields), Some(reason)) = (fields.as_object_mut(), reason) {
        fields.insert("reason".to_owned(), json!(reason));
    }
    fields
}

enum ConnectOutcome {
    Stopped,
    Rejected(String),
    Disconnected,
    /// The machine was paused and is back; the socket is not to be trusted.
    Resumed,
}

fn handshake_rejection(status: u16, body: Option<&[u8]>) -> String {
    let detail = body
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|value| {
                    let error = value.get("error")?.as_str()?;
                    let scopes = value
                        .get("requiredScopes")
                        .and_then(Value::as_array)
                        .map(|entries| {
                            entries
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                        .filter(|scopes| !scopes.is_empty());
                    Some(scopes.map_or_else(
                        || error.to_owned(),
                        |scopes| format!("{error}; required scopes: {scopes}"),
                    ))
                })
                .unwrap_or_else(|| text.chars().take(200).collect())
        })
        .unwrap_or_else(|| "the gateway refused this machine".to_owned());

    format!("Relay rejected the connection ({status}): {detail}")
}

#[allow(clippy::too_many_arguments)]
async fn connect_once(
    gateway: &str,
    device_id: &str,
    projects: &[ProjectEntry],
    config_path: PathBuf,
    chatgpt: Arc<ChatgptService>,
    auth: Arc<AuthManager>,
    api: crate::api::ApiClient,
    engine: Arc<ToolEngine>,
    workspace: Arc<WorkspaceEngine>,
    mcp: Arc<McpManager>,
    lifecycle: Lifecycle,
    stop: CancellationToken,
    json_output: bool,
    mode: &ConnectMode,
    in_flight: InFlight,
    terminal_tx: mpsc::Sender<Value>,
    terminal_rx: &mut mpsc::Receiver<Value>,
    acked: Arc<AtomicBool>,
    minute: Option<&Minute>,
) -> Result<ConnectOutcome> {
    let gateway_url = validate_gateway_url(gateway, mode.cloud().is_some())?;
    // It can take as long as the gateway lets it.
    let token = tokio::select! {
        token = auth.access_token() => token?,
        _ = stop.cancelled() => return Ok(ConnectOutcome::Stopped),
    };
    let mut url = gateway_url.join(&format!("/api/relay/{device_id}"))?;
    url.set_scheme(if url.scheme() == "https" { "wss" } else { "ws" })
        .map_err(|_| anyhow!("invalid relay URL"))?;
    let mut request = url.as_str().into_client_request()?;
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {token}"))?,
    );
    // A cloud machine looks at the clock while it dials too, for the reason
    // given at `wait_before_reconnect`. A pause in the middle of dialling
    // leaves an attempt that belongs to before the pause; it is made again.
    let dialled = {
        let dialling = relay::dial(request, relay_websocket_config());
        tokio::pin!(dialling);
        let mut clock = tokio::time::interval(Duration::from_secs(1));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                dialled = &mut dialling => break dialled,
                _ = stop.cancelled() => return Ok(ConnectOutcome::Stopped),
                _ = clock.tick(), if !mode.is_local() => {
                    if let Some(gap_ms) = mode.cloud().and_then(|runtime| runtime.observe_resume()) {
                        emit_event(json_output, "resume", json!({ "gapMs": gap_ms, "source": "clock" }));
                        return Ok(ConnectOutcome::Resumed);
                    }
                }
            }
        }
    };
    let mut relay = match dialled {
        Ok(connection) => connection,
        Err(WebSocketError::Http(response))
            if matches!(response.status().as_u16(), 401 | 403 | 404) =>
        {
            return Ok(ConnectOutcome::Rejected(handshake_rejection(
                response.status().as_u16(),
                response.body().as_deref(),
            )));
        }
        Err(error) => return Err(error).context("Could not connect to the Exeora relay"),
    };
    let can_prompt = mode.is_local()
        && !json_output
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stdout());
    let features = announced_features(mode.is_local());
    let projects = announced_projects(&config_path, projects);
    relay.send_control("hello", serde_json::to_string(&json!({
        "type": "hello", "protocolVersion": PROTOCOL_VERSION, "deviceId": device_id,
        "cliVersion": CLI_VERSION, "platform": crate::cli::platform(),
        "projects": projects.iter().map(|project| json!({ "id": project.id, "slug": project.slug })).collect::<Vec<_>>(),
        "capabilities": {
            "prompt": can_prompt,
            "tools": ToolName::ALL.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "features": features,
            "workspaceRouting": true,
        },
    }))?);
    emit_event(json_output, "open", json!({}));
    if !json_output {
        out!("✓ Connected. Waiting for tool calls.");
    }

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let mut tick = tokio::time::interval(Duration::from_millis(HEARTBEAT_INTERVAL_MS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut heartbeat_auto = false;
    let mut greeted = false;
    let mut last_presence = now_ms();
    // A pause is noticed by the clock, once a second, in both modes; on a
    // laptop that is a lid closed, which deserves the same fresh session.
    let mut local_resume = crate::cloud::clock::ResumeDetector::new();
    let mut resume_tick = tokio::time::interval(Duration::from_secs(1));
    resume_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut roots_tick = tokio::time::interval(Duration::from_secs(1));
    roots_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut known_roots = served_roots(&config_path);
    let gate = mode.cloud().map(|runtime| runtime.hooks.gate());
    let held_terminals: HeldTerminals = Arc::new(StdMutex::new(HashMap::new()));
    // Ends with this connection, however it ends: a terminal that was still
    // waiting at the gate is one the gateway has forgotten by then.
    let connection = CancellationToken::new();
    let _ended = connection.clone().drop_guard();

    loop {
        tokio::select! {
            _ = stop.cancelled() => {
                relay.close().await;
                cancel_all(&in_flight).await;
                engine.kill_all().await;
                workspace.kill_all().await;
                return Ok(ConnectOutcome::Stopped);
            }
            _ = tick.tick() => {
                let now = now_ms();
                if heartbeat_auto && relay.is_silent() {
                    relay.close().await;
                    break;
                }
                let frame = if heartbeat_auto { HEARTBEAT_REQUEST.to_owned() } else { json!({ "type": "heartbeat", "at": now }).to_string() };
                relay.send_control("heartbeat", frame);
                if heartbeat_auto && now.saturating_sub(last_presence) >= PRESENCE_SIGNAL_INTERVAL_MS {
                    relay.send_control("presence", json!({ "type": "presence", "at": now }).to_string());
                    last_presence = now;
                }
            }
            Some(outgoing) = out_rx.recv(), if relay.has_room() => {
                if is_answer(&outgoing) {
                    relay.send_result(outgoing.to_string());
                } else {
                    relay.send_in_order(outgoing.to_string());
                }
            }
            Some(outgoing) = terminal_rx.recv(), if relay.has_terminal_room() => {
                relay.send_terminal(outgoing.to_string());
            }
            _ = resume_tick.tick() => {
                let gap = match mode.cloud() {
                    Some(runtime) => runtime.observe_resume(),
                    None => local_resume.check(),
                };
                if let Some(gap_ms) = gap {
                    emit_event(json_output, "resume", json!({ "gapMs": gap_ms, "source": "clock" }));
                    relay.close().await;
                    cancel_all(&in_flight).await;
                    return Ok(ConnectOutcome::Resumed);
                }
                // The heartbeat looks after a connection at rest. A relay
                // that never answered the hello, and one that takes nothing
                // while a frame waits, are looked at here.
                if (!greeted || relay.is_writing()) && relay.is_silent() {
                    relay.close().await;
                    break;
                }
            }
            _ = async {
                match mode.cloud() {
                    Some(runtime) => runtime.reconnect_requested().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                emit_event(json_output, "resume", json!({ "source": "wake" }));
                relay.close().await;
                cancel_all(&in_flight).await;
                return Ok(ConnectOutcome::Resumed);
            }
            event = relay.next() => {
                let incoming = match event? {
                    Event::Sent => continue,
                    Event::Received(incoming) => incoming,
                    Event::Ended => break,
                };
                match incoming {
                    Message::Text(text) => {
                        let Ok(message) = serde_json::from_str::<Value>(&text) else { continue; };
                        let kind = message.get("type").and_then(Value::as_str);
                        if let Some(runtime) = mode.cloud() && is_work_frame(kind) {
                            runtime.keepalive.touch();
                        }
                        match kind {
                            Some("heartbeat.ack") => {
                                relay.heard();
                                match mode.cloud() {
                                    Some(runtime) => runtime.mark_heard(),
                                    None => local_resume.mark(),
                                }
                            }
                            Some("hello.ack") => {
                                if let Some(minute) = minute {
                                    minute.connected().await;
                                }
                                heartbeat_auto = message.get("heartbeatMode").and_then(Value::as_str) == Some("auto");
                                greeted = true;
                                relay.heard();
                                acked.store(true, Ordering::SeqCst);
                                match mode.cloud() {
                                    Some(runtime) => {
                                        runtime.mark_heard();
                                        // Before the link reads as connected: that is
                                        // what lets the gateway send work, and the gate
                                        // has to be closed by the time it does.
                                        runtime.hooks.hello(message.get("cloudHooks").filter(|hooks| !hooks.is_null()), out_tx.clone());
                                        runtime.mark_connected();
                                    }
                                    None => local_resume.mark(),
                                }
                                publish_mcp_catalogs(mcp.clone(), out_tx.clone(), json_output);
                                if let Some(latest) = message.get("latestCliVersion").and_then(Value::as_str)
                                    && is_outdated(CLI_VERSION, latest) {
                                        let notice = format!("A newer Exeora CLI is available ({CLI_VERSION} → {latest}). Run `exeora upgrade`.");
                                        emit_event(json_output, "notice", json!({ "message": notice }));
                                        if !json_output { out!("{notice}"); }
                                }
                            }
                            Some("cancel") => {
                                if let Some(id) = message.get("requestId").and_then(Value::as_str)
                                    && let Some(call) = in_flight.lock().await.get(id) {
                                    call.cancel.cancel();
                                }
                            }
                            Some("approval.request") => {
                                let tx = out_tx.clone();
                                tokio::spawn(handle_approval(message, tx, can_prompt, json_output));
                            }
                            Some("approval.resolved") => {}
                            Some("shutdown") => {
                                let reason = message.get("reason").and_then(Value::as_str).unwrap_or("The gateway closed the connection.");
                                cancel_all(&in_flight).await;
                                if mode.is_local() {
                                    engine.kill_all().await;
                                    workspace.kill_all().await;
                                }
                                return Ok(ConnectOutcome::Rejected(reason.to_owned()));
                            }
                            Some("cloud.hook.run") => {
                                if let Some(runtime) = mode.cloud() {
                                    runtime.hooks.run_requested(&message, out_tx.clone());
                                }
                            }
                            Some("tool.call") => {
                                spawn_tool_call(message, config_path.clone(), api.clone(), engine.clone(), workspace.clone(), mcp.clone(), lifecycle.clone(), in_flight.clone(), out_tx.clone(), json_output, !mode.is_local(), gate.clone()).await;
                            }
                            Some("mcp.call") => {
                                spawn_mcp_call(message, config_path.clone(), mcp.clone(), in_flight.clone(), out_tx.clone(), json_output, gate.clone()).await;
                            }
                            Some("workspace.call") => {
                                spawn_workspace_call(message, config_path.clone(), chatgpt.clone(), api.clone(), workspace.clone(), lifecycle.clone(), in_flight.clone(), out_tx.clone(), json_output, !mode.is_local()).await;
                            }
                            Some("terminal.open") | Some("terminal.input") | Some("terminal.resize") | Some("terminal.shown") | Some("terminal.close") => {
                                route_terminal_message(message, config_path.clone(), workspace.clone(), terminal_tx.clone(), gate.clone(), held_terminals.clone(), connection.clone()).await;
                            }
                            _ => {}
                        }
                    }
                    Message::Close(frame) => {
                        if let Some(frame) = frame
                            && frame.code == tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy {
                                return Ok(ConnectOutcome::Rejected(frame.reason.to_string()));
                        }
                        break;
                    }
                    _ => {}
                }
            }
            // A cloud machine's roots are written once by the bootstrap and
            // never removed, so there is nothing to reconcile there.
            _ = roots_tick.tick(), if mode.is_local() => {
                reconcile_roots(&config_path, &engine, &workspace, &mcp, &in_flight, &mut known_roots).await;
                // Not waited for: discovery starts servers, and the loop has
                // a socket to keep alive.
                let _ = reconcile_projects(&config_path, &mcp, &out_tx, json_output).await;
            }
        }
    }
    cancel_all(&in_flight).await;
    Ok(ConnectOutcome::Disconnected)
}

/// The machine token or personal bearer token is sent during both HTTP
/// discovery and the websocket handshake. Production/cloud connections must
/// therefore use TLS; plain HTTP remains available only for a loopback local
/// gateway used during development.
fn validate_gateway_url(gateway: &str, cloud: bool) -> Result<Url> {
    let url = Url::parse(gateway).context("The gateway URL is invalid")?;
    let host = url.host_str().unwrap_or_default();
    let host_for_ip = host.trim_matches(['[', ']']);
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host_for_ip
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    if url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.query().is_none()
        && (url.scheme() == "https" || (url.scheme() == "http" && loopback))
    {
        return Ok(url);
    }
    if cloud {
        Err(anyhow!(
            "Cloud relay connections require an HTTPS gateway URL."
        ))
    } else {
        Err(anyhow!(
            "The local gateway URL must use HTTPS, or HTTP on loopback."
        ))
    }
}

#[allow(clippy::too_many_arguments)]
async fn spawn_tool_call(
    message: Value,
    config_path: PathBuf,
    api: ApiClient,
    engine: Arc<ToolEngine>,
    workspace: Arc<WorkspaceEngine>,
    mcp: Arc<McpManager>,
    lifecycle: Lifecycle,
    in_flight: InFlight,
    outgoing: mpsc::UnboundedSender<Value>,
    json_output: bool,
    cloud: bool,
    gate: Option<Gate>,
) {
    let Some(request_id) = message
        .get("requestId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let Some(project_id) = message.get("projectId").and_then(Value::as_str) else {
        return;
    };
    let started = now_ms();
    let send_error = |code: ErrorCode, text: &str| {
        let _ = outgoing.send(result_frame(
            &request_id,
            started,
            Err(ExeoraError::new(code, text)),
        ));
    };
    if message
        .get("expiresAt")
        .and_then(Value::as_u64)
        .is_some_and(|expires| now_ms() > expires)
    {
        send_error(
            ErrorCode::ToolTimeout,
            "The request expired before it was received.",
        );
        return;
    }
    let target = match resolve_target(
        &config_path,
        project_id,
        message.get("workspaceId").and_then(Value::as_str),
        message.get("workspaceSlug").and_then(Value::as_str),
    ) {
        Ok(target) => target,
        Err(error) => {
            send_error(error.code, &error.message);
            return;
        }
    };
    let ResolvedTarget {
        project,
        root,
        workspace_id,
        workspace_slug,
    } = target;
    let Some(tool_name) = message
        .get("tool")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        send_error(ErrorCode::UnknownTool, "Unsupported tool.");
        return;
    };
    let Ok(tool) = tool_name.parse::<ToolName>() else {
        send_error(ErrorCode::UnknownTool, "Unsupported tool.");
        return;
    };
    let arguments = message
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let remote = message
        .get("policy")
        .cloned()
        .and_then(|value| serde_json::from_value::<CommandPolicy>(value).ok());
    let (policy, problem) = effective_policy(&root, remote);
    if let Some(problem) = problem {
        emit_event(json_output, "error", json!({ "message": problem }));
    }
    let verdict = policy_allows(&policy, tool, &arguments);
    if !verdict.allowed {
        send_error(
            ErrorCode::Forbidden,
            verdict
                .reason
                .as_deref()
                .unwrap_or("This project does not allow that."),
        );
        return;
    }
    // A cloud project's workspaces are machines the gateway creates and
    // destroys, never checkouts this machine could make. What this machine
    // still owns is the checkout's own `exeora.toml`, applied above: the
    // gateway asks with the tool and acts on the answer, or not at all.
    if cloud && tool.is_workspace_tool() {
        // What a removal does here on a laptop, before the checkout goes:
        // stop everything running in it. The gateway asks what the checkout
        // holds only after this answer, and a command still writing would
        // make that answer stale before it was acted on.
        let leaving = matches!(tool, ToolName::DetachWorkspace | ToolName::RemoveWorkspace);
        if leaving {
            stop_root(&in_flight, &engine, &workspace, &mcp, &root).await;
        }
        // Not in the loop that every other terminal waits for.
        tokio::spawn(async move {
            if leaving {
                workspace.wait_for_shells(&root).await;
            }
            let _ = outgoing.send(result_frame(
                &request_id,
                started,
                Ok(json!({ "verdict": "allowed" })),
            ));
        });
        return;
    }

    if matches!(tool, ToolName::DetachWorkspace | ToolName::RemoveWorkspace) {
        stop_root(&in_flight, &engine, &workspace, &mcp, &root).await;
    }

    let cancel = CancellationToken::new();
    in_flight.lock().await.insert(
        request_id.clone(),
        ActiveCall {
            cancel: cancel.clone(),
            root: Some(root.clone()),
        },
    );
    emit_event(
        json_output,
        "call",
        json!({ "tool": tool_name, "project": project.slug, "workspace": workspace_slug, "client": describe_client(message.get("client")) }),
    );
    if !json_output {
        out!(
            "→ {tool_name} ({}/{})",
            project.slug,
            workspace_slug.as_deref().unwrap_or("main")
        );
    }
    let workspace_key = workspace_id.clone().unwrap_or_else(|| "main".to_owned());
    let owner_client_id = message
        .get("client")
        .and_then(Value::as_object)
        .and_then(|client| client.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let expires_at = message.get("expiresAt").and_then(Value::as_u64);
    tokio::spawn(async move {
        if waits_for_scripts(tool) {
            wait_at_gate(gate.as_ref(), expires_at, &cancel, json_output).await;
        }
        let result = if tool.is_workspace_tool() {
            execute_workspace_tool(
                &config_path,
                &api,
                &engine,
                &lifecycle,
                &project,
                &root,
                workspace_id.as_deref(),
                tool,
                arguments,
                expires_at,
                cancel,
                async {
                    stop_root(&in_flight, &engine, &workspace, &mcp, &root).await;
                    if matches!(tool, ToolName::RemoveWorkspace) {
                        workspace.wait_for_shells(&root).await;
                    }
                },
            )
            .await
        } else {
            engine
                .execute_scoped(
                    &root,
                    CallScope {
                        project: &project.id,
                        workspace: &workspace_key,
                        owner: owner_client_id.as_deref(),
                    },
                    tool,
                    arguments,
                    cancel,
                )
                .await
        };
        in_flight.lock().await.remove(&request_id);
        let elapsed = now_ms().saturating_sub(started);
        let frame = result_frame(&request_id, started, result);
        let ok = frame
            .pointer("/result/ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let _ = outgoing.send(frame);
        emit_event(
            json_output,
            "result",
            json!({ "tool": tool_name, "ok": ok, "durationMs": elapsed }),
        );
        if !json_output {
            out!("{} {tool_name} {elapsed}ms", if ok { "✓" } else { "✗" });
        }
    });
}

async fn spawn_mcp_call(
    message: Value,
    config_path: PathBuf,
    mcp: Arc<McpManager>,
    in_flight: InFlight,
    outgoing: mpsc::UnboundedSender<Value>,
    json_output: bool,
    gate: Option<Gate>,
) {
    let Some(request_id) = message
        .get("requestId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let started = now_ms();
    let send_error = |code: ErrorCode, text: &str| {
        let _ = outgoing.send(mcp_result_frame(
            &request_id,
            started,
            Err(ExeoraError::new(code, text)),
        ));
    };
    if message
        .get("expiresAt")
        .and_then(Value::as_u64)
        .is_some_and(|expires| now_ms() > expires)
    {
        send_error(
            ErrorCode::ToolTimeout,
            "The MCP request expired before it was received.",
        );
        return;
    }
    let Some(project_id) = message.get("projectId").and_then(Value::as_str) else {
        return;
    };
    let target = match resolve_target(
        &config_path,
        project_id,
        message.get("workspaceId").and_then(Value::as_str),
        message.get("workspaceSlug").and_then(Value::as_str),
    ) {
        Ok(target) => target,
        Err(error) => {
            send_error(error.code, &error.message);
            return;
        }
    };
    let Some(server) = message
        .get("server")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        send_error(ErrorCode::UnknownTool, "The MCP server was not specified.");
        return;
    };
    let Some(tool) = message
        .get("tool")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        send_error(ErrorCode::UnknownTool, "The MCP tool was not specified.");
        return;
    };
    let arguments = message
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let ResolvedTarget {
        project,
        root,
        workspace_slug,
        ..
    } = target;
    // The catalog this process published is the authority on what the tool
    // is, including whether it changes anything, not the frame that named it.
    let Some(descriptor) = mcp.tool(&project.id, &server, &tool) else {
        send_error(
            ErrorCode::UnknownTool,
            "That MCP tool is not exposed for this project.",
        );
        return;
    };
    let remote = message
        .get("policy")
        .cloned()
        .and_then(|value| serde_json::from_value::<CommandPolicy>(value).ok());
    let (policy, problem) = effective_policy(&root, remote);
    if let Some(problem) = problem {
        emit_event(json_output, "error", json!({ "message": problem }));
    }
    let read_only = descriptor
        .annotations
        .as_ref()
        .and_then(|hints| hints.read_only_hint);
    let verdict = mcp_policy_allows(&policy, read_only);
    if !verdict.allowed {
        send_error(
            ErrorCode::Forbidden,
            verdict
                .reason
                .as_deref()
                .unwrap_or("This project does not allow that."),
        );
        return;
    }
    let cancel = CancellationToken::new();
    in_flight.lock().await.insert(
        request_id.clone(),
        ActiveCall {
            cancel: cancel.clone(),
            root: Some(root.clone()),
        },
    );
    let exposed = descriptor.exposed_name;
    emit_event(
        json_output,
        "call",
        json!({ "tool": exposed, "project": project.slug, "workspace": workspace_slug, "client": describe_client(message.get("client")) }),
    );
    if !json_output {
        out!(
            "→ MCP {server}/{tool} ({}/{})",
            project.slug,
            workspace_slug.as_deref().unwrap_or("main")
        );
    }
    let expires_at = message.get("expiresAt").and_then(Value::as_u64);
    tokio::spawn(async move {
        // A proxied tool may start anything, so it waits like a command.
        wait_at_gate(gate.as_ref(), expires_at, &cancel, json_output).await;
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(ExeoraError::new(
                ErrorCode::Cancelled,
                "The MCP call was cancelled.",
            )),
            result = mcp.call(&project.id, &root, &server, &tool, arguments) => result.map_err(|error| {
                ExeoraError::new(
                    ErrorCode::ToolFailed,
                    format!("Upstream MCP call failed: {error:#}"),
                )
            }),
        };
        in_flight.lock().await.remove(&request_id);
        let elapsed = now_ms().saturating_sub(started);
        let frame = mcp_result_frame(&request_id, started, result);
        let ok = frame
            .pointer("/result/ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let _ = outgoing.send(frame);
        emit_event(
            json_output,
            "result",
            json!({ "tool": exposed, "ok": ok, "durationMs": elapsed }),
        );
        if !json_output {
            out!(
                "{} MCP {server}/{tool} {elapsed}ms",
                if ok { "✓" } else { "✗" }
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn execute_workspace_tool(
    config_path: &Path,
    api: &ApiClient,
    engine: &ToolEngine,
    lifecycle: &Lifecycle,
    project: &ProjectEntry,
    source_root: &Path,
    workspace_id: Option<&str>,
    tool: ToolName,
    arguments: Value,
    expires_at: Option<u64>,
    cancel: CancellationToken,
    stop_checkout: impl Future<Output = ()>,
) -> Result<Value, ExeoraError> {
    engine.validate(tool, &arguments)?;
    not_cancelled(&cancel)?;
    let _turn = lifecycle.turn_of(&cancel, expires_at).await?;
    let mut config = ConfigStore::load_from(config_path.to_path_buf()).map_err(|error| {
        ExeoraError::new(
            ErrorCode::InternalError,
            format!("Could not reload the local Exeora configuration: {error}"),
        )
    })?;
    let project = config.find_project(&project.id).cloned().ok_or_else(|| {
        ExeoraError::new(
            ErrorCode::UnknownProject,
            "This machine no longer serves that project.",
        )
    })?;
    let record = arguments.as_object().ok_or_else(|| {
        ExeoraError::new(
            ErrorCode::InvalidArguments,
            "Tool arguments must be an object.",
        )
    })?;

    match tool {
        ToolName::ListGitWorkspaces => {
            let workspaces = workspaces::apart(move || workspaces::discover(&config, &project))
                .await
                .map_err(workspace_error)?;
            Ok(json!({ "workspaces": workspaces }))
        }
        ToolName::CreateWorkspace => {
            let branch = string_argument(record, "branch")?;
            let from = optional_string_argument(record, "from")?;
            let reuse_existing_branch = record
                .get("reuseExistingBranch")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if from.is_some() && reuse_existing_branch {
                return Err(ExeoraError::new(
                    ErrorCode::InvalidArguments,
                    "from cannot be used with reuseExistingBranch.",
                ));
            }
            let input = CreateWorkspace {
                branch,
                from,
                reuse_existing_branch,
                name: optional_string_argument(record, "name")?,
                slug: optional_string_argument(record, "slug")?,
                path: None,
                source: Some(source_root.to_path_buf()),
            };
            let unrecorded = lifecycle.unrecorded.token();
            let known = config.clone();
            let entry = workspaces::apart(move || workspaces::create(&known, &project, input))
                .await
                .map_err(workspace_error)?;
            workspaces::record(&mut config, &entry).map_err(workspace_internal_error)?;
            drop(unrecorded);
            let outcome = workspaces::register(&mut config, api, entry)
                .await
                .map_err(workspace_internal_error)?;
            Ok(json!({
                "workspace": PublicWorkspace::from(&outcome.entry),
                "outcome": outcome.outcome,
            }))
        }
        ToolName::AttachWorkspace => {
            let path = optional_string_argument(record, "path")?;
            let branch = optional_string_argument(record, "branch")?;
            let path = path.map(PathBuf::from);
            match (&path, &branch) {
                (Some(path), None) if !path.is_absolute() => {
                    return Err(ExeoraError::new(
                        ErrorCode::InvalidArguments,
                        "path must be absolute.",
                    ));
                }
                (Some(_), None) | (None, Some(_)) => {}
                _ => {
                    return Err(ExeoraError::new(
                        ErrorCode::InvalidArguments,
                        "Pass exactly one of path or branch.",
                    ));
                }
            }
            let name = optional_string_argument(record, "name")?;
            let slug = optional_string_argument(record, "slug")?;
            let unrecorded = lifecycle.unrecorded.token();
            let known = config.clone();
            let entry = workspaces::apart(move || {
                let path = match path {
                    Some(path) => path,
                    None => {
                        workspaces::path_for_branch(&known, &project, &branch.unwrap_or_default())?
                    }
                };
                workspaces::attach(&known, &project, &path, name, slug)
            })
            .await
            .map_err(workspace_error)?;
            workspaces::record(&mut config, &entry).map_err(workspace_internal_error)?;
            drop(unrecorded);
            let outcome = workspaces::register(&mut config, api, entry)
                .await
                .map_err(workspace_internal_error)?;
            Ok(json!({
                "workspace": PublicWorkspace::from(&outcome.entry),
                "outcome": outcome.outcome,
            }))
        }
        ToolName::DetachWorkspace => {
            let entry = active_workspace(&config, &project.id, workspace_id)?;
            // Calls were still taken while this one waited for its turn. The
            // directory can also be served as a project of its own, whose
            // work goes on.
            let leaving = async {
                if !served_roots(config_path).contains(source_root) {
                    stop_checkout.await;
                }
            };
            let outcome = workspaces::detach(&mut config, api, entry, leaving)
                .await
                .map_err(workspace_internal_error)?;
            Ok(json!({
                "workspace": PublicWorkspace::from(&outcome.entry),
                "outcome": outcome.outcome,
            }))
        }
        ToolName::RemoveWorkspace => {
            let entry = active_workspace(&config, &project.id, workspace_id)?;
            let unrecorded = lifecycle.unrecorded.token();
            let removed = workspaces::remove_checkout(
                &mut config,
                &project,
                entry,
                record
                    .get("force")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                record
                    .get("deleteBranch")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                stop_checkout,
            )
            .await
            .map_err(workspace_error)?;
            drop(unrecorded);
            let outcome = workspaces::unregister(&mut config, api, &project, removed)
                .await
                .map_err(workspace_error)?;
            let mut value = json!({
                "workspace": PublicWorkspace::from(&outcome.entry),
                "outcome": outcome.outcome,
                "branchDeleted": outcome.branch_deleted,
            });
            if let Some(note) = outcome.note {
                value["note"] = json!(note);
            }
            Ok(value)
        }
        _ => Err(ExeoraError::new(
            ErrorCode::InternalError,
            "The workspace tool dispatcher received a different tool.",
        )),
    }
}

fn not_cancelled(cancel: &CancellationToken) -> Result<(), ExeoraError> {
    if cancel.is_cancelled() {
        return Err(ExeoraError::new(
            ErrorCode::Cancelled,
            "The call was cancelled before it started.",
        ));
    }
    Ok(())
}

fn active_workspace(
    config: &ConfigStore,
    project_id: &str,
    workspace_id: Option<&str>,
) -> Result<WorkspaceEntry, ExeoraError> {
    let workspace_id = workspace_id.ok_or_else(|| {
        ExeoraError::new(
            ErrorCode::InvalidArguments,
            "A connected workspace slug or id is required.",
        )
    })?;
    config
        .data()
        .workspaces
        .iter()
        .find(|entry| {
            entry.id == workspace_id
                && entry.project_id == project_id
                && entry.sync_state == WorkspaceSyncState::Active
        })
        .cloned()
        .ok_or_else(|| {
            ExeoraError::new(
                ErrorCode::WorkspaceUnavailable,
                "That workspace is no longer connected or available on this machine.",
            )
        })
}

fn string_argument(
    record: &serde_json::Map<String, Value>,
    name: &str,
) -> Result<String, ExeoraError> {
    optional_string_argument(record, name)?.ok_or_else(|| {
        ExeoraError::new(
            ErrorCode::InvalidArguments,
            format!("A {name} is required."),
        )
    })
}

fn optional_string_argument(
    record: &serde_json::Map<String, Value>,
    name: &str,
) -> Result<Option<String>, ExeoraError> {
    match record.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ExeoraError::new(
            ErrorCode::InvalidArguments,
            format!("{name} must be a string."),
        )),
    }
}

fn workspace_error(error: anyhow::Error) -> ExeoraError {
    let message = error.to_string();
    let code = if message.starts_with("git ") || message.starts_with("Could not") {
        ErrorCode::ToolFailed
    } else {
        ErrorCode::InvalidArguments
    };
    ExeoraError::new(code, message)
}

fn workspace_internal_error(error: anyhow::Error) -> ExeoraError {
    ExeoraError::new(ErrorCode::InternalError, error.to_string())
}

/// Ends everything that runs in a checkout.
async fn stop_root(
    in_flight: &InFlight,
    engine: &ToolEngine,
    workspace: &WorkspaceEngine,
    mcp: &McpManager,
    root: &Path,
) {
    cancel_root(in_flight, root).await;
    engine.kill_root(root).await;
    workspace.kill_root(root).await;
    mcp.kill_root(root).await;
}

async fn cancel_root(in_flight: &InFlight, root: &Path) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    for call in in_flight.lock().await.values() {
        if call.canonical_root().as_ref() == Some(&root) {
            call.cancel.cancel();
        }
    }
}

impl ActiveCall {
    fn canonical_root(&self) -> Option<PathBuf> {
        self.root
            .as_ref()
            .map(|root| std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()))
    }
}

/// The projects a hello names: the ones the config holds when the hello is
/// said, not the ones it held when `connect` started. A connection that is
/// made again after a project was cloned or removed says what is true now.
/// What `connect` started with stands in when the config cannot be read.
fn announced_projects(config_path: &Path, at_start: &[ProjectEntry]) -> Vec<ProjectEntry> {
    ConfigStore::load_from(config_path.to_path_buf())
        .map(|config| config.data().projects.clone())
        .unwrap_or_else(|_| at_start.to_vec())
}

/// What this CLI tells the gateway it can do beyond the tools. A machine of
/// Exeora Cloud does not clone projects: it holds the repository it was
/// created for, so only a person's own machine announces that.
fn announced_features(local: bool) -> Vec<&'static str> {
    let mut features = vec![
        SOURCE_CONTROL_V1_FEATURE,
        SOURCE_CONTROL_V2_FEATURE,
        WORKSPACE_V2_FEATURE,
        "terminal-v1",
        "mcp-proxy-v1",
    ];
    // Not on Windows, whose console may not take a key while its output waits.
    if cfg!(unix) {
        features.push(TERMINAL_FLOW_FEATURE);
    }
    if local {
        features.extend([PROJECT_CLONE_FEATURE, CHATGPT_V1_FEATURE]);
    } else {
        // The scripts of a project run in its instances and nowhere else.
        features.extend([CLOUD_FEATURE, CLOUD_HOOKS_FEATURE]);
    }
    features
}

async fn handle_approval(
    message: Value,
    outgoing: mpsc::UnboundedSender<Value>,
    can_prompt: bool,
    json_output: bool,
) {
    let Some(id) = message.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    if !can_prompt {
        let _ = outgoing.send(json!({ "type": "approval.answer", "id": id, "approved": false }));
        return;
    }
    let prompt = message
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or("Allow this tool call?")
        .to_owned();
    let approved = tokio::task::spawn_blocking(move || {
        cliclack::confirm(prompt)
            .initial_value(false)
            .interact()
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false);
    emit_event(
        json_output,
        "approval",
        json!({ "id": id, "approved": approved }),
    );
    let _ = outgoing.send(json!({ "type": "approval.answer", "id": id, "approved": approved }));
}

#[allow(clippy::too_many_arguments)]
async fn spawn_workspace_call(
    message: Value,
    config_path: PathBuf,
    chatgpt: Arc<ChatgptService>,
    api: crate::api::ApiClient,
    workspace: Arc<WorkspaceEngine>,
    lifecycle: Lifecycle,
    in_flight: InFlight,
    outgoing: mpsc::UnboundedSender<Value>,
    json_output: bool,
    cloud: bool,
) {
    let Some(request_id) = message
        .get("requestId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let started = now_ms();
    let send_error = |error: ExeoraError| {
        let _ = outgoing.send(workspace_result_frame(&request_id, started, Err(error)));
    };
    if message
        .get("expiresAt")
        .and_then(Value::as_u64)
        .is_some_and(|expires| started > expires)
    {
        send_error(ExeoraError::new(
            ErrorCode::ToolTimeout,
            "The workspace request expired before it was received.",
        ));
        return;
    }
    let action = message.get("action").cloned().unwrap_or_else(|| json!({}));
    if action
        .get("action")
        .and_then(Value::as_str)
        .is_some_and(|name| name.starts_with("chatgpt_"))
    {
        if cloud {
            send_error(ExeoraError::new(
                ErrorCode::Forbidden,
                "ChatGPT is unavailable on Exeora Cloud machines.",
            ));
            return;
        }
        spawn_chatgpt_call(request_id, action, started, chatgpt, in_flight, outgoing).await;
        return;
    }
    let Some(project_id) = message.get("projectId").and_then(Value::as_str) else {
        return;
    };
    // Answered before the project is looked up: preparing a project is how a
    // machine comes to have one the config does not know yet.
    if action.get("action").and_then(Value::as_str) == Some("project_prepare") {
        if cloud {
            send_error(ExeoraError::new(
                ErrorCode::Forbidden,
                CLOUD_PREPARE_MESSAGE,
            ));
            return;
        }
        let repository = match action
            .get("repository")
            .ok_or_else(|| {
                ExeoraError::new(ErrorCode::InvalidArguments, "A repository is required.")
            })
            .and_then(Repository::from_value)
        {
            Ok(repository) => repository,
            Err(error) => {
                send_error(error);
                return;
            }
        };
        spawn_project_prepare(
            request_id,
            project_id.to_owned(),
            repository,
            started,
            config_path,
            api,
            lifecycle,
            in_flight,
            outgoing,
            json_output,
        )
        .await;
        return;
    }
    let target = match resolve_target(
        &config_path,
        project_id,
        message.get("workspaceId").and_then(Value::as_str),
        message.get("workspaceSlug").and_then(Value::as_str),
    ) {
        Ok(target) => target,
        Err(error) => {
            send_error(error);
            return;
        }
    };
    if cloud && action.get("action").and_then(Value::as_str) == Some("workspace_create") {
        send_error(ExeoraError::new(
            ErrorCode::Forbidden,
            CLOUD_WORKSPACE_MESSAGE,
        ));
        return;
    }
    let cancel = CancellationToken::new();
    in_flight.lock().await.insert(
        request_id.clone(),
        ActiveCall {
            cancel: cancel.clone(),
            root: Some(target.root.clone()),
        },
    );
    let create_workspace = action.get("action").and_then(Value::as_str) == Some("workspace_create");
    let expires_at = message.get("expiresAt").and_then(Value::as_u64);
    tokio::spawn(async move {
        let result = if create_workspace {
            create_and_connect_workspace(
                &lifecycle,
                &config_path,
                &api,
                &target.project.id,
                &target.root,
                action,
                workspace.as_ref(),
                expires_at,
                cancel,
            )
            .await
        } else {
            workspace
                .execute_before(expires_at, &target.root, action, cancel)
                .await
        };
        in_flight.lock().await.remove(&request_id);
        let _ = outgoing.send(workspace_result_frame(&request_id, started, result));
    });
}

/// Handles ChatGPT actions before project lookup. These calls are scoped to
/// the local machine, and their action/value payloads are deliberately never
/// logged: the service owns the token boundary and returns protocol DTOs.
async fn spawn_chatgpt_call(
    request_id: String,
    action: Value,
    started: u64,
    chatgpt: Arc<ChatgptService>,
    in_flight: InFlight,
    outgoing: mpsc::UnboundedSender<Value>,
) {
    let cancel = CancellationToken::new();
    in_flight.lock().await.insert(
        request_id.clone(),
        ActiveCall {
            cancel: cancel.clone(),
            root: None,
        },
    );
    tokio::spawn(async move {
        let result = tokio::select! {
            _ = cancel.cancelled() => Err(ExeoraError::new(
                ErrorCode::Cancelled,
                "The ChatGPT request was cancelled.",
            )),
            result = chatgpt.handle(action) => result.map_err(|_| {
                ExeoraError::new(ErrorCode::InternalError, "The ChatGPT request failed.")
            }),
        };
        in_flight.lock().await.remove(&request_id);
        let _ = outgoing.send(workspace_result_frame(&request_id, started, result));
    });
}

/// Clones the project onto this machine, or takes the checkout that is
/// already in its projects folder, and answers with where it is.
///
/// The call waits for the clone but does not own it. When the gateway gives
/// up on the call, or the connection drops, the call ends and the clone goes
/// on: it reports to the gateway how it ended, and the next call finds the
/// project in the config.
#[allow(clippy::too_many_arguments)]
async fn spawn_project_prepare(
    request_id: String,
    project_id: String,
    repository: Repository,
    started: u64,
    config_path: PathBuf,
    api: ApiClient,
    lifecycle: Lifecycle,
    in_flight: InFlight,
    outgoing: mpsc::UnboundedSender<Value>,
    json_output: bool,
) {
    let cancel = CancellationToken::new();
    in_flight.lock().await.insert(
        request_id.clone(),
        ActiveCall {
            cancel: cancel.clone(),
            root: None,
        },
    );
    emit_event(
        json_output,
        "call",
        json!({ "tool": "project_prepare", "project": repository.slug }),
    );
    if !json_output {
        out!("→ project_prepare ({})", repository.slug);
    }
    tokio::spawn(async move {
        let slug = repository.slug.clone();
        let result = match CloneContext::for_machine(
            &config_path,
            &api,
            &project_id,
            Some(lifecycle.turn),
        ) {
            Ok(context) => prepare_project(context, &project_id, repository, cancel)
                .await
                .map(|prepared| prepared.to_value()),
            Err(error) => Err(error),
        };
        in_flight.lock().await.remove(&request_id);
        let elapsed = now_ms().saturating_sub(started);
        let ok = result.is_ok();
        let _ = outgoing.send(workspace_result_frame(&request_id, started, result));
        emit_event(
            json_output,
            "result",
            json!({ "tool": "project_prepare", "project": slug, "ok": ok, "durationMs": elapsed }),
        );
        if !json_output {
            out!(
                "{} project_prepare ({slug}) {elapsed}ms",
                if ok { "✓" } else { "✗" }
            );
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn create_and_connect_workspace(
    lifecycle: &Lifecycle,
    config_path: &std::path::Path,
    api: &crate::api::ApiClient,
    project_id: &str,
    source_root: &Path,
    action: Value,
    workspace: &WorkspaceEngine,
    expires_at: Option<u64>,
    cancel: CancellationToken,
) -> Result<Value, ExeoraError> {
    let branch = action
        .get("branch")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ExeoraError::new(ErrorCode::InvalidArguments, "A branch name is required.")
        })?;
    let _turn = lifecycle.turn_of(&cancel, expires_at).await?;
    let mut config = ConfigStore::load_from(config_path.to_path_buf()).map_err(|_| {
        ExeoraError::new(
            ErrorCode::InternalError,
            "Could not reload the local Exeora configuration.",
        )
    })?;
    let project = config.find_project(project_id).cloned().ok_or_else(|| {
        ExeoraError::new(
            ErrorCode::UnknownProject,
            "This machine does not serve that project. Run `exeora project add` there.",
        )
    })?;
    let unrecorded = lifecycle.unrecorded.token();
    let input = crate::workspaces::CreateWorkspace {
        branch: branch.to_owned(),
        from: action
            .get("from")
            .and_then(Value::as_str)
            .map(str::to_owned),
        reuse_existing_branch: action
            .get("reuseExistingBranch")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        name: action
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned),
        slug: action
            .get("slug")
            .and_then(Value::as_str)
            .map(str::to_owned),
        path: None,
        source: Some(source_root.to_path_buf()),
    };
    let known = config.clone();
    let entry = workspaces::apart(move || workspaces::create(&known, &project, input))
        .await
        .map_err(|error| ExeoraError::new(ErrorCode::InvalidArguments, error.to_string()))?;
    let unsaved = |error: anyhow::Error| {
        ExeoraError::new(
            ErrorCode::InternalError,
            format!("Could not save the created workspace: {error}"),
        )
    };
    workspaces::record(&mut config, &entry).map_err(unsaved)?;
    drop(unrecorded);
    let outcome = workspaces::register(&mut config, api, entry)
        .await
        .map_err(unsaved)?;
    let entry = outcome.entry;
    let status = workspace
        .execute(source_root, json!({ "action": "status" }), cancel)
        .await?;
    Ok(json!({
        "kind": "mutation",
        "stdout": "",
        "stderr": "",
        "status": status,
        "workspace": {
            "id": entry.id,
            "slug": entry.slug,
            "name": entry.name,
            "branch": entry.branch,
            "localPath": entry.root,
        }
    }))
}

/// Hands a terminal frame on, or holds it while a script of the project is
/// making the checkout ready.
///
/// Only an opening waits at the gate. It waits in a task of its own, since
/// this is called from the loop that keeps the socket alive, and what
/// arrives for the same terminal in the meantime is kept and handed on
/// after it in the order it came: input that overtook the opening would be
/// input for a terminal that does not exist.
async fn route_terminal_message(
    message: Value,
    config_path: PathBuf,
    workspace: Arc<WorkspaceEngine>,
    outgoing: mpsc::Sender<Value>,
    gate: Option<Gate>,
    held: HeldTerminals,
    connection: CancellationToken,
) {
    let session = message
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let opening = message.get("type").and_then(Value::as_str) == Some("terminal.open");
    // Decided with the lock held and acted on once it is let go: what is
    // handed on is awaited, and a lock of this kind must not be held then.
    let waiting = {
        let mut held = held.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some(frames) = session.as_ref().and_then(|session| held.get_mut(session)) {
            // The task that holds this terminal hands the frame on in its turn.
            frames.push(message);
            return;
        }
        match (session, gate.filter(|gate| opening && gate.is_closed())) {
            (Some(session), Some(gate)) => {
                held.insert(session.clone(), vec![message]);
                Ok((session, gate))
            }
            _ => Err(message),
        }
    };
    let (session, gate) = match waiting {
        Ok(waiting) => waiting,
        Err(message) => {
            handle_terminal_message(message, config_path, workspace, outgoing).await;
            return;
        }
    };
    tokio::spawn(async move {
        let opened = tokio::select! {
            _ = gate.wait(gate::bound(None, now_ms())) => true,
            _ = connection.cancelled() => false,
        };
        loop {
            let frames = {
                let mut held = held.lock().unwrap_or_else(|poison| poison.into_inner());
                match held.get_mut(&session) {
                    Some(frames) if !frames.is_empty() => std::mem::take(frames),
                    _ => {
                        held.remove(&session);
                        break;
                    }
                }
            };
            for frame in frames {
                // A connection that ended took its terminals with it.
                if opened && !connection.is_cancelled() {
                    handle_terminal_message(
                        frame,
                        config_path.clone(),
                        workspace.clone(),
                        outgoing.clone(),
                    )
                    .await;
                }
            }
        }
    });
}

async fn handle_terminal_message(
    message: Value,
    config_path: PathBuf,
    workspace: Arc<WorkspaceEngine>,
    outgoing: mpsc::Sender<Value>,
) {
    let Some(kind) = message.get("type").and_then(Value::as_str) else {
        return;
    };
    let Some(session_id) = message
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let result = match kind {
        "terminal.open" => {
            let Some(project_id) = message.get("projectId").and_then(Value::as_str) else {
                send_terminal_error(&outgoing, &session_id, "A terminal project is required.")
                    .await;
                return;
            };
            let target = match resolve_target(
                &config_path,
                project_id,
                message.get("workspaceId").and_then(Value::as_str),
                message.get("workspaceSlug").and_then(Value::as_str),
            ) {
                Ok(target) => target,
                Err(error) => {
                    send_terminal_error(&outgoing, &session_id, &error.message).await;
                    return;
                }
            };
            let cols = message
                .get("cols")
                .and_then(Value::as_u64)
                .and_then(|value| u16::try_from(value).ok());
            let rows = message
                .get("rows")
                .and_then(Value::as_u64)
                .and_then(|value| u16::try_from(value).ok());
            match (cols, rows) {
                (Some(cols), Some(rows)) => {
                    workspace
                        .terminal_open(
                            session_id.clone(),
                            &target.root,
                            cols,
                            rows,
                            message.get("flow").and_then(Value::as_bool) == Some(true),
                            outgoing.clone(),
                        )
                        .await
                }
                _ => Err(ExeoraError::new(
                    ErrorCode::InvalidArguments,
                    "Invalid terminal size.",
                )),
            }
        }
        "terminal.input" => match message
            .get("data")
            .and_then(Value::as_str)
            .and_then(|data| STANDARD.decode(data).ok())
        {
            Some(data) => workspace.terminal_input(&session_id, &data).await,
            None => Err(ExeoraError::new(
                ErrorCode::InvalidArguments,
                "Invalid terminal input encoding.",
            )),
        },
        "terminal.resize" => {
            let cols = message
                .get("cols")
                .and_then(Value::as_u64)
                .and_then(|value| u16::try_from(value).ok());
            let rows = message
                .get("rows")
                .and_then(Value::as_u64)
                .and_then(|value| u16::try_from(value).ok());
            match (cols, rows) {
                (Some(cols), Some(rows)) => {
                    workspace.terminal_resize(&session_id, cols, rows).await
                }
                _ => Err(ExeoraError::new(
                    ErrorCode::InvalidArguments,
                    "Invalid terminal size.",
                )),
            }
        }
        "terminal.shown" => {
            // A position that is not a number says nothing.
            let position = message.get("position").map(Value::as_u64);
            if position != Some(None) {
                workspace
                    .terminal_shown(&session_id, position.flatten())
                    .await;
            }
            Ok(())
        }
        "terminal.close" => {
            workspace.terminal_close(&session_id).await;
            Ok(())
        }
        _ => return,
    };
    if let Err(error) = result {
        send_terminal_error(&outgoing, &session_id, &error.message).await;
    }
}

async fn send_terminal_error(outgoing: &mpsc::Sender<Value>, session_id: &str, message: &str) {
    crate::workspace::send_control(
        outgoing,
        json!({ "type": "terminal.error", "sessionId": session_id, "message": message }),
    );
}

fn resolve_target(
    config_path: &Path,
    project_id: &str,
    workspace_id: Option<&str>,
    workspace_slug: Option<&str>,
) -> Result<ResolvedTarget, ExeoraError> {
    let config = ConfigStore::load_from(config_path.to_path_buf()).map_err(|_| {
        ExeoraError::new(
            ErrorCode::InternalError,
            "Could not reload the local Exeora configuration.",
        )
    })?;
    let project = config.find_project(project_id).cloned().ok_or_else(|| {
        ExeoraError::new(
            ErrorCode::UnknownProject,
            "This machine does not serve that project. Run `exeora project add` there.",
        )
    })?;
    let Some(workspace_id) = workspace_id else {
        if workspace_slug.is_some() {
            return Err(ExeoraError::new(
                ErrorCode::WorkspaceUnavailable,
                "The workspace target is incomplete.",
            ));
        }
        if !project.root.is_dir() {
            return Err(ExeoraError::new(
                ErrorCode::PathNotFound,
                "The project directory is unavailable on this machine.",
            ));
        }
        return Ok(ResolvedTarget {
            root: std::fs::canonicalize(&project.root).unwrap_or_else(|_| project.root.clone()),
            project,
            workspace_id: None,
            workspace_slug: None,
        });
    };
    let workspace = config
        .data()
        .workspaces
        .iter()
        .find(|entry| {
            entry.id == workspace_id
                && entry.project_id == project.id
                && entry.sync_state == WorkspaceSyncState::Active
                && workspace_slug.is_none_or(|slug| slug == entry.slug)
        })
        .ok_or_else(|| {
            ExeoraError::new(
                ErrorCode::WorkspaceUnavailable,
                "That workspace is no longer connected or available on this machine.",
            )
        })?;
    if !workspace.root.is_dir() {
        return Err(ExeoraError::new(
            ErrorCode::WorkspaceUnavailable,
            "That workspace is registered but its directory is unavailable.",
        ));
    }
    Ok(ResolvedTarget {
        project,
        root: std::fs::canonicalize(&workspace.root).unwrap_or_else(|_| workspace.root.clone()),
        workspace_id: Some(workspace.id.clone()),
        workspace_slug: Some(workspace.slug.clone()),
    })
}

fn workspace_result_frame(
    request_id: &str,
    started: u64,
    result: Result<Value, ExeoraError>,
) -> Value {
    let too_large = "Workspace result exceeded the protocol limit.";
    frame("workspace.result", too_large, request_id, started, result)
}

fn mcp_result_frame(request_id: &str, started: u64, result: Result<Value, ExeoraError>) -> Value {
    let mut frame = result_frame(request_id, started, result);
    frame["type"] = json!("mcp.result");
    frame
}

fn result_frame(request_id: &str, started: u64, result: Result<Value, ExeoraError>) -> Value {
    let too_large = format!(
        "Tool result exceeded the {MAX_RESULT_BYTES}-byte protocol limit. Narrow the request and try again."
    );
    frame("tool.result", &too_large, request_id, started, result)
}

fn frame(
    kind: &str,
    too_large: &str,
    request_id: &str,
    started: u64,
    result: Result<Value, ExeoraError>,
) -> Value {
    let result = match result {
        Ok(value)
            if serde_json::to_vec(&value).is_ok_and(|bytes| bytes.len() <= MAX_RESULT_BYTES) =>
        {
            json!({ "ok": true, "value": value })
        }
        Ok(_) => json!({
            "ok": false,
            "error": { "code": ErrorCode::ToolFailed.as_str(), "message": too_large }
        }),
        Err(error) => {
            json!({ "ok": false, "error": { "code": error.code.as_str(), "message": error.message } })
        }
    };
    json!({ "type": kind, "requestId": request_id, "durationMs": now_ms().saturating_sub(started), "result": result })
}

async fn cancel_all(in_flight: &InFlight) {
    let mut calls = in_flight.lock().await;
    for call in calls.values() {
        call.cancel.cancel();
    }
    calls.clear();
}

fn served_roots(config_path: &std::path::Path) -> HashSet<PathBuf> {
    let Ok(config) = ConfigStore::load_from(config_path.to_path_buf()) else {
        return HashSet::new();
    };
    let mut allowed: HashSet<PathBuf> = config
        .data()
        .projects
        .iter()
        .filter_map(|entry| std::fs::canonicalize(&entry.root).ok())
        .collect();
    allowed.extend(
        config
            .data()
            .workspaces
            .iter()
            .filter(|entry| entry.sync_state == WorkspaceSyncState::Active)
            .filter_map(|entry| std::fs::canonicalize(&entry.root).ok()),
    );
    allowed
}

async fn reconcile_roots(
    config_path: &std::path::Path,
    engine: &ToolEngine,
    workspace: &WorkspaceEngine,
    mcp: &McpManager,
    in_flight: &InFlight,
    known_roots: &mut HashSet<PathBuf>,
) {
    let allowed = served_roots(config_path);
    let mut removed: HashSet<PathBuf> = known_roots.difference(&allowed).cloned().collect();
    removed.extend({
        let calls = in_flight.lock().await;
        calls
            .values()
            .filter_map(ActiveCall::canonical_root)
            .filter(|root| !allowed.contains(root))
            .collect::<Vec<_>>()
    });
    *known_roots = allowed;
    if removed.is_empty() {
        return;
    }
    {
        let calls = in_flight.lock().await;
        for call in calls.values() {
            if call
                .canonical_root()
                .is_some_and(|root| removed.contains(&root))
            {
                call.cancel.cancel();
            }
        }
    }
    for root in removed {
        engine.kill_root(&root).await;
        workspace.kill_root(&root).await;
        mcp.kill_root(&root).await;
    }
}

fn describe_client(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match (
        value.get("name").and_then(Value::as_str),
        value.get("version").and_then(Value::as_str),
    ) {
        (Some(name), Some(version)) => Some(format!("{name} {version}")),
        (Some(name), None) => Some(name.to_owned()),
        (None, Some(version)) => Some(version.to_owned()),
        _ => None,
    }
}

pub(crate) fn emit_event(json_output: bool, event: &str, fields: Value) {
    if !json_output {
        return;
    }
    let mut value = json!({ "at": now_ms(), "event": event });
    if let (Some(target), Some(source)) = (value.as_object_mut(), fields.as_object()) {
        target.extend(source.clone());
    }
    out!("{value}");
}

fn is_outdated(current: &str, latest: &str) -> bool {
    match (
        semver::Version::parse(current),
        semver::Version::parse(latest),
    ) {
        (Ok(current), Ok(latest)) => current < latest,
        _ => false,
    }
}

mod minute;

#[cfg(test)]
mod late_tests;
#[cfg(test)]
mod path_tests;
#[cfg(test)]
mod wake_tests;

#[cfg(test)]
mod tests {
    use super::{
        HeldTerminals, Lifecycle, MAX_SOCKET_MESSAGE_BYTES, announced_features, announced_projects,
        awake_event, execute_workspace_tool, handshake_rejection, is_work_frame,
        reconcile_projects, relay_websocket_config, resolve_target, result_frame,
        route_terminal_message, spawn_workspace_call, validate_gateway_url, waits_for_scripts,
    };
    #[cfg(unix)]
    use super::{InFlight, spawn_mcp_call, spawn_tool_call};
    use crate::cloud::hooks::gate::Gate;
    use crate::{
        config::{ConfigStore, ProjectEntry, WorkspaceEntry, WorkspaceSyncState},
        error::ErrorCode,
        mcp::McpManager,
        protocol::{MAX_RESULT_BYTES, ToolName},
        testing::{Gateway, git},
        tools::ToolEngine,
        workspace::WorkspaceEngine,
    };
    use serde_json::{Value, json};
    use std::sync::Mutex as StdMutex;
    use std::{collections::HashMap, fs, path::Path, sync::Arc, time::Duration};
    use tempfile::tempdir;
    use tokio::sync::{Mutex, mpsc};
    use tokio_util::sync::CancellationToken;

    /// Sends one `workspace.call` through the same door the relay uses and
    /// answers with the result frame.
    async fn workspace_call(
        gateway: &Gateway,
        config_path: &Path,
        project_id: &str,
        action: Value,
        cloud: bool,
    ) -> Value {
        let (outgoing, mut results) = mpsc::unbounded_channel();
        let chatgpt = crate::chatgpt::ChatgptService::new(config_path, !cloud).expect("chatgpt");
        spawn_workspace_call(
            json!({
                "type": "workspace.call",
                "requestId": "req_test",
                "projectId": project_id,
                "action": action,
            }),
            config_path.to_path_buf(),
            chatgpt,
            gateway.api().await,
            Arc::new(WorkspaceEngine::new()),
            Lifecycle::default(),
            Arc::new(Mutex::new(HashMap::new())),
            outgoing,
            true,
            cloud,
        )
        .await;
        tokio::time::timeout(Duration::from_secs(30), results.recv())
            .await
            .expect("an answer in time")
            .expect("an answer")
    }

    /// An MCP server that offers one tool, `echo`, written for the shell
    /// every unix has, so the test needs nothing installed.
    #[cfg(unix)]
    const MCP_SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  version=$(printf '%s' "$line" | sed -n 's/.*"protocolVersion":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id" "$version" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Says it back","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"method":"notifications/'*) ;;
    *) if [ -n "$id" ]; then printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"Method not found"}}\n' "$id"; fi ;;
  esac
done
"#;

    #[cfg(unix)]
    fn frames(results: &mut mpsc::UnboundedReceiver<Value>) -> Vec<Value> {
        let mut frames = Vec::new();
        while let Ok(frame) = results.try_recv() {
            frames.push(frame);
        }
        frames
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_project_that_appears_while_connected_gets_its_catalog_published() {
        let directory = tempdir().unwrap();
        let script = directory.path().join("server.sh");
        fs::write(&script, MCP_SERVER).unwrap();
        fs::write(
            directory.path().join("mcp.json"),
            json!({ "mcpServers": { "fixture": { "command": "sh", "args": [script] } } })
                .to_string(),
        )
        .unwrap();
        let root = |name: &str| {
            let path = directory.path().join(name);
            fs::create_dir_all(&path).unwrap();
            path
        };
        let project = |id: &str, slug: &str| {
            ProjectEntry::directory(id.to_owned(), slug.to_owned(), slug.to_owned(), root(slug))
        };
        let config_path = directory.path().join("config.json");
        let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
        config.upsert_project(project("prj_a", "a"));
        config.save().unwrap();

        // What `connect` does at start, with the projects it started with.
        let mcp = Arc::new(McpManager::load(&config_path, &config.data().projects));
        assert_eq!(mcp.discover().await, Vec::<String>::new());
        let (outgoing, mut results) = mpsc::unbounded_channel();

        // A look that finds nothing new says nothing.
        assert!(
            reconcile_projects(&config_path, &mcp, &outgoing, true)
                .await
                .is_none()
        );
        assert!(frames(&mut results).is_empty());

        // The gateway had this machine clone a project, or somebody ran
        // `exeora project add` in another terminal.
        config.upsert_project(project("prj_b", "b"));
        config.save().unwrap();
        let publishing = reconcile_projects(&config_path, &mcp, &outgoing, true)
            .await
            .expect("a catalog to publish");
        publishing.await.unwrap();
        let sent = frames(&mut results);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["type"], "mcp.catalog");
        assert_eq!(sent[0]["projectId"], "prj_b");
        assert_eq!(sent[0]["tools"].as_array().map(Vec::len), Some(1));
        assert_eq!(sent[0]["tools"][0]["server"], "fixture");
        assert_eq!(sent[0]["tools"][0]["name"], "echo");
        // And it can be called, which is what the catalog promises.
        assert!(mcp.tool("prj_b", "fixture", "echo").is_some());

        // The project is removed: what the relay holds for it is replaced
        // with nothing, and nothing of it can be called.
        config.remove_project("prj_a");
        config.save().unwrap();
        assert!(
            reconcile_projects(&config_path, &mcp, &outgoing, true)
                .await
                .is_none()
        );
        assert_eq!(
            frames(&mut results),
            [json!({ "type": "mcp.catalog", "projectId": "prj_a", "tools": [] })]
        );
        assert!(mcp.tool("prj_a", "fixture", "echo").is_none());
        assert!(mcp.tool("prj_b", "fixture", "echo").is_some());

        // A config that cannot be read is not a config without projects.
        let saved = fs::read(&config_path).unwrap();
        fs::write(&config_path, "{ not json").unwrap();
        assert!(
            reconcile_projects(&config_path, &mcp, &outgoing, true)
                .await
                .is_none()
        );
        assert!(frames(&mut results).is_empty());
        assert!(mcp.tool("prj_b", "fixture", "echo").is_some());
        fs::write(&config_path, saved).unwrap();

        // A project that moved is published once, from where it is now.
        let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
        config.upsert_project(ProjectEntry {
            root: root("b-moved"),
            ..project("prj_b", "b")
        });
        config.save().unwrap();
        let publishing = reconcile_projects(&config_path, &mcp, &outgoing, true)
            .await
            .expect("a catalog to publish");
        publishing.await.unwrap();
        let sent = frames(&mut results);
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert_eq!(sent[0]["projectId"], "prj_b");
        assert_eq!(sent[0]["tools"][0]["name"], "echo");
        mcp.shutdown().await;
    }

    /// A call looks its tool up when it arrives and again when it runs. What
    /// happened to the project while it waited is what it is answered with.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_mcp_call_that_waited_is_answered_with_what_is_exposed_then() {
        let directory = tempdir().unwrap();
        let script = directory.path().join("server.sh");
        fs::write(&script, MCP_SERVER).unwrap();
        fs::write(
            directory.path().join("mcp.json"),
            json!({ "mcpServers": { "fixture": { "command": "sh", "args": [script] } } })
                .to_string(),
        )
        .unwrap();
        let project = |folder: &str| {
            let root = directory.path().join(folder);
            fs::create_dir_all(&root).unwrap();
            ProjectEntry::directory("prj_a".to_owned(), "a".to_owned(), "A".to_owned(), root)
        };
        let config_path = directory.path().join("config.json");
        let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
        config.upsert_project(project("here"));
        config.save().unwrap();

        for (now, expected) in [
            // It moved, and what its new directory offers is not known yet.
            (
                vec![project("elsewhere")],
                "MCP tool `fixture/echo` is not exposed for this project",
            ),
            (
                Vec::new(),
                "MCP server `fixture` is not configured for this project",
            ),
        ] {
            let mcp = Arc::new(McpManager::load(&config_path, &config.data().projects));
            assert_eq!(mcp.discover().await, Vec::<String>::new());
            let (outgoing, mut results) = mpsc::unbounded_channel();
            let gate = Gate::new();
            let hold = gate.hold();
            spawn_mcp_call(
                json!({
                    "type": "mcp.call",
                    "requestId": "req_test",
                    "projectId": "prj_a",
                    "server": "fixture",
                    "tool": "echo",
                }),
                config_path.clone(),
                mcp.clone(),
                InFlight::default(),
                outgoing,
                true,
                Some(gate),
            )
            .await;
            assert!(results.try_recv().is_err());

            mcp.reconcile(&now).await;
            drop(hold);
            let answer = tokio::time::timeout(Duration::from_secs(30), results.recv())
                .await
                .expect("an answer in time")
                .expect("an answer");
            assert_eq!(
                answer["result"],
                json!({
                    "ok": false,
                    "error": {
                        "code": ErrorCode::ToolFailed.as_str(),
                        "message": format!("Upstream MCP call failed: {expected}"),
                    },
                })
            );
            mcp.shutdown().await;
        }
    }

    #[tokio::test]
    async fn a_project_without_servers_has_no_catalog_to_publish() {
        let directory = tempdir().unwrap();
        let config_path = directory.path().join("config.json");
        let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
        config.save().unwrap();
        let mcp = Arc::new(McpManager::load(&config_path, &[]));
        let (outgoing, mut results) = mpsc::unbounded_channel();

        config.upsert_project(ProjectEntry::directory(
            "prj_a".to_owned(),
            "a".to_owned(),
            "A".to_owned(),
            directory.path().to_path_buf(),
        ));
        config.save().unwrap();
        assert!(
            reconcile_projects(&config_path, &mcp, &outgoing, true)
                .await
                .is_none()
        );
        assert!(results.try_recv().is_err());

        // Gone again, the relay is told so: an empty catalog costs nothing
        // and leaves nothing behind whatever was there.
        config.remove_project("prj_a");
        config.save().unwrap();
        assert!(
            reconcile_projects(&config_path, &mcp, &outgoing, true)
                .await
                .is_none()
        );
        assert_eq!(
            results.try_recv().ok(),
            Some(json!({ "type": "mcp.catalog", "projectId": "prj_a", "tools": [] }))
        );
    }

    #[test]
    fn a_hello_names_the_projects_the_config_holds_now() {
        let directory = tempdir().unwrap();
        let config_path = directory.path().join("config.json");
        let at_start = [ProjectEntry::directory(
            "prj_a".to_owned(),
            "a".to_owned(),
            "A".to_owned(),
            directory.path().to_path_buf(),
        )];
        let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
        config.upsert_project(at_start[0].clone());
        config.upsert_project(ProjectEntry::directory(
            "prj_b".to_owned(),
            "b".to_owned(),
            "B".to_owned(),
            directory.path().to_path_buf(),
        ));
        config.save().unwrap();
        let ids = |projects: Vec<ProjectEntry>| {
            projects
                .into_iter()
                .map(|project| project.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(announced_projects(&config_path, &at_start)),
            ["prj_a", "prj_b"]
        );
        fs::write(&config_path, "{ not json").unwrap();
        assert_eq!(ids(announced_projects(&config_path, &at_start)), ["prj_a"]);
    }

    #[test]
    fn announces_project_cloning_only_from_a_machine_of_the_person() {
        assert!(announced_features(true).contains(&"project-clone-v1"));
        assert!(announced_features(true).contains(&"chatgpt-v1"));
        assert!(!announced_features(true).contains(&"cloud-v1"));
        assert!(announced_features(false).contains(&"cloud-v1"));
        assert!(!announced_features(false).contains(&"project-clone-v1"));
        assert!(!announced_features(false).contains(&"chatgpt-v1"));
    }

    #[test]
    fn announces_every_workspace_feature_from_either_kind_of_machine() {
        for local in [true, false] {
            let features = announced_features(local);
            assert!(features.contains(&"source-control-v1"), "{features:?}");
            assert!(features.contains(&"source-control-v2"), "{features:?}");
            assert!(features.contains(&"workspace-v2"), "{features:?}");
        }
    }

    #[test]
    fn announces_the_scripts_only_from_an_instance() {
        assert!(announced_features(false).contains(&"cloud-hooks-v1"));
        assert!(!announced_features(true).contains(&"cloud-hooks-v1"));
        for local in [true, false] {
            let paces = announced_features(local).contains(&"terminal-flow-v1");
            assert_eq!(paces, cfg!(unix));
        }
    }

    #[test]
    fn a_request_to_run_a_script_is_work() {
        assert!(is_work_frame(Some("cloud.hook.run")));
        assert!(is_work_frame(Some("tool.call")));
        assert!(!is_work_frame(Some("hello.ack")));
        assert!(!is_work_frame(Some("heartbeat.ack")));
    }

    /// A machine that serves one project, and the door the relay's calls
    /// come through, with a gate the test holds.
    #[cfg(unix)]
    struct Served {
        _directory: tempfile::TempDir,
        config_path: std::path::PathBuf,
        api: crate::api::ApiClient,
        gate: Gate,
        outgoing: mpsc::UnboundedSender<Value>,
        results: mpsc::UnboundedReceiver<Value>,
    }

    #[cfg(unix)]
    impl Served {
        async fn new() -> Self {
            let directory = tempdir().unwrap();
            let root = directory.path().join("project");
            fs::create_dir(&root).unwrap();
            fs::write(root.join("notes.txt"), "hello\n").unwrap();
            let config_path = directory.path().join("config.json");
            let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
            config.upsert_project(ProjectEntry::directory(
                "prj_1".to_owned(),
                "project".to_owned(),
                "Project".to_owned(),
                fs::canonicalize(&root).unwrap(),
            ));
            config.save().unwrap();
            let (outgoing, results) = mpsc::unbounded_channel();
            Self {
                _directory: directory,
                config_path,
                api: Gateway::gone().api().await,
                gate: Gate::new(),
                outgoing,
                results,
            }
        }

        async fn call(&self, id: &str, tool: &str, arguments: Value, expires_at: Option<u64>) {
            let mut message = json!({
                "type": "tool.call",
                "requestId": id,
                "projectId": "prj_1",
                "tool": tool,
                "arguments": arguments,
            });
            if let Some(expires_at) = expires_at {
                message["expiresAt"] = json!(expires_at);
            }
            spawn_tool_call(
                message,
                self.config_path.clone(),
                self.api.clone(),
                Arc::new(ToolEngine::new().unwrap()),
                Arc::new(WorkspaceEngine::new()),
                Arc::new(McpManager::load(&self.config_path, &[])),
                Lifecycle::default(),
                Arc::new(Mutex::new(HashMap::new())),
                self.outgoing.clone(),
                true,
                true,
                Some(self.gate.clone()),
            )
            .await;
        }

        async fn answer(&mut self, within: Duration) -> Option<Value> {
            tokio::time::timeout(within, self.results.recv())
                .await
                .ok()
                .flatten()
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_waits_for_the_scripts_and_a_read_does_not() {
        let mut served = Served::new().await;
        let hold = served.gate.hold();

        // A read tells the truth about a checkout in any state.
        served
            .call(
                "req_read",
                "read_file",
                json!({ "path": "notes.txt" }),
                None,
            )
            .await;
        let read = served
            .answer(Duration::from_secs(10))
            .await
            .expect("a read does not wait");
        assert_eq!(read["requestId"], "req_read");
        assert_eq!(read["result"]["ok"], true, "{read}");

        // A command does not start while a script is making the checkout.
        served
            .call(
                "req_run",
                "run_command",
                json!({ "command": "echo ran" }),
                None,
            )
            .await;
        assert_eq!(served.answer(Duration::from_millis(500)).await, None);

        drop(hold);
        let ran = served
            .answer(Duration::from_secs(10))
            .await
            .expect("the command runs once the script is over");
        assert_eq!(ran["requestId"], "req_run");
        assert_eq!(ran["result"]["value"]["stdout"], "ran\n", "{ran}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_goes_ahead_when_the_script_outlasts_its_wait() {
        let mut served = Served::new().await;
        let _hold = served.gate.hold();

        // Its deadline leaves it a fraction of a second to wait, less the
        // margin it keeps for itself.
        let started = std::time::Instant::now();
        served
            .call(
                "req_run",
                "run_command",
                json!({ "command": "echo ran" }),
                Some(crate::protocol::now_ms() + 5_300),
            )
            .await;
        let ran = served
            .answer(Duration::from_secs(10))
            .await
            .expect("the command runs beside the script");
        assert_eq!(ran["result"]["value"]["stdout"], "ran\n", "{ran}");
        assert!(started.elapsed() >= Duration::from_millis(250));
        // The script is still running.
        assert!(served.gate.is_closed());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_that_is_cancelled_at_the_gate_does_not_go_on_waiting() {
        let mut served = Served::new().await;
        let _hold = served.gate.hold();
        let in_flight: InFlight = Arc::new(Mutex::new(HashMap::new()));
        spawn_tool_call(
            json!({
                "type": "tool.call",
                "requestId": "req_run",
                "projectId": "prj_1",
                "tool": "run_command",
                "arguments": { "command": "echo ran" },
            }),
            served.config_path.clone(),
            served.api.clone(),
            Arc::new(ToolEngine::new().unwrap()),
            Arc::new(WorkspaceEngine::new()),
            Arc::new(McpManager::load(&served.config_path, &[])),
            Lifecycle::default(),
            in_flight.clone(),
            served.outgoing.clone(),
            true,
            true,
            Some(served.gate.clone()),
        )
        .await;
        // In flight while it waits, so a cancel finds it and the machine
        // is held awake for it.
        assert_eq!(served.answer(Duration::from_millis(300)).await, None);
        let call = in_flight.lock().await;
        call.get("req_run").expect("in flight").cancel.cancel();
        drop(call);

        let answer = served
            .answer(Duration::from_secs(10))
            .await
            .expect("an answer");
        assert_eq!(answer["result"]["ok"], false);
        assert_eq!(answer["result"]["error"]["code"], "CANCELLED", "{answer}");
        assert!(in_flight.lock().await.is_empty());
    }

    /// The messages of the errors a terminal's frames were answered with,
    /// in the order they were answered.
    async fn terminal_errors(frames: &mut mpsc::Receiver<Value>, count: usize) -> Vec<String> {
        let mut errors = Vec::new();
        while errors.len() < count {
            let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_secs(10), frames.recv()).await
            else {
                break;
            };
            errors.push(frame["message"].as_str().unwrap_or_default().to_owned());
        }
        errors
    }

    #[tokio::test]
    async fn a_terminal_waits_for_the_scripts_with_what_was_typed_behind_it() {
        let directory = tempdir().unwrap();
        let config_path = directory.path().join("config.json");
        let workspace = Arc::new(WorkspaceEngine::new());
        let (outgoing, mut frames) = mpsc::channel(16);
        let held: HeldTerminals = Arc::new(StdMutex::new(HashMap::new()));
        let connection = CancellationToken::new();
        let gate = Gate::new();
        let hold = gate.hold();
        let send = |message: Value| {
            route_terminal_message(
                message,
                config_path.clone(),
                workspace.clone(),
                outgoing.clone(),
                Some(gate.clone()),
                held.clone(),
                connection.clone(),
            )
        };

        // Neither can succeed, and each fails in words of its own, which is
        // what tells the order they were handled in.
        send(json!({ "type": "terminal.open", "sessionId": "term_1", "cols": 80, "rows": 24 }))
            .await;
        send(json!({ "type": "terminal.input", "sessionId": "term_1", "data": "not base64!" }))
            .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            frames.try_recv().is_err(),
            "handled while the gate was closed"
        );

        // A terminal that is not waiting is not held up by one that is.
        send(json!({ "type": "terminal.input", "sessionId": "term_2", "data": "not base64!" }))
            .await;
        assert_eq!(
            terminal_errors(&mut frames, 1).await,
            ["Invalid terminal input encoding."]
        );

        drop(hold);
        assert_eq!(
            terminal_errors(&mut frames, 2).await,
            [
                "A terminal project is required.",
                "Invalid terminal input encoding."
            ]
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(held.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_terminal_still_waiting_when_the_connection_ends_is_never_opened() {
        let directory = tempdir().unwrap();
        let (outgoing, mut frames) = mpsc::channel(16);
        let held: HeldTerminals = Arc::new(StdMutex::new(HashMap::new()));
        let connection = CancellationToken::new();
        let gate = Gate::new();
        let _hold = gate.hold();
        route_terminal_message(
            json!({ "type": "terminal.open", "sessionId": "term_1", "cols": 80, "rows": 24 }),
            directory.path().join("config.json"),
            Arc::new(WorkspaceEngine::new()),
            outgoing,
            Some(gate.clone()),
            held.clone(),
            connection.clone(),
        )
        .await;
        assert!(held.lock().unwrap().contains_key("term_1"));

        connection.cancel();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(held.lock().unwrap().is_empty());
        assert!(frames.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_terminal_opens_at_once_when_no_script_is_running() {
        let directory = tempdir().unwrap();
        let (outgoing, mut frames) = mpsc::channel(16);
        let held: HeldTerminals = Arc::new(StdMutex::new(HashMap::new()));
        for gate in [None, Some(Gate::new())] {
            route_terminal_message(
                json!({ "type": "terminal.open", "sessionId": "term_1", "cols": 80, "rows": 24 }),
                directory.path().join("config.json"),
                Arc::new(WorkspaceEngine::new()),
                outgoing.clone(),
                gate,
                held.clone(),
                CancellationToken::new(),
            )
            .await;
            // Handled before the call returned, as it always was.
            assert_eq!(
                frames.try_recv().unwrap()["message"],
                "A terminal project is required."
            );
            assert!(held.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn only_what_starts_something_waits_for_the_scripts() {
        for tool in ToolName::ALL {
            assert_eq!(
                waits_for_scripts(tool),
                matches!(tool, ToolName::RunCommand | ToolName::StartCommand),
                "{tool}"
            );
        }
    }

    #[tokio::test]
    async fn prepares_a_project_the_config_has_never_heard_of() {
        let directory = tempdir().unwrap();
        let root = directory.path().join("projects");
        let checkout = root.join("api");
        fs::create_dir_all(&checkout).unwrap();
        git(&checkout, &["init", "--quiet"]);
        git(
            &checkout,
            &["remote", "add", "origin", "git@github.com:Acme/API.git"],
        );
        let config_path = directory.path().join("config.json");
        let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
        config.data_mut().device_id = Some("dev_laptop".to_owned());
        config.data_mut().projects_root = Some(root.clone());
        config.save().unwrap();
        let gateway = Gateway::start(|_, _, _| (200, json!({ "locations": [] }))).await;

        let frame = workspace_call(
            &gateway,
            &config_path,
            "prj_new",
            json!({
                "action": "project_prepare",
                "repository": {
                    "url": "https://github.com/acme/api.git",
                    "slug": "api",
                    "name": "API",
                    "credential": "machine",
                },
            }),
            false,
        )
        .await;

        assert_eq!(frame["type"], "workspace.result");
        assert_eq!(frame["requestId"], "req_test");
        assert_eq!(frame["result"]["ok"], true, "{frame}");
        assert_eq!(frame["result"]["value"]["kind"], "prepared");
        assert_eq!(frame["result"]["value"]["adopted"], true);
        assert_eq!(
            frame["result"]["value"]["localPath"],
            json!(checkout.to_string_lossy())
        );

        // The project is served from the next call on, from the checkout.
        let resolved = resolve_target(&config_path, "prj_new", None, None).unwrap();
        assert_eq!(resolved.root, fs::canonicalize(&checkout).unwrap());
        assert_eq!(
            resolved.project.repo_url.as_deref(),
            Some("https://github.com/acme/api.git")
        );
        // And the gateway was told where the copy is.
        let reports = gateway.received_as("PUT", "/api/projects/prj_new/locations/dev_laptop");
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].body["status"], "ready");
        assert_eq!(
            reports[0].body["localPath"],
            json!(checkout.to_string_lossy())
        );
    }

    #[tokio::test]
    async fn answers_a_prepare_it_cannot_do_with_the_reason() {
        let directory = tempdir().unwrap();
        let config_path = directory.path().join("config.json");
        let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
        config.data_mut().projects_root = Some(directory.path().join("projects"));
        config.save().unwrap();
        let gateway = Gateway::start(|_, _, _| (200, json!({}))).await;
        let repository =
            json!({ "url": "https://github.com/acme/api.git", "slug": "api", "name": "API" });

        // A cloud machine holds one repository and clones no other.
        let frame = workspace_call(
            &gateway,
            &config_path,
            "prj_new",
            json!({ "action": "project_prepare", "repository": repository }),
            true,
        )
        .await;
        assert_eq!(frame["result"]["error"]["code"], "FORBIDDEN");

        for action in [
            json!({ "action": "project_prepare" }),
            json!({ "action": "project_prepare", "repository": { "url": "https://github.com/acme/api.git", "slug": "../api", "name": "API" } }),
            json!({ "action": "project_prepare", "repository": { "url": "file:///srv/api.git", "slug": "api", "name": "API" } }),
        ] {
            let frame = workspace_call(&gateway, &config_path, "prj_new", action, false).await;
            assert_eq!(
                frame["result"]["error"]["code"], "INVALID_ARGUMENTS",
                "{frame}"
            );
        }

        // Every other action still needs a project this machine serves.
        let frame = workspace_call(
            &gateway,
            &config_path,
            "prj_new",
            json!({ "action": "status" }),
            false,
        )
        .await;
        assert_eq!(frame["result"]["error"]["code"], "UNKNOWN_PROJECT");
        assert!(gateway.received().is_empty());
    }

    #[tokio::test]
    async fn chatgpt_device_actions_are_refused_before_cloud_project_lookup() {
        let directory = tempdir().unwrap();
        let config_path = directory.path().join("config.json");
        let gateway = Gateway::start(|_, _, _| (500, json!({ "unexpected": true }))).await;
        let (outgoing, mut frames) = mpsc::unbounded_channel();
        let chatgpt = crate::chatgpt::ChatgptService::new(&config_path, false).unwrap();
        spawn_workspace_call(
            json!({
                "type": "workspace.call",
                "requestId": "chatgpt_cloud",
                "action": { "action": "chatgpt_status" },
            }),
            config_path,
            chatgpt,
            gateway.api().await,
            Arc::new(WorkspaceEngine::new()),
            Lifecycle::default(),
            Arc::new(Mutex::new(HashMap::new())),
            outgoing,
            true,
            true,
        )
        .await;
        let frame = tokio::time::timeout(Duration::from_secs(5), frames.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame["result"]["ok"], false);
        assert_eq!(frame["result"]["error"]["code"], "FORBIDDEN");
        assert!(gateway.received().is_empty());
    }

    #[tokio::test]
    async fn ignores_where_in_the_arguments_of_a_workspace_tool() {
        let directory = tempdir().unwrap();
        let repository = directory.path().join("repository");
        fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "--quiet"]);
        git(&repository, &["config", "user.email", "test@example.com"]);
        git(&repository, &["config", "user.name", "Exeora Test"]);
        fs::write(repository.join("tracked.txt"), "main\n").unwrap();
        git(&repository, &["add", "tracked.txt"]);
        git(&repository, &["commit", "--quiet", "-m", "initial"]);
        let config_path = directory.path().join("config.json");
        let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
        config.data_mut().device_id = Some("dev_laptop".to_owned());
        config.data_mut().workspace_root = Some(directory.path().join("workspaces"));
        let project = ProjectEntry {
            id: "prj_1".to_owned(),
            slug: "repository".to_owned(),
            name: "Repository".to_owned(),
            root: fs::canonicalize(&repository).unwrap(),
            repo_url: None,
            default_branch: None,
        };
        config.upsert_project(project.clone());
        config.save().unwrap();
        // The gateway files the workspace under a slug of its own choosing.
        let gateway = Gateway::start(|_, path, body| {
            (
                200,
                json!({
                    "id": path.rsplit('/').next().unwrap_or_default(),
                    "projectId": "prj_1",
                    "slug": "feature-laptop",
                    "name": body["name"],
                    "branch": body["branch"],
                    "localPath": body["localPath"],
                    "managed": true,
                    "createdAt": 1,
                    "updatedAt": 1,
                }),
            )
        })
        .await;
        let api = gateway.api().await;
        let engine = ToolEngine::new().unwrap();
        let lifecycle = Lifecycle::default();

        let listed = execute_workspace_tool(
            &config_path,
            &api,
            &engine,
            &lifecycle,
            &project,
            &project.root,
            None,
            ToolName::ListGitWorkspaces,
            json!({ "where": "laptop" }),
            None,
            CancellationToken::new(),
            async {},
        )
        .await
        .unwrap();
        assert_eq!(listed["workspaces"].as_array().map(Vec::len), Some(1));

        let created = execute_workspace_tool(
            &config_path,
            &api,
            &engine,
            &lifecycle,
            &project,
            &project.root,
            None,
            ToolName::CreateWorkspace,
            json!({ "branch": "feature", "where": "laptop" }),
            None,
            CancellationToken::new(),
            async {},
        )
        .await
        .unwrap();
        // What the caller is told is the slug later calls are routed by.
        assert_eq!(created["workspace"]["slug"], "feature-laptop");
        assert_eq!(created["outcome"], "active");
        let sent = gateway.received();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].body["deviceId"], "dev_laptop");
        assert_eq!(sent[0].body["slug"], "feature");
        assert!(sent[0].body.get("where").is_none());
        let id = created["workspace"]["id"].as_str().unwrap();
        let resolved =
            resolve_target(&config_path, "prj_1", Some(id), Some("feature-laptop")).unwrap();
        assert!(resolved.root.join("tracked.txt").is_file());
    }

    /// A machine whose git stops half way until the test lets it go on, with
    /// what the calls of one process share.
    #[cfg(unix)]
    struct SlowGit {
        directory: tempfile::TempDir,
        config_path: std::path::PathBuf,
        gateway: Gateway,
        api: crate::api::ApiClient,
        chatgpt: Arc<crate::chatgpt::ChatgptService>,
        engine: Arc<ToolEngine>,
        workspace: Arc<WorkspaceEngine>,
        mcp: Arc<McpManager>,
        lifecycle: Lifecycle,
        in_flight: InFlight,
        /// The deadline of the calls sent from now on.
        expires_at: Option<u64>,
        outgoing: mpsc::UnboundedSender<Value>,
        results: mpsc::UnboundedReceiver<Value>,
    }

    #[cfg(unix)]
    impl SlowGit {
        async fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;

            let directory = tempdir().unwrap();
            let repository = directory.path().join("repository");
            fs::create_dir(&repository).unwrap();
            git(&repository, &["init", "--quiet"]);
            git(&repository, &["config", "user.email", "test@example.com"]);
            git(&repository, &["config", "user.name", "Exeora Test"]);
            git(&repository, &["config", "core.hooksPath", ".git/hooks"]);
            fs::write(repository.join("tracked.txt"), "main\n").unwrap();
            git(&repository, &["add", "tracked.txt"]);
            git(&repository, &["commit", "--quiet", "-m", "initial"]);
            // Gives up after a while, so a thread that waits for git instead
            // of letting it go on fails the test rather than hanging it.
            let wait = directory.path().join("wait.sh");
            let at = directory.path().display();
            fs::write(
                &wait,
                format!(
                    "#!/bin/sh\ntouch '{at}/waiting'\nfor _ in $(seq 100); do\n  [ -e '{at}/go' ] && exit 0\n  sleep 0.05\ndone\ntouch '{at}/gave-up'\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&wait, fs::Permissions::from_mode(0o755)).unwrap();
            fs::create_dir_all(repository.join(".git/hooks")).unwrap();
            std::os::unix::fs::symlink(&wait, repository.join(".git/hooks/post-checkout")).unwrap();
            let other = directory.path().join("other");
            fs::create_dir(&other).unwrap();
            fs::write(other.join("notes.txt"), "hello\n").unwrap();

            let config_path = directory.path().join("config.json");
            let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
            config.data_mut().workspace_root = Some(directory.path().join("workspaces"));
            for (id, slug, root) in [
                ("prj_1", "repository", &repository),
                ("prj_2", "other", &other),
            ] {
                config.upsert_project(ProjectEntry::directory(
                    id.to_owned(),
                    slug.to_owned(),
                    slug.to_owned(),
                    fs::canonicalize(root).unwrap(),
                ));
            }
            config.save().unwrap();
            let gateway = Gateway::start(|method, path, body| {
                if method == "DELETE" {
                    return (200, json!({ "removed": true }));
                }
                (
                    200,
                    json!({
                        "id": path.rsplit('/').next().unwrap_or_default(),
                        "projectId": "prj_1",
                        "slug": body["slug"],
                        "name": body["name"],
                        "branch": body["branch"],
                        "localPath": body["localPath"],
                        "managed": true,
                        "createdAt": 1,
                        "updatedAt": 1,
                    }),
                )
            })
            .await;
            let (outgoing, results) = mpsc::unbounded_channel();
            Self {
                api: gateway.api().await,
                gateway,
                chatgpt: crate::chatgpt::ChatgptService::new(&config_path, true).unwrap(),
                engine: Arc::new(ToolEngine::new().unwrap()),
                workspace: Arc::new(WorkspaceEngine::new()),
                mcp: Arc::new(McpManager::load(&config_path, &[])),
                lifecycle: Lifecycle::default(),
                in_flight: Arc::new(Mutex::new(HashMap::new())),
                expires_at: None,
                outgoing,
                results,
                config_path,
                directory,
            }
        }

        async fn tool(&self, id: &str, project: &str, tool: &str, arguments: Value) {
            self.tool_in(id, project, None, tool, arguments).await;
        }

        async fn tool_in(
            &self,
            id: &str,
            project: &str,
            workspace_id: Option<&str>,
            tool: &str,
            arguments: Value,
        ) {
            spawn_tool_call(
                json!({
                    "type": "tool.call",
                    "requestId": id,
                    "projectId": project,
                    "workspaceId": workspace_id,
                    "tool": tool,
                    "arguments": arguments,
                    "expiresAt": self.expires_at,
                }),
                self.config_path.clone(),
                self.api.clone(),
                self.engine.clone(),
                self.workspace.clone(),
                self.mcp.clone(),
                self.lifecycle.clone(),
                self.in_flight.clone(),
                self.outgoing.clone(),
                true,
                false,
                None,
            )
            .await;
        }

        async fn dashboard(&self, id: &str, action: Value) {
            spawn_workspace_call(
                json!({
                    "type": "workspace.call",
                    "requestId": id,
                    "projectId": "prj_1",
                    "action": action,
                    "expiresAt": self.expires_at,
                }),
                self.config_path.clone(),
                self.chatgpt.clone(),
                self.api.clone(),
                self.workspace.clone(),
                self.lifecycle.clone(),
                self.in_flight.clone(),
                self.outgoing.clone(),
                true,
                false,
            )
            .await;
        }

        async fn until_git_waits(&self) {
            let waiting = self.directory.path().join("waiting");
            tokio::time::timeout(Duration::from_secs(20), async {
                while !waiting.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("git reaches the script");
        }

        fn let_git_go_on(&self) {
            fs::write(self.directory.path().join("go"), "").unwrap();
        }

        /// Makes git wait again, after it was let go on.
        fn hold_git(&self) {
            for name in ["go", "waiting"] {
                fs::remove_file(self.directory.path().join(name)).unwrap();
            }
        }

        /// Connects a workspace for each branch and answers with their ids.
        async fn connected(&mut self, branches: &[&str]) -> Vec<String> {
            self.let_git_go_on();
            for branch in branches {
                let branch = json!({ "branch": branch });
                self.tool("req_connect", "prj_1", "create_workspace", branch)
                    .await;
                let (created, _) = self.answer().await;
                assert_eq!(created["result"]["ok"], true, "{created}");
            }
            self.hold_git();
            self.workspaces()
                .into_iter()
                .map(|entry| entry.id)
                .collect()
        }

        /// The next answer, and whether git was still waiting when it came.
        async fn answer(&mut self) -> (Value, bool) {
            let answer = tokio::time::timeout(Duration::from_secs(20), self.results.recv())
                .await
                .expect("an answer in time")
                .expect("an answer");
            let at = self.directory.path();
            let waiting = at.join("waiting").exists()
                && !at.join("go").exists()
                && !at.join("gave-up").exists();
            (answer, waiting)
        }

        fn workspaces(&self) -> Vec<WorkspaceEntry> {
            ConfigStore::load_from(self.config_path.clone())
                .unwrap()
                .data()
                .workspaces
                .clone()
        }

        fn checkouts(&self) -> Vec<String> {
            let Ok(entries) = fs::read_dir(self.directory.path().join("workspaces/repository"))
            else {
                return Vec::new();
            };
            let mut names: Vec<_> = entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn other_calls_are_answered_while_a_workspace_is_being_made() {
        for dashboard in [false, true] {
            let mut machine = SlowGit::new().await;
            if dashboard {
                let action = json!({ "action": "workspace_create", "branch": "slow" });
                machine.dashboard("req_create", action).await;
            } else {
                let branch = json!({ "branch": "slow" });
                machine
                    .tool("req_create", "prj_1", "create_workspace", branch)
                    .await;
            }
            machine.until_git_waits().await;

            let path = json!({ "path": "notes.txt" });
            machine.tool("req_read", "prj_2", "read_file", path).await;
            let (read, waiting) = machine.answer().await;
            assert_eq!(read["requestId"], "req_read");
            assert_eq!(read["result"]["ok"], true, "{read}");
            assert!(waiting, "the read waited for git");

            machine.let_git_go_on();
            let (created, _) = machine.answer().await;
            assert_eq!(created["requestId"], "req_create");
            assert_eq!(created["result"]["ok"], true, "{created}");
            assert_eq!(created["result"]["value"]["workspace"]["slug"], "slow");
            assert_eq!(
                machine.workspaces()[0].sync_state,
                WorkspaceSyncState::Active
            );
        }
    }

    /// A file that appears while git deletes the folder makes it fail, after it
    /// has forgotten the worktree.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_removed_workspace_says_where_its_folder_still_is() {
        let mut machine = SlowGit::new().await;
        let id = machine.connected(&["old"]).await.remove(0);
        let folder = machine.workspaces().remove(0).git_root;
        git(
            &machine.directory.path().join("repository"),
            &["worktree", "remove", &folder.display().to_string()],
        );
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("saved.txt"), "mine\n").unwrap();

        let nothing = json!({});
        machine
            .tool_in(
                "req_remove",
                "prj_1",
                Some(&id),
                "remove_workspace",
                nothing,
            )
            .await;
        let (removed, _) = machine.answer().await;
        let value = &removed["result"]["value"];
        assert_eq!(value["outcome"], "removed", "{removed}");
        let note = value["note"].as_str().expect("a note");
        assert!(note.contains(&folder.display().to_string()), "{note}");
        assert!(folder.join("saved.txt").exists());

        machine.let_git_go_on();
        let same = json!({ "branch": "old", "reuseExistingBranch": true });
        machine
            .tool("req_again", "prj_1", "create_workspace", same)
            .await;
        let (created, _) = machine.answer().await;
        assert_eq!(created["result"]["ok"], true, "{created}");
        assert_eq!(machine.checkouts(), ["old", "old-2"]);
        assert!(folder.join("saved.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_workspace_being_removed_takes_no_calls_and_keeps_nothing_running() {
        let mut machine = SlowGit::new().await;
        let id = machine.connected(&["old"]).await.remove(0);

        // What `git status` asks for changed files is the script that waits.
        let script = machine.directory.path().join("wait.sh");
        git(
            &machine.directory.path().join("repository"),
            &["config", "core.fsmonitor", &script.display().to_string()],
        );
        let force = json!({ "force": true });
        machine
            .tool_in("req_remove", "prj_1", Some(&id), "remove_workspace", force)
            .await;
        machine.until_git_waits().await;

        // Started after the removal stopped what ran there, before the config
        // says that the workspace is on its way out.
        let sleep = json!({ "command": "sleep 60" });
        machine
            .tool_in("req_start", "prj_1", Some(&id), "start_command", sleep)
            .await;
        let (started, waiting) = machine.answer().await;
        assert_eq!(started["requestId"], "req_start");
        assert_eq!(started["result"]["ok"], true, "{started}");
        assert!(waiting, "the command waited for git");

        machine.let_git_go_on();
        let (removed, _) = machine.answer().await;
        assert_eq!(removed["requestId"], "req_remove");
        assert_eq!(
            removed["result"]["value"]["outcome"], "removed",
            "{removed}"
        );
        assert!(machine.workspaces().is_empty());
        assert!(machine.checkouts().is_empty());
        assert_eq!(machine.gateway.received().len(), 2);
        let process = started["result"]["value"]["processId"].clone();
        let output = json!({ "processId": process });
        machine
            .tool("req_output", "prj_1", "get_command_output", output)
            .await;
        let (output, _) = machine.answer().await;
        assert_eq!(output["result"]["ok"], false, "{output}");
    }

    /// The loop that takes a call also carries every other terminal.
    #[cfg(unix)]
    #[tokio::test]
    async fn taking_the_removal_of_a_workspace_waits_for_no_shell() {
        let mut machine = SlowGit::new().await;
        let id = machine.connected(&["old"]).await.remove(0);
        let root = machine.workspaces().remove(0).git_root;
        let (outgoing, mut incoming) = mpsc::channel(4096);
        machine
            .workspace
            .terminal_open("saves".to_owned(), &root, 80, 24, false, outgoing)
            .await
            .unwrap();
        tokio::spawn(async move { while incoming.recv().await.is_some() {} });
        let file = |name: &str| machine.directory.path().join(name);
        // It ends when it may.
        let line = format!(
            "trap 'while [ ! -e {} ]; do sleep 0.05; done' EXIT; echo > {}\n",
            file("may-end").display(),
            file("ready").display()
        );
        machine
            .workspace
            .terminal_input("saves", line.as_bytes())
            .await
            .unwrap();
        while !file("ready").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let started = std::time::Instant::now();
        // Forced, since the shell has its settings in there.
        let force = json!({ "force": true });
        machine
            .tool_in("req_remove", "prj_1", Some(&id), "remove_workspace", force)
            .await;
        let taken = started.elapsed();
        fs::write(file("may-end"), "").unwrap();
        let (removed, _) = machine.answer().await;
        // Only now, since a panic waits for the shell to end. Whoever waits for
        // it before it may end waits for two seconds.
        assert!(taken < Duration::from_secs(2), "{taken:?}");
        assert_eq!(
            removed["result"]["value"]["outcome"], "removed",
            "{removed}"
        );
        assert!(machine.checkouts().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_call_cancelled_while_it_waits_for_its_turn_never_starts() {
        for dashboard in [false, true] {
            let mut machine = SlowGit::new().await;
            let branch = json!({ "branch": "first" });
            machine
                .tool("req_first", "prj_1", "create_workspace", branch)
                .await;
            machine.until_git_waits().await;
            if dashboard {
                let action = json!({ "action": "workspace_create", "branch": "second" });
                machine.dashboard("req_second", action).await;
            } else {
                let branch = json!({ "branch": "second" });
                machine
                    .tool("req_second", "prj_1", "create_workspace", branch)
                    .await;
            }
            // Long enough for it to be in the queue.
            tokio::time::sleep(Duration::from_millis(50)).await;
            for call in machine.in_flight.lock().await.values() {
                call.cancel.cancel();
            }

            machine.let_git_go_on();
            // The one that had started ends the way it would have.
            let (first, _) = machine.answer().await;
            assert_eq!(first["requestId"], "req_first");
            assert_eq!(first["result"]["ok"], true, "{first}");
            let (second, _) = machine.answer().await;
            assert_eq!(second["requestId"], "req_second");
            assert_eq!(second["result"]["error"]["code"], "CANCELLED", "{second}");
            assert_eq!(machine.checkouts(), ["first"]);
            assert_eq!(machine.workspaces().len(), 1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_call_that_expires_while_it_waits_for_its_turn_never_starts() {
        let mut machine = SlowGit::new().await;
        let ids = machine.connected(&["kept", "stays"]).await;
        let loose = machine.directory.path().join("loose");
        git(
            &machine.directory.path().join("repository"),
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "worktree",
                "add",
                "--quiet",
                "-b",
                "loose",
                &loose.display().to_string(),
            ],
        );
        let branch = json!({ "branch": "first" });
        machine
            .tool("req_first", "prj_1", "create_workspace", branch)
            .await;
        machine.until_git_waits().await;

        let expires = crate::protocol::now_ms() + 1_500;
        machine.expires_at = Some(expires);
        let action = json!({ "action": "workspace_create", "branch": "second" });
        machine.dashboard("req_dashboard", action).await;
        for (id, workspace, tool, arguments) in [
            (
                "req_create",
                None,
                "create_workspace",
                json!({ "branch": "third" }),
            ),
            (
                "req_attach",
                None,
                "attach_workspace",
                json!({ "path": loose }),
            ),
            ("req_list", None, "list_git_workspaces", json!({})),
            ("req_detach", Some(&ids[0]), "detach_workspace", json!({})),
            ("req_remove", Some(&ids[1]), "remove_workspace", json!({})),
        ] {
            let workspace = workspace.map(String::as_str);
            machine
                .tool_in(id, "prj_1", workspace, tool, arguments)
                .await;
        }
        // One that still has time, and one from a gateway that sets none.
        machine.expires_at = Some(expires + 600_000);
        let branch = json!({ "branch": "later" });
        machine
            .tool("req_later", "prj_1", "create_workspace", branch)
            .await;
        machine.expires_at = None;
        let sleep = json!({ "command": "sleep 60" });
        machine
            .tool_in("req_start", "prj_1", Some(&ids[0]), "start_command", sleep)
            .await;
        let (started, _) = machine.answer().await;
        assert_eq!(started["requestId"], "req_start");
        assert_eq!(started["result"]["ok"], true, "{started}");

        // No cancel comes: the deadline is all that says nobody waits.
        while crate::protocol::now_ms() <= expires {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        machine.let_git_go_on();
        let (first, _) = machine.answer().await;
        assert_eq!(first["requestId"], "req_first");
        assert_eq!(first["result"]["ok"], true, "{first}");
        for id in [
            "req_dashboard",
            "req_create",
            "req_attach",
            "req_list",
            "req_detach",
            "req_remove",
        ] {
            let (late, _) = machine.answer().await;
            assert_eq!(late["requestId"], id);
            assert_eq!(
                late["result"]["error"],
                json!({ "code": "TOOL_TIMEOUT", "message": "The call expired before it started." }),
                "{late}"
            );
        }
        let (later, _) = machine.answer().await;
        assert_eq!(later["requestId"], "req_later");
        assert_eq!(later["result"]["ok"], true, "{later}");

        assert_eq!(machine.checkouts(), ["first", "kept", "later", "stays"]);
        let workspaces = machine.workspaces();
        assert_eq!(workspaces.len(), 4);
        assert!(
            workspaces
                .iter()
                .all(|entry| entry.sync_state == WorkspaceSyncState::Active)
        );
        // The detach that did not happen stops nothing.
        assert_eq!(machine.engine.running_processes().await, 1);
        machine.engine.kill_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_nobody_waits_for_any_more_is_not_done_after_a_slow_action() {
        let mut machine = SlowGit::new().await;
        let action = json!({ "action": "branch_create", "name": "slow" });
        machine.dashboard("req_slow", action).await;
        machine.until_git_waits().await;
        let save = |path: &str| json!({ "action": "file_write", "path": path, "content": "x" });
        machine.dashboard("req_cancelled", save("one.txt")).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        machine.in_flight.lock().await["req_cancelled"]
            .cancel
            .cancel();
        let (cancelled, waiting) = machine.answer().await;
        assert_eq!(cancelled["requestId"], "req_cancelled");
        assert_eq!(cancelled["result"]["error"]["code"], "CANCELLED");
        assert!(waiting);

        machine.expires_at = Some(crate::protocol::now_ms() + 100);
        machine.dashboard("req_expired", save("two.txt")).await;
        machine.expires_at = None;
        machine.dashboard("req_later", save("three.txt")).await;
        let (expired, waiting) = machine.answer().await;
        assert_eq!(expired["requestId"], "req_expired");
        assert_eq!(expired["result"]["error"]["code"], "TOOL_TIMEOUT");
        assert!(waiting);

        machine.let_git_go_on();
        for id in ["req_slow", "req_later"] {
            let (answer, _) = machine.answer().await;
            assert_eq!(answer["requestId"], id);
            assert_eq!(answer["result"]["ok"], true, "{answer}");
        }
        let there = ["one.txt", "two.txt", "three.txt"].map(|name| {
            machine
                .directory
                .path()
                .join("repository")
                .join(name)
                .exists()
        });
        assert_eq!(there, [false, false, true]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_detached_workspace_keeps_nothing_running() {
        let mut machine = SlowGit::new().await;
        let ids = machine.connected(&["old", "shared"]).await;
        // A directory can be a workspace and a project of its own.
        let shared = machine.workspaces()[1].root.clone();
        let mut config = ConfigStore::load_from(machine.config_path.clone()).unwrap();
        config.upsert_project(ProjectEntry::directory(
            "prj_3".to_owned(),
            "shared".to_owned(),
            "shared".to_owned(),
            shared,
        ));
        config.save().unwrap();
        let branch = json!({ "branch": "slow" });
        machine
            .tool("req_slow", "prj_1", "create_workspace", branch)
            .await;
        machine.until_git_waits().await;
        for (id, workspace) in [("req_old", &ids[0]), ("req_shared", &ids[1])] {
            machine
                .tool_in(id, "prj_1", Some(workspace), "detach_workspace", json!({}))
                .await;
        }

        // Started while the detaches wait for their turn.
        let sleep = json!({ "command": "sleep 60" });
        for (id, project, workspace) in [
            ("req_start", "prj_1", Some(ids[0].as_str())),
            ("req_other", "prj_2", None),
            ("req_same_place", "prj_3", None),
        ] {
            machine
                .tool_in(id, project, workspace, "start_command", sleep.clone())
                .await;
            let (started, waiting) = machine.answer().await;
            assert_eq!(started["requestId"], id);
            assert_eq!(started["result"]["ok"], true, "{started}");
            assert!(waiting, "the command waited for git");
        }
        machine
            .tool_in("req_run", "prj_1", Some(&ids[0]), "run_command", sleep)
            .await;
        assert_eq!(machine.engine.running_processes().await, 3);

        machine.let_git_go_on();
        let mut answers = HashMap::new();
        for _ in 0..4 {
            let (answer, _) = machine.answer().await;
            let id = answer["requestId"].as_str().unwrap().to_owned();
            answers.insert(id, answer["result"].clone());
        }
        assert_eq!(answers["req_slow"]["ok"], true, "{answers:?}");
        for id in ["req_old", "req_shared"] {
            assert_eq!(answers[id]["value"]["outcome"], "detached", "{answers:?}");
        }
        assert_eq!(
            answers["req_run"]["error"]["code"], "CANCELLED",
            "{answers:?}"
        );
        // What the two other projects started goes on.
        assert_eq!(machine.engine.running_processes().await, 2);
        let echo = json!({ "command": "echo" });
        machine
            .tool_in("req_after", "prj_1", Some(&ids[0]), "run_command", echo)
            .await;
        let (after, _) = machine.answer().await;
        assert_eq!(
            after["result"]["error"]["code"], "WORKSPACE_UNAVAILABLE",
            "{after}"
        );
        machine.engine.kill_all().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_second_workspace_for_the_same_branch_waits_and_is_refused() {
        let mut machine = SlowGit::new().await;
        let branch = json!({ "branch": "same" });
        machine
            .tool("req_first", "prj_1", "create_workspace", branch.clone())
            .await;
        machine.until_git_waits().await;
        // A connection that ends forgets its calls; the next one asks again.
        super::cancel_all(&machine.in_flight).await;
        machine
            .tool("req_again", "prj_1", "create_workspace", branch)
            .await;
        machine.let_git_go_on();

        let (first, _) = machine.answer().await;
        assert_eq!(first["requestId"], "req_first");
        assert_eq!(first["result"]["ok"], true, "{first}");
        let (again, _) = machine.answer().await;
        assert_eq!(
            again["result"]["error"]["message"],
            "Workspace same is already connected to repository."
        );
        assert_eq!(machine.checkouts(), ["same"]);
        assert_eq!(machine.workspaces().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_process_does_not_end_before_a_checkout_is_written_down() {
        let machine = SlowGit::new().await;
        for branch in ["first", "second"] {
            machine
                .tool(
                    branch,
                    "prj_1",
                    "create_workspace",
                    json!({ "branch": branch }),
                )
                .await;
            machine.until_git_waits().await;
        }

        let settled = machine.lifecycle.settle(&machine.in_flight);
        tokio::pin!(settled);
        tokio::time::timeout(Duration::from_millis(200), &mut settled)
            .await
            .expect_err("git is still at work");
        assert!(machine.workspaces().is_empty());

        machine.let_git_go_on();
        tokio::time::timeout(Duration::from_secs(20), settled)
            .await
            .expect("settled");
        // Written down, and the one behind it was never started.
        assert_eq!(machine.workspaces().len(), 1);
        assert_eq!(machine.workspaces()[0].slug, "first");
        assert_eq!(machine.checkouts(), ["first"]);
    }

    #[test]
    fn rejects_an_oversized_tool_result_before_it_reaches_the_socket() {
        let frame = result_frame(
            "req_test",
            0,
            Ok(json!({ "content": "x".repeat(MAX_RESULT_BYTES) })),
        );
        assert_eq!(frame["result"]["ok"], false);
        assert_eq!(frame["result"]["error"]["code"], "TOOL_FAILED");
    }

    #[test]
    fn relay_accepts_a_single_frame_at_the_message_limit() {
        use std::io::Cursor;
        use tokio_tungstenite::tungstenite::protocol::{Role, WebSocket};

        let payload = vec![b'x'; MAX_SOCKET_MESSAGE_BYTES];
        let mut wire = Vec::with_capacity(payload.len() + 10);
        wire.push(0x81); // FIN + text
        wire.push(127); // 64-bit payload length follows
        wire.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        wire.extend_from_slice(&payload);

        let mut socket = WebSocket::from_raw_socket(
            Cursor::new(wire),
            Role::Client,
            Some(relay_websocket_config()),
        );
        let message = socket.read().expect("message at the configured limit");
        assert_eq!(message.into_data().len(), MAX_SOCKET_MESSAGE_BYTES);
    }

    #[test]
    fn explains_a_rejected_relay_handshake_instead_of_hiding_it_in_retries() {
        let message = handshake_rejection(
            403,
            Some(br#"{"error":"insufficient_scope","requiredScopes":["executor:connect"]}"#),
        );

        assert_eq!(
            message,
            "Relay rejected the connection (403): insufficient_scope; required scopes: executor:connect"
        );
    }

    #[test]
    fn reports_keep_awake_state_without_breaking_json_streams() {
        assert_eq!(
            awake_event(true, None),
            json!({ "active": true, "system": true, "display": true })
        );
        assert_eq!(
            awake_event(false, Some("not supported")),
            json!({
                "active": false,
                "system": false,
                "display": false,
                "reason": "not supported",
            })
        );
    }

    #[test]
    fn restricts_plaintext_gateway_connections_to_local_development() {
        assert!(validate_gateway_url("http://127.0.0.1:8787", false).is_ok());
        assert!(validate_gateway_url("http://[::1]:8787", false).is_ok());
        assert!(validate_gateway_url("http://gateway.example", false).is_err());
        assert!(validate_gateway_url("http://127.0.0.1:8787", true).is_ok());
        assert!(validate_gateway_url("wss://gateway.example", true).is_err());
        assert!(validate_gateway_url("https://gateway.example", true).is_ok());
        assert!(validate_gateway_url("https://user:pass@gateway.example", true).is_err());
    }

    #[test]
    fn resolves_only_the_active_workspace_with_the_matching_stable_identity() {
        let directory = tempdir().unwrap();
        let main = directory.path().join("main");
        let feature = directory.path().join("feature");
        let pending = directory.path().join("pending");
        fs::create_dir_all(&main).unwrap();
        fs::create_dir_all(&feature).unwrap();
        fs::create_dir_all(&pending).unwrap();
        let config_path = directory.path().join("config.json");
        let mut config = ConfigStore::load_from(config_path.clone()).unwrap();
        config.upsert_project(ProjectEntry {
            id: "prj_1".to_owned(),
            slug: "project".to_owned(),
            name: "Project".to_owned(),
            root: main.clone(),
            repo_url: None,
            default_branch: None,
        });
        for (id, slug, root, sync_state) in [
            (
                "wsp_active",
                "feature",
                feature.clone(),
                WorkspaceSyncState::Active,
            ),
            (
                "wsp_pending",
                "pending",
                pending,
                WorkspaceSyncState::PendingUpsert,
            ),
        ] {
            config.upsert_workspace(WorkspaceEntry {
                id: id.to_owned(),
                project_id: "prj_1".to_owned(),
                slug: slug.to_owned(),
                name: slug.to_owned(),
                branch: Some(slug.to_owned()),
                git_root: main.clone(),
                root,
                managed: true,
                sync_state,
            });
        }
        config.save().unwrap();

        let resolved =
            resolve_target(&config_path, "prj_1", Some("wsp_active"), Some("feature")).unwrap();
        assert_eq!(resolved.root, fs::canonicalize(feature).unwrap());
        assert_eq!(resolved.workspace_id.as_deref(), Some("wsp_active"));
        assert_eq!(resolved.workspace_slug.as_deref(), Some("feature"));

        for (id, slug) in [
            ("wsp_active", Some("renamed")),
            ("wsp_pending", Some("pending")),
            ("wsp_missing", None),
        ] {
            let error = resolve_target(&config_path, "prj_1", Some(id), slug).unwrap_err();
            assert_eq!(error.code, ErrorCode::WorkspaceUnavailable);
        }
    }
}
