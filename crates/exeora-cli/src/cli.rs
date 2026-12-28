use crate::{
    CLI_VERSION,
    api::{ApiClient, DeviceView, ProjectRegistration, ProjectView, ToolCallView, WorkspaceView},
    auth::{
        AuthManager, clear_credentials, discover_client, load_credentials, using_file_fallback,
    },
    cloud::commands::{confirm, done, finish, wait_ready},
    config::{ConfigStore, DEFAULT_GATEWAY, ProjectEntry, WorkspaceEntry, WorkspaceSyncState},
    connection::connect_forever,
    git_credential::GitCredentialArgs,
    policy::{LocalCommandPolicy, POLICY_FILENAME, PolicyMode, render_policy_toml},
    projects::{
        self, Listing, ProjectCommand, ROOT_SELECTOR, can_ask, find_location, offline_notice,
    },
    repo::{
        checkout_root, current_branch_of, default_branch_of, https_repository_url, origin_of,
        repository_key,
    },
    workspaces,
};
use anyhow::{Context, Result, anyhow, bail};
use clap::{ArgAction, Args, Parser, Subcommand};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use url::Url;

#[derive(Debug, Parser)]
#[command(name = "exeora", version = CLI_VERSION, disable_version_flag = true, arg_required_else_help = true, about = "Connect AI agents to the development environment on this machine, wherever it runs.")]
pub struct Cli {
    #[arg(short = 'v', long = "version", action = ArgAction::Version, help = "Print version")]
    version: Option<bool>,
    #[arg(
        long,
        global = true,
        help = "Print machine-readable output instead of drawing on the terminal"
    )]
    pub json: bool,
    #[command(subcommand)]
    pub command: Commands,
}

impl Cli {
    /// Whether this is the `connect` of a person's own machine. In a cloud
    /// machine the service is started again when it ends, and what the scripts
    /// of a project left running is meant to stay.
    pub fn serves_this_machine(&self) -> bool {
        self.serves_a_person(crate::cloud::enabled_by_env())
    }

    fn serves_a_person(&self, cloud: bool) -> bool {
        matches!(&self.command, Commands::Connect(args) if !args.cloud && !cloud)
    }
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    #[command(about = "Sign in to Exeora")]
    Login(GatewayChoice),
    #[command(about = "Forget the stored session on this machine")]
    Logout,
    #[command(about = "Show or change the Exeora this machine talks to")]
    Gateway {
        #[command(subcommand)]
        command: Option<GatewayCommand>,
    },
    #[command(
        visible_alias = "machine",
        about = "Manage your machines, this one and the ones Exeora Cloud runs"
    )]
    Device {
        #[command(subcommand)]
        command: DeviceCommand,
    },
    #[command(about = "Manage projects and the places they live")]
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    #[command(about = "Manage the Git workspaces of your projects, wherever they are")]
    Workspace {
        #[command(subcommand)]
        command: WorkspaceCommand,
    },
    #[command(about = "Show or change local Exeora settings")]
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    #[command(
        about = "Sign in, register this machine if needed, and keep it awake to serve registered projects"
    )]
    Connect(ConnectArgs),
    #[command(about = "Show this machine's registration and projects")]
    Status,
    #[command(about = "Use your ChatGPT plan on this machine")]
    Chatgpt {
        #[command(subcommand)]
        command: ChatgptCommand,
    },
    #[command(about = "Show recent tool calls: what ran, who asked and how it ended")]
    Logs(LogsArgs),
    #[command(about = "Write an exeora.toml restricting what agents may do in a directory")]
    Init(InitArgs),
    #[command(
        about = "Print the Exeora coding-agent prompt, for a client that cannot fetch it itself"
    )]
    Prompt {
        #[arg(short, long)]
        account: bool,
    },
    #[command(about = "Reconcile this machine's registration and projects with the dashboard")]
    Sync,
    #[command(about = "Upgrade this native installation to the latest Exeora CLI")]
    Upgrade,
    // Kept so scripts written for 0.17.0 go on working. Everything it does
    // is now said with `project` and `workspace` and `--on cloud`.
    #[command(
        hide = true,
        about = "Manage Exeora Cloud: repositories on machines Exeora runs for you"
    )]
    Cloud {
        #[command(subcommand)]
        command: crate::cloud::commands::CloudCommand,
    },
    // Run by git, not by a person: see `git_credential.rs`.
    #[command(
        name = "git-credential",
        hide = true,
        about = "Answer git with a short-lived credential for a project's repository"
    )]
    GitCredential(GitCredentialArgs),
    // Run by the `gh` of an instance, not by a person: see `gh.rs`.
    #[command(
        name = "gh-shim",
        hide = true,
        about = "Run the GitHub CLI signed in as the person this instance belongs to"
    )]
    GhShim(crate::gh::GhShimArgs),
    // For a shell on an instance: see `cloud/hooks/command.rs`.
    #[command(
        name = "cloud-hook",
        hide = true,
        about = "Show or run the scripts of the project on this instance"
    )]
    CloudHook {
        #[command(subcommand)]
        command: crate::cloud::hooks::command::HookCommand,
    },
}

#[derive(Debug, Args)]
pub struct GatewayChoice {
    #[arg(
        short = 'g',
        long,
        help = "Sign in to this Exeora instead, and remember it"
    )]
    gateway: Option<String>,
    #[arg(short = 'y', long, help = "Do not ask before switching gateway")]
    yes: bool,
    #[arg(
        long,
        help = "Sign in with a code shown in the terminal, for machines without a browser"
    )]
    code: bool,
}

#[derive(Debug, Subcommand)]
pub enum GatewayCommand {
    #[command(about = "Talk to a different Exeora, forgetting what belongs to this one")]
    Use {
        url: String,
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        force: bool,
    },
    #[command(about = "Go back to https://exeora.dev")]
    Reset {
        #[arg(short = 'y', long)]
        yes: bool,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum DeviceCommand {
    #[command(about = "Register this machine so it can serve tool calls")]
    Register {
        #[arg(short, long)]
        name: Option<String>,
    },
    #[command(about = "List your machines and the ones Exeora Cloud runs for you")]
    List,
}

#[derive(Debug, Subcommand)]
pub enum ChatgptCommand {
    #[command(about = "Sign in to ChatGPT on this machine")]
    Login {
        #[arg(long, help = "Print the sign-in URL instead of opening a browser")]
        no_browser: bool,
        #[arg(long, help = "Ask ChatGPT to allow plan usage again")]
        enable_plan: bool,
    },
    #[command(about = "Show the ChatGPT sign-in state on this machine")]
    Status,
    #[command(about = "List models available through the ChatGPT plan")]
    Models,
    #[command(about = "Sign out of ChatGPT on this machine")]
    Logout,
}

#[derive(Debug, Subcommand)]
pub enum WorkspaceCommand {
    #[command(
        about = "Create a Git workspace of a project, on this machine or wherever --on says",
        long_about = "Create a Git workspace of a project.\n\nWithout --on, or with --on naming this machine, the workspace is a Git worktree here; a project this machine is a location of and holds no copy of yet is cloned first. With --on naming another location the workspace is made there: a worktree on that machine, or a machine of its own on Exeora Cloud."
    )]
    Create {
        branch: String,
        #[arg(long = "from")]
        from_ref: Option<String>,
        #[arg(long)]
        #[arg(conflicts_with = "from_ref")]
        reuse_existing_branch: bool,
        #[arg(short, long)]
        project: Option<String>,
        #[arg(
            long = "on",
            value_name = "MACHINE|cloud",
            help = "The location to create it in; this machine by default"
        )]
        on: Option<String>,
        #[arg(short, long)]
        name: Option<String>,
        #[arg(short, long)]
        slug: Option<String>,
        #[arg(long, conflicts_with = "on")]
        path: Option<PathBuf>,
    },
    #[command(about = "Connect an existing Git workspace to an Exeora project")]
    Attach {
        path: PathBuf,
        #[arg(short, long)]
        project: Option<String>,
        #[arg(short, long)]
        name: Option<String>,
        #[arg(short, long)]
        slug: Option<String>,
    },
    #[command(about = "List the workspaces of your projects and where each one lives")]
    List {
        #[arg(short, long, conflicts_with = "all")]
        project: Option<String>,
        #[arg(
            long,
            help = "Every project, not only the one of the current directory"
        )]
        all: bool,
        #[arg(
            long,
            help = "With --json, also print the project root of each location that holds a copy"
        )]
        roots: bool,
    },
    #[command(about = "Disconnect a workspace from Exeora without deleting it")]
    Detach { selector: String },
    #[command(
        about = "Disconnect and remove a Git workspace, or take down its machine on Exeora Cloud"
    )]
    Remove {
        selector: String,
        #[arg(
            short,
            long,
            help = "The project, when several have a workspace by that name"
        )]
        project: Option<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        delete_branch: bool,
        #[arg(
            short = 'y',
            long,
            help = "Do not ask before taking down a machine on Exeora Cloud"
        )]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    Get { key: String },
    Set { key: String, value: PathBuf },
    Unset { key: String },
}

#[derive(Debug, Args)]
pub struct ConnectArgs {
    #[arg(short, long)]
    name: Option<String>,
    #[arg(long)]
    reset: bool,
    #[arg(short = 'g', long)]
    gateway: Option<String>,
    #[arg(short = 'y', long)]
    yes: bool,
    #[arg(
        long,
        help = "Sign in with a code shown in the terminal, for machines without a browser"
    )]
    code: bool,
    #[arg(
        long,
        conflicts_with_all = ["name", "reset", "gateway", "yes", "code"],
        help = "Run as the service inside an Exeora Cloud machine, with the token and config it was set up with"
    )]
    cloud: bool,
}

#[derive(Debug, Args)]
pub struct LogsArgs {
    #[arg(short = 'n', long, default_value_t = 30)]
    limit: usize,
    #[arg(short, long)]
    project: Option<String>,
    #[arg(short, long)]
    workspace: Option<String>,
    #[arg(short, long)]
    client: Option<String>,
    #[arg(long)]
    failed: bool,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    path: Option<PathBuf>,
    #[arg(short, long)]
    mode: Option<String>,
    #[arg(short, long)]
    allow: Option<String>,
    #[arg(short, long)]
    deny: Option<String>,
    #[arg(short, long)]
    tools: Option<String>,
    #[arg(short = 'y', long)]
    yes: bool,
    #[arg(short, long)]
    force: bool,
}

pub async fn run(cli: Cli) -> Result<()> {
    if matches!(&cli.command, Commands::Upgrade) {
        return crate::upgrade::run(cli.json).await;
    }
    // Before anything that could fail: git runs this one, and a helper that
    // exits with an error gets in the way of the helpers after it.
    if let Commands::GitCredential(args) = cli.command {
        crate::git_credential::run(args).await;
        return Ok(());
    }
    // Before the config is read: `gh` has to run whatever state this
    // machine is in, and exits with what the real one exits with.
    if let Commands::GhShim(args) = cli.command {
        let code = crate::gh::run(args).await;
        std::process::exit(code);
    }
    // Needs no session: it reads and writes files of this machine.
    if let Commands::CloudHook { command } = cli.command {
        return crate::cloud::hooks::command::run(command).await;
    }
    let mut config = ConfigStore::load()?;
    if let Commands::Chatgpt { command } = &cli.command {
        let local = chatgpt_local_mode(
            crate::cloud::enabled_by_env(),
            env::var_os("EXEORA_MACHINE_TOKEN_FILE").is_some(),
        );
        return chatgpt_command(&config, command, cli.json, local).await;
    }
    // A cloud machine has no session, no browser and no registration to do:
    // it reads what the bootstrap wrote and dials the relay.
    if let Commands::Connect(args) = &cli.command
        && (args.cloud || crate::cloud::enabled_by_env())
    {
        return crate::cloud::connect(config, cli.json).await;
    }
    if let Commands::Config { command } = &cli.command {
        return config_command(&mut config, command, cli.json);
    }
    if let Commands::Gateway { command } = &cli.command {
        return gateway_command(&mut config, command, cli.json).await;
    }
    if let Commands::Prompt { account } = cli.command {
        return prompt_command(account, cli.json);
    }
    if let Commands::Init(args) = cli.command {
        return init_command(args, cli.json);
    }

    let mut choice = None;
    match &cli.command {
        Commands::Login(value) => {
            choice = value.gateway.clone().map(|gateway| (gateway, value.yes))
        }
        Commands::Connect(value) => {
            choice = value.gateway.clone().map(|gateway| (gateway, value.yes))
        }
        _ => {}
    }
    if let Some((gateway, yes)) = choice
        && !switch_gateway(&mut config, &gateway, yes, false, cli.json).await?
    {
        return Ok(());
    }

    let http = reqwest::Client::builder()
        .user_agent(format!("exeora/{CLI_VERSION}"))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let gateway = config.gateway_url();
    let auth = Arc::new(AuthManager::new(gateway.clone(), http.clone()));
    let api = ApiClient::new(&gateway, http, auth.clone())?;

    match cli.command {
        Commands::Login(args) => login_command(&api, auth, &config, args.code).await,
        Commands::Logout => {
            clear_credentials()?;
            auth.forget_access_token().await;
            println!(
                "Signed out of {}. The device is still registered; revoke it in the dashboard.",
                config.gateway_url()
            );
            Ok(())
        }
        Commands::Device { command } => device_command(&mut config, &api, command, cli.json).await,
        Commands::Project { command } => projects::run(&mut config, &api, command, cli.json).await,
        Commands::Workspace { command } => {
            workspace_command(&mut config, &api, command, cli.json).await
        }
        Commands::Connect(args) => connect_command(&mut config, &api, auth, args, cli.json).await,
        Commands::Cloud { command } => crate::cloud::commands::run(&api, command, cli.json).await,
        Commands::Status => status_command(&config, &api, cli.json).await,
        Commands::Chatgpt { .. } => unreachable!(),
        Commands::Logs(args) => logs_command(&api, args, cli.json).await,
        Commands::Sync => sync_command(&mut config, &api).await,
        Commands::Gateway { .. }
        | Commands::Config { .. }
        | Commands::Prompt { .. }
        | Commands::Init(_)
        | Commands::GitCredential(_)
        | Commands::GhShim(_)
        | Commands::CloudHook { .. }
        | Commands::Upgrade => unreachable!(),
    }
}

/// A folder this machine keeps things in, which is every setting there is.
#[derive(Clone, Copy)]
enum Setting {
    WorkspaceRoot,
    ProjectsRoot,
}

impl Setting {
    const NAMES: &str = "workspace-root, projects-root";

    fn named(key: &str) -> Result<Self> {
        match key {
            "workspace-root" => Ok(Self::WorkspaceRoot),
            "projects-root" => Ok(Self::ProjectsRoot),
            _ => bail!("Unknown setting {key}. Available settings: {}", Self::NAMES),
        }
    }

    fn value(self, config: &ConfigStore) -> Result<PathBuf> {
        match self {
            Self::WorkspaceRoot => config.workspace_root(),
            Self::ProjectsRoot => config.projects_root(),
        }
    }

    fn source(self, config: &ConfigStore) -> &'static str {
        match self {
            Self::WorkspaceRoot => config.workspace_root_source(),
            Self::ProjectsRoot => config.projects_root_source(),
        }
    }

    fn store(self, config: &mut ConfigStore, value: Option<PathBuf>) {
        match self {
            Self::WorkspaceRoot => config.data_mut().workspace_root = value,
            Self::ProjectsRoot => config.data_mut().projects_root = value,
        }
    }
}

fn config_command(
    config: &mut ConfigStore,
    command: &ConfigCommand,
    json_output: bool,
) -> Result<()> {
    match command {
        ConfigCommand::Get { key } => {
            let setting = Setting::named(key)?;
            let value = setting.value(config)?;
            if json_output {
                emit(json!({ "key": key, "value": value, "source": setting.source(config) }))
            } else {
                println!("{}", value.display());
                Ok(())
            }
        }
        ConfigCommand::Set { key, value } => {
            let setting = Setting::named(key)?;
            let value = if value.is_absolute() {
                value.clone()
            } else {
                env::current_dir()?.join(value)
            };
            setting.store(config, Some(value.clone()));
            config.save()?;
            if json_output {
                emit(json!({ "key": key, "value": value }))
            } else {
                println!("Set {key} to {}.", value.display());
                Ok(())
            }
        }
        ConfigCommand::Unset { key } => {
            let setting = Setting::named(key)?;
            setting.store(config, None);
            config.save()?;
            if json_output {
                emit(
                    json!({ "key": key, "value": setting.value(config)?, "source": setting.source(config) }),
                )
            } else {
                println!("Unset {key}.");
                Ok(())
            }
        }
    }
}

async fn workspace_command(
    config: &mut ConfigStore,
    api: &ApiClient,
    command: WorkspaceCommand,
    json_output: bool,
) -> Result<()> {
    match command {
        WorkspaceCommand::Create {
            branch,
            from_ref,
            reuse_existing_branch,
            project,
            on,
            name,
            slug,
            path,
        } => {
            if let Some(on) = on.as_deref()
                && let Some((remote, place)) =
                    another_location(config, api, project.as_deref(), on).await?
            {
                return create_workspace_elsewhere(
                    api,
                    &remote,
                    &place,
                    json!({
                        "branch": branch,
                        "from": from_ref,
                        "reuseExistingBranch": reuse_existing_branch,
                        "name": name,
                        "slug": slug,
                    }),
                    json_output,
                )
                .await;
            }
            let project =
                projects::local_project(config, api, project.as_deref(), json_output).await?;
            let entry = workspaces::create(
                config,
                &project,
                workspaces::CreateWorkspace {
                    branch,
                    from: from_ref,
                    reuse_existing_branch,
                    name,
                    slug,
                    path,
                    source: None,
                },
            )?;
            persist_workspace(config, api, entry, json_output).await
        }
        WorkspaceCommand::Attach {
            path,
            project,
            name,
            slug,
        } => {
            let project = workspaces::resolve_project(config, project.as_deref())?;
            let entry = workspaces::attach(config, &project, &path, name, slug)?;
            persist_workspace(config, api, entry, json_output).await
        }
        WorkspaceCommand::List {
            project,
            all,
            roots,
        } => list_workspaces(config, api, project.as_deref(), all, roots, json_output).await,
        WorkspaceCommand::Detach { selector } => {
            let entry = find_workspace(config, &selector, None)?;
            let outcome = workspaces::detach(config, api, entry, async {}).await?;
            if json_output {
                emit(json!({
                    "workspace": outcome.entry,
                    "outcome": outcome.outcome
                }))
            } else {
                println!(
                    "Detached {}.{}",
                    outcome.entry.slug,
                    if outcome.outcome == "detached" {
                        " The Git workspace was not changed."
                    } else {
                        " Gateway deletion is pending; run `exeora sync`."
                    }
                );
                Ok(())
            }
        }
        WorkspaceCommand::Remove {
            selector,
            project,
            force,
            delete_branch,
            yes,
        } => {
            let entry = match find_workspace(config, &selector, project.as_deref()) {
                Ok(entry) => entry,
                // Not on this machine. It may be one Exeora Cloud runs.
                Err(missing) => {
                    return remove_workspace_elsewhere(
                        api,
                        &selector,
                        project.as_deref(),
                        yes,
                        json_output,
                        missing,
                    )
                    .await;
                }
            };
            let project = config
                .data()
                .projects
                .iter()
                .find(|project| project.id == entry.project_id)
                .cloned()
                .context("The parent project is no longer registered")?;
            let outcome =
                workspaces::remove(config, api, &project, entry, force, delete_branch).await?;
            if json_output {
                let mut value = json!({
                    "workspace": outcome.entry,
                    "outcome": outcome.outcome,
                    "branchDeleted": outcome.branch_deleted
                });
                if let Some(note) = &outcome.note {
                    value["note"] = json!(note);
                }
                emit(value)
            } else {
                println!(
                    "Removed {}.{}",
                    outcome.entry.slug,
                    if outcome.outcome == "removed" {
                        ""
                    } else {
                        " Gateway deletion is pending; run `exeora sync`."
                    }
                );
                if let Some(note) = &outcome.note {
                    println!("{note}");
                }
                Ok(())
            }
        }
    }
}

async fn persist_workspace(
    config: &mut ConfigStore,
    api: &ApiClient,
    entry: WorkspaceEntry,
    json_output: bool,
) -> Result<()> {
    let outcome = workspaces::persist(config, api, entry).await?;
    if json_output {
        let mut value = json!({
            "workspace": outcome.entry,
            "outcome": outcome.outcome
        });
        if let Some(problem) = &outcome.problem {
            value["problem"] = json!(problem);
        }
        emit(value)
    } else {
        println!(
            "Connected {} at {}.{}",
            outcome.entry.slug,
            outcome.entry.root.display(),
            match (&outcome.problem, outcome.outcome) {
                (Some(problem), _) => format!(" The gateway did not take it. {problem}"),
                (None, "active") => String::new(),
                (None, _) => " Gateway sync is pending; run `exeora sync`.".to_owned(),
            }
        );
        Ok(())
    }
}

fn find_workspace(
    config: &ConfigStore,
    selector: &str,
    project: Option<&str>,
) -> Result<WorkspaceEntry> {
    if let Some(entry) = config
        .data()
        .workspaces
        .iter()
        .find(|entry| entry.id == selector)
    {
        return Ok(entry.clone());
    }
    let project_id = project.and_then(|project| {
        config
            .data()
            .projects
            .iter()
            .find(|entry| entry.id == project || entry.slug.eq_ignore_ascii_case(project))
            .map(|entry| entry.id.as_str())
    });
    let matches: Vec<_> = config
        .data()
        .workspaces
        .iter()
        .filter(|entry| entry.slug.eq_ignore_ascii_case(selector))
        .filter(|entry| project.is_none() || project_id == Some(entry.project_id.as_str()))
        .cloned()
        .collect();
    match matches.as_slice() {
        [] => Err(anyhow!("No workspace called {selector} on this machine.")),
        [entry] => Ok(entry.clone()),
        _ => bail!(
            "Several projects have a workspace called {selector}. Pass --project, or use its ID from `exeora workspace list --all`."
        ),
    }
}

/// The project and the location `--on` names, when that is somewhere other
/// than this machine. None when it is this machine after all, by whichever
/// of its names.
async fn another_location(
    config: &ConfigStore,
    api: &ApiClient,
    project: Option<&str>,
    on: &str,
) -> Result<Option<(ProjectView, String)>> {
    if projects::names_this_machine(config, on) {
        return Ok(None);
    }
    let selector = match project {
        Some(project) => project.to_owned(),
        None => workspaces::resolve_project(config, None)?.id,
    };
    let remote = projects::find_project(api, &selector).await?;
    let place = match find_location(config, &remote.locations, on) {
        Some(location)
            if location.device_id.is_some() && location.device_id == config.data().device_id =>
        {
            return Ok(None);
        }
        Some(location) => location.slug.clone(),
        // Every project with a repository can be put on Exeora Cloud, and
        // asking for a workspace there is what puts it. One that lives
        // nowhere is given its place that way too.
        None if on.trim().eq_ignore_ascii_case("cloud") => "cloud".to_owned(),
        None => return Err(projects::not_a_location(&remote, on)),
    };
    Ok(Some((remote, place)))
}

/// Asks the gateway for a workspace in another location: a worktree on that
/// machine, which answers when it is made, or a machine of its own on Exeora
/// Cloud, which is waited for.
async fn create_workspace_elsewhere(
    api: &ApiClient,
    project: &ProjectView,
    place: &str,
    mut body: Value,
    json_output: bool,
) -> Result<()> {
    if let Some(fields) = body.as_object_mut() {
        fields.retain(|_, value| !value.is_null() && *value != json!(false));
        fields.insert("where".to_owned(), json!(place));
    }
    let answer = api.create_workspace_at(&project.id, body).await?;
    let text = |pointer: &str| answer.pointer(pointer).and_then(Value::as_str);
    if text("/status") == Some("creating") {
        let device_id =
            text("/deviceId").context("The gateway did not say which machine it is making")?;
        let slug = text("/slug").unwrap_or("workspace").to_owned();
        if !json_output {
            println!("Creating {}/{slug} on a new machine…", project.slug);
        }
        let machine = wait_ready(api, device_id, json_output).await?;
        return finish(json_output, "workspace", &slug, &machine);
    }
    if json_output {
        return emit(answer);
    }
    println!(
        "Created {} on {} at {}.",
        text("/workspace/slug").unwrap_or("the workspace"),
        text("/where").unwrap_or(place),
        text("/workspace/localPath").unwrap_or("its workspace folder")
    );
    Ok(())
}

/// The projects a listing is about: the one named, every one, or the one the
/// current directory is in. Every one too when the directory is in none.
fn listed_projects<'a>(
    config: &ConfigStore,
    remote: &'a [ProjectView],
    project: Option<&str>,
    all: bool,
) -> Result<Vec<&'a ProjectView>> {
    if let Some(selector) = project {
        let found = remote
            .iter()
            .find(|entry| entry.id == selector || entry.slug.eq_ignore_ascii_case(selector))
            .ok_or_else(|| anyhow!("No project called {selector}. See `exeora project list`."))?;
        return Ok(vec![found]);
    }
    if !all
        && let Ok(local) = workspaces::resolve_project(config, None)
        && let Some(found) = remote.iter().find(|entry| entry.id == local.id)
    {
        return Ok(vec![found]);
    }
    Ok(remote.iter().collect())
}

fn workspace_place(config: &ConfigStore, workspace: &WorkspaceView) -> String {
    let here = workspace.device_id.is_some() && workspace.device_id == config.data().device_id;
    let name = if workspace.cloud {
        "Exeora Cloud".to_owned()
    } else {
        workspace
            .machine
            .clone()
            .unwrap_or_else(|| "unknown machine".to_owned())
    };
    if here {
        format!("{name} (this machine)")
    } else {
        name
    }
}

fn sync_mark(state: Option<WorkspaceSyncState>) -> String {
    match state {
        None | Some(WorkspaceSyncState::Active) => String::new(),
        Some(state) => format!("  [{}]", format!("{state:?}").to_lowercase()),
    }
}

/// One line of a workspace listing, whether it is a workspace or a root.
fn workspace_line(
    selector: &str,
    project: &str,
    place: &str,
    branch: Option<&str>,
    state: Option<WorkspaceSyncState>,
) -> String {
    format!(
        "{selector:<24} {project:<18} {place:<32} {}{}",
        branch.unwrap_or("-"),
        sync_mark(state)
    )
}

/// The project root in one location, as a row of the workspace listing.
///
/// A root is not a workspace the gateway keeps a record of, so it has no id
/// and nothing to synchronize. It is what `selector` names: `main` in the
/// default location and `main@<location>` anywhere else. The keys 0.17.0
/// printed for a workspace are all there, so a script that reads every row
/// finds them; `gitRoot` and `root` are the directory when it is on this
/// machine and null when it is not, since a path on another machine is
/// nothing a script here could open.
fn root_row(
    project_id: &str,
    project_slug: &str,
    selector: &str,
    location: &Value,
    here: Option<&Path>,
    branch: Option<&str>,
) -> Value {
    json!({
        "kind": "root",
        "selector": selector,
        "id": null,
        "projectId": project_id,
        "slug": selector,
        "name": ROOT_SELECTOR,
        "branch": branch,
        "gitRoot": here,
        "root": here,
        "localPath": location["localPath"],
        "managed": false,
        "syncState": null,
        "deviceId": location["deviceId"],
        "machine": location["name"],
        "location": location["slug"],
        "cloud": location["kind"] == "cloud",
        "default": selector == ROOT_SELECTOR,
        "projectSlug": project_slug,
        "thisMachine": here.is_some(),
    })
}

/// A workspace this machine holds, with the keys 0.17.0 printed for it and
/// the ones the gateway lists it by.
fn local_workspace_row(config: &ConfigStore, entry: &WorkspaceEntry, project_slug: &str) -> Value {
    let data = config.data();
    json!({
        "kind": "workspace",
        "selector": entry.slug,
        "id": entry.id,
        "projectId": entry.project_id,
        "slug": entry.slug,
        "name": entry.name,
        "branch": entry.branch,
        "gitRoot": entry.git_root,
        "root": entry.root,
        "localPath": entry.root,
        "managed": entry.managed,
        "syncState": entry.sync_state,
        "deviceId": data.device_id,
        "machine": data.device_name,
        "location": data.device_name.as_deref().map(projects::location_slug),
        "cloud": false,
        "projectSlug": project_slug,
        "thisMachine": true,
    })
}

/// The workspaces in the local config, in the shape the gateway lists them
/// as far as this machine can fill it in: they are all here, and when the
/// gateway first heard of them is not something this machine was told. Each
/// project's root comes first, named in full: whether this machine is the
/// default location is the gateway's to say, and `main@<location>` is right
/// either way.
fn local_workspace_listing(
    config: &ConfigStore,
    project: Option<&str>,
    all: bool,
    notice: String,
) -> Result<Listing> {
    let data = config.data();
    let only = match project {
        Some(selector) => Some(workspaces::resolve_project(config, Some(selector))?.id),
        None if all => None,
        None => workspaces::resolve_project(config, None)
            .ok()
            .map(|project| project.id),
    };
    let listed = |project_id: &str| only.as_ref().is_none_or(|id| id == project_id);
    let machine = data
        .device_name
        .clone()
        .unwrap_or_else(|| "this machine".to_owned());
    let place = format!("{machine} (this machine)");
    let location = projects::location_slug(&machine);
    let offline = |mut row: Value| {
        row["offline"] = json!(true);
        row
    };
    let mut items = Vec::new();
    let mut lines = Vec::new();
    for project in data.projects.iter().filter(|entry| listed(&entry.id)) {
        let selector = projects::named_root(&location);
        let branch = current_branch_of(&project.root);
        items.push(offline(root_row(
            &project.id,
            &project.slug,
            &selector,
            &json!({
                "kind": "local",
                "deviceId": data.device_id,
                "name": machine,
                "slug": location,
                "localPath": project.root,
            }),
            Some(&project.root),
            branch.as_deref(),
        )));
        lines.push(workspace_line(
            &selector,
            &project.slug,
            &place,
            branch.as_deref(),
            None,
        ));
        for entry in data
            .workspaces
            .iter()
            .filter(|entry| entry.project_id == project.id)
        {
            items.push(offline(local_workspace_row(config, entry, &project.slug)));
            lines.push(workspace_line(
                &entry.slug,
                &project.slug,
                &place,
                entry.branch.as_deref(),
                Some(entry.sync_state),
            ));
        }
    }
    // What is left of a project that was removed while its workspaces were
    // not: still on disk, still in the config, and worth seeing for that.
    for entry in data.workspaces.iter().filter(|entry| {
        listed(&entry.project_id) && config.find_project(&entry.project_id).is_none()
    }) {
        items.push(offline(local_workspace_row(config, entry, "removed")));
        lines.push(workspace_line(
            &entry.slug,
            "removed",
            &place,
            entry.branch.as_deref(),
            Some(entry.sync_state),
        ));
    }
    if items.is_empty() {
        lines.push("No workspaces on this machine.".to_owned());
    }
    Ok(Listing {
        items,
        lines,
        notice: Some(notice),
    })
}

async fn list_workspaces(
    config: &ConfigStore,
    api: &ApiClient,
    project: Option<&str>,
    all: bool,
    roots: bool,
    json_output: bool,
) -> Result<()> {
    workspace_listing(config, api, project, all, roots)
        .await?
        .print(json_output)
}

/// The workspaces of the account, from the gateway, or those of this machine
/// when the gateway cannot be reached. A refusal is returned as the error it
/// is, and so is a gateway that answers for the projects and then fails for
/// one of them with anything but silence.
///
/// The table always shows the root of each location before the workspaces.
/// The items of `--json` hold them only when `roots` asks: every row 0.17.0
/// printed was a workspace with an id, and a script written for it reads
/// every row as one.
async fn workspace_listing(
    config: &ConfigStore,
    api: &ApiClient,
    project: Option<&str>,
    all: bool,
    roots: bool,
) -> Result<Listing> {
    let mut listing = match remote_workspace_listing(config, api, project, all).await {
        Err(error) if crate::api::is_unreachable(&error) => {
            local_workspace_listing(config, project, all, offline_notice(&error))
        }
        listing => listing,
    }?;
    if !roots {
        listing.items.retain(|row| row["kind"] != "root");
    }
    Ok(listing)
}

async fn remote_workspace_listing(
    config: &ConfigStore,
    api: &ApiClient,
    project: Option<&str>,
    all: bool,
) -> Result<Listing> {
    let remote = api.list_projects().await?;
    let this = config.data().device_id.clone();
    let mut rows = Vec::new();
    let mut lines = Vec::new();
    for project in listed_projects(config, &remote, project, all)? {
        // A project that lives nowhere has no root to list and is said so,
        // or it would be missing from a listing of every project with no
        // word of why.
        if projects::has_no_place(project) {
            lines.push(format!(
                "{} lives nowhere at the moment. {}",
                project.slug,
                projects::give_it_a_place(&project.slug)
            ));
        }
        // The roots first, one for each location that holds a copy: they
        // are where the workspaces below were made from.
        for location in &project.locations {
            let Some(selector) = projects::root_selector(location) else {
                // Exeora Cloud as the default with no instance holds no copy
                // and is still where `main` goes: the call makes the instance.
                if location.is_default && location.has_no_instance() {
                    lines.push(workspace_line(
                        ROOT_SELECTOR,
                        &project.slug,
                        &format!("{} ({})", location.name, location.state),
                        None,
                        None,
                    ));
                }
                continue;
            };
            let here = (this.is_some() && location.device_id == this)
                .then(|| {
                    config
                        .find_project(&project.id)
                        .map(|entry| entry.root.clone())
                        .or_else(|| location.local_path.as_ref().map(PathBuf::from))
                })
                .flatten();
            let branch = here.as_deref().and_then(current_branch_of);
            rows.push(root_row(
                &project.id,
                &project.slug,
                &selector,
                &serde_json::to_value(location)?,
                here.as_deref(),
                branch.as_deref(),
            ));
            let place = if here.is_some() {
                format!("{} (this machine)", location.name)
            } else {
                location.name.clone()
            };
            lines.push(workspace_line(
                &selector,
                &project.slug,
                &place,
                branch.as_deref(),
                None,
            ));
        }

        let known = api.list_workspaces(&project.id).await?;
        for workspace in &known {
            let entry = config
                .data()
                .workspaces
                .iter()
                .find(|entry| entry.id == workspace.id);
            let here = workspace.device_id.is_some() && workspace.device_id == this;
            let mut row = serde_json::to_value(workspace)?;
            row["kind"] = json!("workspace");
            row["selector"] = json!(workspace.slug);
            row["location"] = json!(
                project
                    .locations
                    .iter()
                    .find(|location| location.device_id.is_some()
                        && location.device_id == workspace.device_id)
                    .map(|location| &location.slug)
            );
            row["projectSlug"] = json!(project.slug);
            row["thisMachine"] = json!(here);
            // What 0.17.0 printed from the config, for the ones that are in
            // it. One on another machine has no directory here to name.
            row["gitRoot"] = json!(entry.map(|entry| &entry.git_root));
            row["root"] = json!(entry.map(|entry| &entry.root));
            row["syncState"] = json!(entry.map(|entry| entry.sync_state));
            rows.push(row);
            lines.push(workspace_line(
                &workspace.slug,
                &project.slug,
                &workspace_place(config, workspace),
                workspace.branch.as_deref(),
                entry.map(|entry| entry.sync_state),
            ));
        }
        // What this machine made and the gateway has not heard of yet.
        for entry in config
            .data()
            .workspaces
            .iter()
            .filter(|entry| entry.project_id == project.id)
            .filter(|entry| known.iter().all(|workspace| workspace.id != entry.id))
        {
            rows.push(local_workspace_row(config, entry, &project.slug));
            lines.push(workspace_line(
                &entry.slug,
                &project.slug,
                &format!(
                    "{} (this machine)",
                    config
                        .data()
                        .device_name
                        .as_deref()
                        .unwrap_or("this machine")
                ),
                entry.branch.as_deref(),
                Some(entry.sync_state),
            ));
        }
    }
    if lines.is_empty() {
        lines.push("No workspaces. Create one with `exeora workspace create <branch>`.".to_owned());
    }
    Ok(Listing {
        items: rows,
        lines,
        notice: None,
    })
}

/// Removes a workspace this machine does not hold. One that is a machine on
/// Exeora Cloud is taken down through the gateway; one on another machine of
/// the person is removed there, where its files are.
async fn remove_workspace_elsewhere(
    api: &ApiClient,
    selector: &str,
    project: Option<&str>,
    yes: bool,
    json_output: bool,
    missing: anyhow::Error,
) -> Result<()> {
    // The workspace is not on this machine, and only the gateway knows
    // where else it could be. When it cannot be asked, that is what is said:
    // a request that failed is not an answer that there is no such workspace.
    let remote = api.list_projects().await.map_err(|error| {
        anyhow!("{missing} Whether it lives somewhere else could not be looked up: {error}")
    })?;
    let mut found = Vec::new();
    for entry in remote.iter().filter(|entry| {
        project
            .is_none_or(|project| entry.id == project || entry.slug.eq_ignore_ascii_case(project))
    }) {
        for workspace in api.list_workspaces(&entry.id).await? {
            if workspace.id == selector || workspace.slug.eq_ignore_ascii_case(selector) {
                found.push((entry, workspace));
            }
        }
    }
    let (project, workspace) = match found.as_slice() {
        [] => return Err(missing),
        [one] => one,
        _ => bail!(
            "Several projects have a workspace called {selector}. Pass --project, or use its ID from `exeora workspace list --all`."
        ),
    };
    if !workspace.cloud {
        bail!(
            "{} lives on {}. Run `exeora workspace remove {}` there, where its files are.",
            workspace.slug,
            workspace.machine.as_deref().unwrap_or("another machine"),
            workspace.slug
        );
    }
    if !confirm(
        yes,
        json_output,
        &format!(
            "Remove {}/{} and its machine? Anything not pushed from it is lost.",
            project.slug, workspace.slug
        ),
    )? {
        return Ok(());
    }
    api.cloud_remove_workspace(&project.id, &workspace.id)
        .await?;
    done(
        json_output,
        json!({ "removed": "workspace", "slug": workspace.slug }),
    )
}

async fn sign_in(auth: &AuthManager, code: bool) -> Result<crate::auth::LoginResult> {
    if code {
        auth.login_code().await
    } else {
        auth.login_browser().await
    }
}

async fn login_command(
    api: &ApiClient,
    auth: Arc<AuthManager>,
    config: &ConfigStore,
    code: bool,
) -> Result<()> {
    cliclack::intro("Exeora")?;
    let _ = sign_in(auth.as_ref(), code).await?;
    let user = api.me().await?;
    cliclack::log::success(format!("Signed in as {}", user.email))?;
    if using_file_fallback() {
        let parent = config.path().parent().unwrap_or(config.path()).display();
        cliclack::log::warning(format!(
            "No system keychain available, so the session is stored in a 0600 file under {parent}."
        ))?;
    }
    cliclack::outro(
        "Run `exeora connect` to bring this machine online, then `exeora project add` in a directory to serve it.",
    )?;
    Ok(())
}

async fn chatgpt_command(
    config: &ConfigStore,
    command: &ChatgptCommand,
    json_output: bool,
    local: bool,
) -> Result<()> {
    if !local {
        bail!("ChatGPT is unavailable on Exeora Cloud machines.");
    }
    let service = crate::chatgpt::ChatgptService::new(config.path(), true)?;
    match command {
        ChatgptCommand::Login {
            no_browser,
            enable_plan,
        } => chatgpt_login(&service, *no_browser, *enable_plan, json_output).await,
        ChatgptCommand::Status => {
            let value = chatgpt_action(&service, json!({ "action": "chatgpt_status" })).await?;
            print_chatgpt_status(&value, json_output)
        }
        ChatgptCommand::Models => {
            let value = chatgpt_action(&service, json!({ "action": "chatgpt_models" })).await?;
            print_chatgpt_models(&value, json_output)
        }
        ChatgptCommand::Logout => {
            let value = chatgpt_action(&service, json!({ "action": "chatgpt_logout" })).await?;
            print_chatgpt_logout(&value, json_output)
        }
    }
}

async fn chatgpt_login(
    service: &std::sync::Arc<crate::chatgpt::ChatgptService>,
    no_browser: bool,
    enable_plan: bool,
    json_output: bool,
) -> Result<()> {
    let status = chatgpt_action(service, json!({ "action": "chatgpt_status" })).await?;
    let mode = chatgpt_login_mode(&status, enable_plan);
    let login = chatgpt_action(
        service,
        json!({ "action": "chatgpt_login_start", "mode": mode }),
    )
    .await?;
    let authorize_url = chatgpt_authorize_url(&login, no_browser)?;
    let expires_at = login.get("expiresAt").and_then(chatgpt_expiry_millis);
    if no_browser {
        if json_output {
            emit(json!({
                "kind": "chatgpt_login",
                "authorizeUrl": authorize_url.0,
                "expiresAt": expires_at,
                "sshHint": authorize_url.1.map(|port| format!("ssh -L {port}:127.0.0.1:{port} <host>")),
            }))?;
        } else {
            println!("Open this ChatGPT sign-in URL:\n{}", authorize_url.0);
            if let Some(port) = authorize_url.1 {
                println!(
                    "If the browser is on another machine, forward the loopback port with: ssh -L {port}:127.0.0.1:{port} <host>"
                );
            }
        }
    } else {
        open::that(&authorize_url.0)
            .map_err(|_| anyhow!("Could not open the ChatGPT sign-in browser."))?;
        if !json_output {
            println!("Waiting for ChatGPT authorization...");
        }
    }
    let value = wait_for_chatgpt_status(service, expires_at).await?;
    validate_chatgpt_login(&value)?;
    if no_browser && json_output {
        emit(value)
    } else {
        print_chatgpt_status(&value, json_output)?;
        if !json_output
            && value["account"]["planUsage"] == true
            && value["account"]["newRegistration"] == true
            && let Some(notice_id) = value["account"]["noticeId"].as_str()
        {
            println!(
                "When you choose ChatGPT, eligible AI requests on this machine use your ChatGPT plan. Exeora never receives your ChatGPT tokens."
            );
            println!("Manage usage: https://chatgpt.com/settings/usage");
            std::io::Write::flush(&mut std::io::stdout())?;
            chatgpt_action(
                service,
                json!({"action":"chatgpt_welcome_ack", "noticeId":notice_id}),
            )
            .await?;
        }
        Ok(())
    }
}

fn validate_chatgpt_login(status: &Value) -> Result<()> {
    if let Some(error) = status.get("loginError").and_then(Value::as_str)
        && !error.is_empty()
    {
        bail!("ChatGPT sign-in failed ({error}).");
    }
    if !matches!(
        status.get("state").and_then(Value::as_str),
        Some("ready" | "plan_disabled")
    ) {
        bail!("ChatGPT sign-in did not complete.");
    }
    Ok(())
}

async fn wait_for_chatgpt_status(
    service: &std::sync::Arc<crate::chatgpt::ChatgptService>,
    expires_at: Option<u64>,
) -> Result<Value> {
    // The service owns the pending listener and its expiry. Bound the terminal
    // wait by that protocol deadline, with a hard cap in case a malformed
    // response omits it or a broken service never clears the attempt.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let remaining = expires_at
        .and_then(|expires_at| expires_at.checked_sub(now))
        .map(Duration::from_millis)
        .unwrap_or_else(|| Duration::from_secs(10 * 60))
        .min(Duration::from_secs(10 * 60));
    tokio::time::timeout(remaining, async {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let status = chatgpt_action(service, json!({ "action": "chatgpt_status" })).await?;
            if status.get("state").and_then(Value::as_str) != Some("pending") {
                return Ok(status);
            }
        }
    })
    .await
    .map_err(|_| anyhow!("Timed out waiting for ChatGPT authorization."))?
}

fn chatgpt_login_mode(status: &Value, enable_plan: bool) -> &'static str {
    if enable_plan {
        return "enable_plan";
    }
    let has_registration = status.get("account").is_some_and(Value::is_object);
    match status.get("state").and_then(Value::as_str) {
        // A saved registration remains usable after local sign-out and token
        // loss. Reauth must reuse its issued client ID; only an invalid client
        // registration needs the dynamic new-registration path.
        Some("ready" | "plan_disabled" | "reconnect" | "signed_out") if has_registration => {
            "reauth"
        }
        _ => "new",
    }
}

fn chatgpt_local_mode(cloud_env: bool, has_machine_token: bool) -> bool {
    !cloud_env && !has_machine_token
}

fn chatgpt_expiry_millis(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

async fn chatgpt_action(
    service: &std::sync::Arc<crate::chatgpt::ChatgptService>,
    action: Value,
) -> Result<Value> {
    service
        .handle(action)
        .await
        .map_err(|error| match crate::private::refusal(&error) {
            Some(reason) => anyhow!(reason),
            None => anyhow!("The ChatGPT command failed."),
        })
}

fn chatgpt_authorize_url(value: &Value, strip_hint: bool) -> Result<(String, Option<u16>)> {
    let raw = value
        .get("authorizeUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("The ChatGPT sign-in did not return an authorization URL."))?;
    let mut url = Url::parse(raw).context("The ChatGPT authorization URL is invalid")?;
    if url.scheme() != "https"
        || url.host_str() != Some("auth.openai.com")
        || url.path() != "/api/accounts/authorize"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        bail!("The ChatGPT authorization URL is not an official OpenAI sign-in URL.");
    }
    if !strip_hint
        && url.query_pairs().any(|(key, _)| {
            is_sensitive_chatgpt_query_key(&key) && !key.eq_ignore_ascii_case("id_token_hint")
        })
    {
        bail!("The ChatGPT authorization URL contains an unsafe credential parameter.");
    }
    let port = url
        .query_pairs()
        .find(|(key, _)| key == "redirect_uri")
        .and_then(|(_, redirect)| Url::parse(&redirect).ok())
        .and_then(|redirect| redirect.port());
    if strip_hint {
        let query = url
            .query_pairs()
            .filter(|(key, _)| !is_sensitive_chatgpt_query_key(key))
            .fold(
                url::form_urlencoded::Serializer::new(String::new()),
                |mut query, (key, value)| {
                    query.append_pair(&key, &value);
                    query
                },
            )
            .finish();
        url.set_query(Some(&query));
    }
    Ok((url.to_string(), port))
}

fn is_sensitive_chatgpt_query_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "id_token_hint" | "access_token" | "refresh_token" | "id_token" | "code_verifier" | "code"
    )
}

fn print_chatgpt_status(value: &Value, json_output: bool) -> Result<()> {
    if json_output {
        return emit(value.clone());
    }
    let state = value
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    print!("ChatGPT: {state}");
    if let Some(account) = value.get("account").and_then(Value::as_object) {
        if let Some(label) = account.get("label").and_then(Value::as_str) {
            print!(" ({})", terminal_text(label));
        } else if let Some(email) = account.get("email").and_then(Value::as_str) {
            print!(" ({})", terminal_text(email));
        }
    }
    println!();
    Ok(())
}

fn print_chatgpt_models(value: &Value, json_output: bool) -> Result<()> {
    if json_output {
        return emit(value.clone());
    }
    let Some(models) = value.get("models").and_then(Value::as_array) else {
        bail!("The ChatGPT model response was invalid.");
    };
    if models.is_empty() {
        println!("No ChatGPT models are available.");
    }
    for model in models {
        let id = model.get("id").and_then(Value::as_str).unwrap_or("unknown");
        let label = model.get("label").and_then(Value::as_str).unwrap_or(id);
        println!("{}\t{}", terminal_text(id), terminal_text(label));
    }
    Ok(())
}

fn terminal_text(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

fn print_chatgpt_logout(value: &Value, json_output: bool) -> Result<()> {
    if json_output {
        return emit(value.clone());
    }
    if value
        .get("revocationConfirmed")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        println!("Signed out of ChatGPT on this machine.");
    } else {
        println!("Signed out locally; ChatGPT did not confirm revocation.");
    }
    Ok(())
}

async fn device_command(
    config: &mut ConfigStore,
    api: &ApiClient,
    command: DeviceCommand,
    json_output: bool,
) -> Result<()> {
    match command {
        DeviceCommand::Register { name } => {
            if let Some(id) = &config.data().device_id {
                println!(
                    "Already registered as {} ({id}).",
                    config
                        .data()
                        .device_name
                        .as_deref()
                        .unwrap_or("this machine")
                );
                return Ok(());
            }
            let name = name.unwrap_or_else(|| {
                hostname::get()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
            let registered = api.register_device(&name, platform(), CLI_VERSION).await?;
            config.data_mut().device_id = Some(registered.id.clone());
            config.data_mut().device_name = Some(registered.name.clone());
            config.save()?;
            println!("Registered {} ({}).", registered.name, registered.id);
        }
        DeviceCommand::List => {
            let machines = api.list_machines_raw().await?;
            let this = config.data().device_id.as_deref();
            if json_output {
                return emit(Value::Array(
                    machines
                        .into_iter()
                        .map(|machine| machine_item(machine, this))
                        .collect(),
                ));
            }
            if machines.is_empty() {
                println!("No machines yet. Run `exeora connect` on one to register it.");
            }
            for machine in machines {
                let machine: crate::api::MachineView = serde_json::from_value(machine)?;
                println!("{}", describe_machine(&machine, this));
            }
        }
    }
    Ok(())
}

/// A machine as `--json` prints it: what the gateway said, and beside it
/// what 0.17.0 printed under the names it printed it.
///
/// 0.17.0 listed devices as `id`, `name`, `platform`, `cliVersion`, `online`,
/// `lastSeenAt`, `revokedAt` and `thisMachine`. The gateway still says all of
/// them but the first, which it now calls `deviceId`. `online` is what it
/// was: never true for a machine that was revoked, whatever was last heard.
fn machine_item(mut machine: Value, this: Option<&str>) -> Value {
    let id = machine.get("deviceId").cloned().unwrap_or(Value::Null);
    let revoked = machine.get("revokedAt").is_some_and(|at| !at.is_null());
    let online = !revoked
        && machine
            .get("online")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    machine["thisMachine"] = json!(this.is_some() && id.as_str() == this);
    machine["id"] = id;
    machine["online"] = json!(online);
    for key in ["name", "platform", "cliVersion", "lastSeenAt", "revokedAt"] {
        if machine.get(key).is_none() {
            machine[key] = Value::Null;
        }
    }
    machine
}

/// One line for a machine: whose it is, what it is doing, what it holds.
fn describe_machine(machine: &crate::api::MachineView, this: Option<&str>) -> String {
    let holds = if machine.kind == "cloud" {
        match (&machine.project, &machine.workspace) {
            (Some(project), Some(workspace)) => format!(
                "{}/{} ({})",
                project.slug,
                workspace.slug,
                workspace.branch.as_deref().unwrap_or("-")
            ),
            _ => String::new(),
        }
    } else {
        let copies: Vec<_> = machine
            .projects
            .iter()
            .map(|project| {
                let mut copy = project.slug.clone();
                if project.is_default {
                    copy.push('*');
                }
                if project.status != "ready" && !project.status.is_empty() {
                    copy.push_str(&format!(" [{}]", project.status));
                }
                if project.workspaces > 0 {
                    copy.push_str(&format!(" +{}", project.workspaces));
                }
                copy
            })
            .collect();
        format!("{}  {}", machine.platform, copies.join(", "))
    };
    let line = format!(
        "{:<24} {:<6} {:<11} {}{}",
        machine.name,
        machine.kind,
        machine.state,
        holds.trim(),
        if this == Some(machine.device_id.as_str()) {
            "  (this machine)"
        } else {
            ""
        }
    );
    line.trim_end().to_owned()
}

async fn connect_command(
    config: &mut ConfigStore,
    api: &ApiClient,
    auth: Arc<AuthManager>,
    args: ConnectArgs,
    json_output: bool,
) -> Result<()> {
    if args.reset {
        config.data_mut().device_id = None;
        config.data_mut().device_name = None;
        config.save()?;
    }
    let devices = match api.list_devices().await {
        Ok(devices) => devices,
        Err(error) if error.to_string().contains("Not signed in") => {
            let _ = sign_in(auth.as_ref(), args.code).await?;
            api.list_devices().await?
        }
        Err(error) => return Err(error),
    };
    let device = ensure_device(config, api, devices, args.name).await?;
    config.save()?;
    ask_projects_root(config, json_output)?;
    if config.data().projects.is_empty() && !json_output {
        println!(
            "No projects registered yet. Run `exeora project add` in a directory to serve it."
        );
    }
    connect_forever(
        config,
        api,
        auth,
        device.0,
        config.data().projects.clone(),
        json_output,
        crate::connection::ConnectMode::Local,
    )
    .await
}

/// Asks, the first time `connect` runs at a terminal, where projects should
/// be cloned on this machine. Once: the answer is saved, and a machine that
/// was told through the config or the environment is never asked.
fn ask_projects_root(config: &mut ConfigStore, json_output: bool) -> Result<()> {
    if config.data().projects_root.is_some()
        || env::var_os("EXEORA_PROJECTS_ROOT").is_some()
        || !can_ask(json_output)
    {
        return Ok(());
    }
    let suggested = config.projects_root()?;
    let answer: String =
        cliclack::input("Where should Exeora clone your projects on this machine?")
            .default_input(&suggested.to_string_lossy())
            .interact()?;
    let chosen = projects_root_from(answer.trim(), &suggested)?;
    config.data_mut().projects_root = Some(chosen.clone());
    config.save()?;
    println!(
        "Projects are cloned into {}. Change it with `exeora config set projects-root <path>`.",
        chosen.display()
    );
    Ok(())
}

/// The folder somebody typed, with `~` read the way a shell would.
fn projects_root_from(answer: &str, suggested: &Path) -> Result<PathBuf> {
    if answer.is_empty() {
        return Ok(suggested.to_path_buf());
    }
    let home = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let path = match (answer.strip_prefix('~'), home) {
        (Some(""), Some(home)) => home,
        (Some(rest), Some(home)) if rest.starts_with(['/', '\\']) => {
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => PathBuf::from(answer),
    };
    Ok(if path.is_absolute() {
        path
    } else {
        env::current_dir()?.join(path)
    })
}

async fn status_command(config: &ConfigStore, api: &ApiClient, json_output: bool) -> Result<()> {
    let me = api.me().await;
    if json_output {
        let base = json!({
            "gateway": config.gateway_url(), "gatewaySource": config.gateway_source(), "config": config.path(),
            "accountMcpUrl": Url::parse(&config.gateway_url())?.join("/mcp")?,
            "device": config.data().device_id.as_ref().map(|id| json!({ "id": id, "name": config.data().device_name })),
        });
        let mut value = base;
        match me {
            Ok(user) => {
                let remote = api.list_projects().await?;
                let ids: std::collections::HashSet<_> =
                    remote.iter().map(|entry| entry.id.as_str()).collect();
                value["signedIn"] = json!(true);
                value["email"] = json!(user.email);
                value["projects"] = Value::Array(
                    config
                        .data()
                        .projects
                        .iter()
                        .map(|entry| {
                            let mut project =
                                project_json(entry, &config.gateway_url()).unwrap_or_default();
                            project["knownToGateway"] = json!(ids.contains(entry.id.as_str()));
                            project
                        })
                        .collect(),
                );
            }
            Err(error) => {
                value["signedIn"] = if error.to_string().contains("Not signed in") {
                    json!(false)
                } else {
                    Value::Null
                };
                value["projects"] = json!([]);
                if !error.to_string().contains("Not signed in") {
                    value["error"] = json!(error.to_string());
                }
            }
        }
        return emit(value);
    }
    println!(
        "Gateway   {} ({})",
        config.gateway_url(),
        source_description(config.gateway_source())
    );
    println!(
        "One URL   {}",
        Url::parse(&config.gateway_url())?.join("/mcp")?
    );
    println!("Config    {}", config.path().display());
    println!(
        "Device    {}",
        config
            .data()
            .device_id
            .as_ref()
            .map(|id| format!(
                "{} ({id})",
                config
                    .data()
                    .device_name
                    .as_deref()
                    .unwrap_or("this machine")
            ))
            .unwrap_or_else(|| "not registered".to_owned())
    );
    match me {
        Ok(user) => println!("Signed in {}", user.email),
        Err(error) if error.to_string().contains("Not signed in") => {
            println!("Signed in not signed in, run `exeora connect`");
            return Ok(());
        }
        Err(_) => {
            println!("Signed in unknown");
            return Ok(());
        }
    }
    let remote = api.list_projects().await?;
    let ids: std::collections::HashSet<_> = remote.iter().map(|entry| entry.id.as_str()).collect();
    println!(
        "Projects  {}",
        if config.data().projects.is_empty() {
            "none"
        } else {
            ""
        }
    );
    for entry in &config.data().projects {
        println!(
            "  {:<18} {}{}",
            entry.slug,
            entry.root.display(),
            if ids.contains(entry.id.as_str()) {
                ""
            } else {
                " (unknown to the gateway)"
            }
        );
    }
    Ok(())
}

async fn logs_command(api: &ApiClient, args: LogsArgs, json_output: bool) -> Result<()> {
    if args.limit < 1 {
        bail!("--limit takes a positive whole number.");
    }
    let (calls, projects) = tokio::try_join!(api.list_tool_calls(args.limit), api.list_projects())?;
    let by_id: std::collections::HashMap<_, _> = projects
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let rows: Vec<_> = calls
        .into_iter()
        .filter(|call| {
            (!args.failed || call.status == "error")
                && args.project.as_ref().is_none_or(|slug| {
                    by_id
                        .get(call.project_id.as_str())
                        .is_some_and(|entry| entry.slug.eq_ignore_ascii_case(slug))
                })
                && args.workspace.as_ref().is_none_or(|selector| {
                    ran_in(call, selector, by_id.get(call.project_id.as_str()).copied())
                })
                && args.client.as_ref().is_none_or(|name| {
                    client_name(call)
                        .to_lowercase()
                        .contains(&name.to_lowercase())
                })
        })
        .collect();
    if json_output {
        return emit(Value::Array(
            rows.iter()
                .map(|call| {
                    let mut value = serde_json::to_value(call).unwrap_or_default();
                    value["projectSlug"] = by_id
                        .get(call.project_id.as_str())
                        .map_or(Value::Null, |entry| json!(entry.slug));
                    value
                })
                .collect(),
        ));
    }
    if rows.is_empty() {
        println!("Nothing matches those filters.");
    }
    for call in rows.iter().rev() {
        println!(
            "{} {:<12} {:<16} {:<16} {:<20} {}ms",
            if call.status == "ok" { "✓" } else { "✗" },
            call.tool,
            by_id
                .get(call.project_id.as_str())
                .map_or("removed", |entry| entry.slug.as_str()),
            call.workspace_slug.as_deref().unwrap_or("main"),
            client_name(call),
            call.duration_ms
        );
    }
    Ok(())
}

fn init_command(args: InitArgs, json_output: bool) -> Result<()> {
    let root = absolute(args.path.unwrap_or_else(|| PathBuf::from(".")))?;
    let path = root.join(POLICY_FILENAME);
    if path.exists() && !args.force {
        bail!(
            "{} already exists. Pass --force to replace it, or edit it by hand.",
            path.display()
        );
    }
    let mut policy = LocalCommandPolicy {
        mode: args.mode.as_deref().map(parse_mode).transpose()?,
        allow: args.allow.as_deref().map(split_list),
        deny: args.deny.as_deref().map(split_list),
        shell: None,
        approve: None,
        tools: args
            .tools
            .as_deref()
            .map(|value| {
                split_list(value)
                    .into_iter()
                    .map(|name| name.parse())
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?,
    };
    if !args.yes && policy.mode.is_none() {
        let selected: String = cliclack::select("What may an agent do here?")
            .item(
                "allow_list".to_owned(),
                "Only the commands I name",
                "recommended",
            )
            .item("read_only".to_owned(), "Read, never change anything", "")
            .item("allow_all".to_owned(), "Anything the account allows", "")
            .interact()?;
        policy.mode = Some(parse_mode(&selected)?);
    }
    fs::write(&path, render_policy_toml(&policy))?;
    if json_output {
        emit(json!({ "path": path, "policy": policy, "effective": Value::Null }))?;
    } else {
        println!("Wrote {}.", path.display());
    }
    Ok(())
}

fn prompt_command(account: bool, json_output: bool) -> Result<()> {
    let contract: Value = serde_json::from_str(include_str!("../protocol/contract.json"))?;
    let key = if account { "account" } else { "project" };
    let prompt = contract
        .pointer(&format!("/prompts/{key}"))
        .and_then(Value::as_str)
        .context("generated prompt is missing")?;
    if json_output {
        emit(json!({ "prompt": prompt }))
    } else {
        println!("{prompt}");
        Ok(())
    }
}

async fn sync_command(config: &mut ConfigStore, api: &ApiClient) -> Result<()> {
    let (devices, remote) = tokio::try_join!(api.list_devices(), api.list_projects())?;
    let Some(stored) = config.data().device_id.clone() else {
        println!("This machine is not registered. Run `exeora connect` first.");
        return Ok(());
    };
    let Some(device) = devices.iter().find(|entry| entry.id == stored) else {
        let count = config.data().projects.len();
        config.forget_local_state();
        config.save()?;
        println!("{}", machine_was_deleted(count));
        return Ok(());
    };
    if device.revoked_at.is_some() {
        println!(
            "This machine ({}) was revoked from the dashboard, so it will not serve tool calls. Run `exeora connect --reset` to register it again.",
            device.name
        );
    }
    let mut next = projects_on_this_machine(&stored, &remote, &config.data().projects);
    let taught = teach_repositories(api, &stored, &remote, &next).await;
    if taught > 0 {
        // The gateway may have answered by joining a checkout to a project it
        // already had. What it holds now is what this machine should mirror.
        let remote = api.list_projects().await?;
        next = projects_on_this_machine(&stored, &remote, &config.data().projects);
    }
    let projects_changed = next != config.data().projects;
    if projects_changed {
        config.data_mut().projects = next;
        config.save()?;
    }
    let pending = config.data().workspaces.clone();
    let mut synced = 0usize;
    let mut recovered = 0usize;
    for mut entry in pending {
        match entry.sync_state {
            WorkspaceSyncState::PendingUpsert => {
                if let Ok(registered) = api
                    .put_workspace(&entry.project_id, &entry, Some(&stored))
                    .await
                {
                    workspaces::adopt_registration(&mut entry, &registered);
                    entry.sync_state = WorkspaceSyncState::Active;
                    config.upsert_workspace(entry);
                    synced += 1;
                }
            }
            WorkspaceSyncState::PendingDelete | WorkspaceSyncState::Disabled => {
                if api
                    .remove_workspace(&entry.project_id, &entry.id)
                    .await
                    .is_ok()
                {
                    config.remove_workspace(&entry.id);
                    synced += 1;
                }
            }
            WorkspaceSyncState::Removing => {
                recovered += 1;
                if entry.git_root.exists() {
                    // The process stopped before Git removed the workspace. Make
                    // it routable again instead of leaving it permanently
                    // hidden behind the transient Removing state.
                    entry.sync_state = WorkspaceSyncState::Active;
                    config.upsert_workspace(entry);
                } else {
                    // Git removal completed, but the process stopped before the
                    // gateway deletion. Resume that half of the operation.
                    entry.sync_state = WorkspaceSyncState::PendingDelete;
                    if api
                        .remove_workspace(&entry.project_id, &entry.id)
                        .await
                        .is_ok()
                    {
                        config.remove_workspace(&entry.id);
                        synced += 1;
                    } else {
                        config.upsert_workspace(entry);
                    }
                }
            }
            WorkspaceSyncState::Active => {}
        }
    }
    config.save()?;
    if taught > 0 {
        println!(
            "Told Exeora the repository of {taught} project(s), so other machines can hold a copy of them."
        );
    }
    if projects_changed || synced > 0 || recovered > 0 {
        println!(
            "Synchronized projects and {synced} pending workspaces with the gateway; recovered {recovered} interrupted removals."
        );
    } else if taught == 0 {
        println!("Already up to date.");
    }
    Ok(())
}

/// What is said on a machine that was deleted from the dashboard. What is
/// forgotten is this machine's own record. The projects are the account's:
/// one with a repository stays, and only a directory with no remote went
/// with the machine.
fn machine_was_deleted(projects: usize) -> String {
    format!(
        "This machine was deleted from the dashboard. Forgot its registration and the {projects} project(s) it held, on this machine only: no file was deleted. A project with a repository is still in your account, where it lives in its other locations or nowhere. Run `exeora connect` to register this machine again, then `exeora project add .` in a checkout to make it a location of its project."
    )
}

/// The projects that belong in this machine's config, as the gateway sees
/// them.
///
/// A project belongs here when one of its locations is this machine, whether
/// or not it is the default one. The root is where that location says the
/// copy is. A location that has no copy yet, because nobody has asked for a
/// workspace on it or because it is being cloned right now, keeps whatever
/// entry this machine already has and gains none: the clone writes the entry
/// when there is something to point at.
fn projects_on_this_machine(
    device: &str,
    remote: &[ProjectView],
    local: &[ProjectEntry],
) -> Vec<ProjectEntry> {
    remote
        .iter()
        .filter_map(|project| {
            let known = local.iter().find(|entry| entry.id == project.id);
            // Never for a project that lives nowhere: its `deviceId` names
            // no machine, and so not this one.
            let default_here = project.default_is(device);
            let root = if project.locations.is_empty() {
                // A gateway from before locations: the project is on one
                // machine, and that is the whole of what it says.
                default_here.then(|| PathBuf::from(&project.local_path))
            } else {
                let location = project
                    .location_on(device)
                    .filter(|location| !location.is_cloud())?;
                let waiting = matches!(location.status.as_str(), "pending" | "cloning");
                location
                    .local_path
                    .as_deref()
                    .filter(|_| !waiting)
                    .map(PathBuf::from)
                    .or_else(|| known.map(|entry| entry.root.clone()))
                    .or_else(|| {
                        (default_here && !waiting).then(|| PathBuf::from(&project.local_path))
                    })
            }?;
            Some(ProjectEntry {
                id: project.id.clone(),
                slug: project.slug.clone(),
                name: project.name.clone(),
                root,
                repo_url: project
                    .repo_url
                    .clone()
                    .or_else(|| known.and_then(|entry| entry.repo_url.clone())),
                default_branch: project
                    .default_branch
                    .clone()
                    .or_else(|| known.and_then(|entry| entry.default_branch.clone())),
            })
        })
        .collect()
}

/// Tells the gateway the repository of projects it knows only as a directory.
///
/// That is every project registered by a CLI older than 0.18.0. Until the
/// gateway knows the repository, the project cannot live anywhere else. Sent
/// as the same registration again, which the gateway reads as an update.
/// Answers with how many it told; one that is refused is left as it was.
async fn teach_repositories(
    api: &ApiClient,
    device: &str,
    remote: &[ProjectView],
    local: &[ProjectEntry],
) -> usize {
    let mut taught = 0;
    for entry in local {
        let unknown_to_gateway = remote
            .iter()
            .find(|project| project.id == entry.id)
            .is_some_and(|project| project.repo_url.is_none());
        if !unknown_to_gateway {
            continue;
        }
        let Some(repo_url) = repository_of(&entry.root) else {
            continue;
        };
        let default_branch = default_branch_of(&entry.root);
        let told = api
            .add_project(ProjectRegistration {
                device_id: device,
                name: &entry.name,
                slug: &entry.slug,
                local_path: &entry.root.to_string_lossy(),
                repo_url: Some(&repo_url),
                default_branch: default_branch.as_deref(),
            })
            .await;
        if told.is_ok() {
            taught += 1;
        }
    }
    taught
}

/// The https address of the repository a directory is the top of. None for a
/// folder inside a checkout: the project is that folder, not the repository.
fn repository_of(root: &Path) -> Option<String> {
    let root = root.canonicalize().ok()?;
    let top = checkout_root(&root)?.canonicalize().ok()?;
    if top != root {
        return None;
    }
    let origin = origin_of(&root)?;
    repository_key(&origin)?;
    https_repository_url(&origin)
}

async fn gateway_command(
    config: &mut ConfigStore,
    command: &Option<GatewayCommand>,
    json_output: bool,
) -> Result<()> {
    match command {
        None => {
            if json_output {
                emit(json!({ "gateway": config.gateway_url(), "source": config.gateway_source() }))?
            } else {
                println!(
                    "Gateway  {}  ({})",
                    config.gateway_url(),
                    source_description(config.gateway_source())
                );
            }
        }
        Some(GatewayCommand::Use { url, yes, force }) => {
            let _ = switch_gateway(config, url, *yes, *force, json_output).await?;
        }
        Some(GatewayCommand::Reset { yes, force }) => {
            let _ = switch_gateway(config, DEFAULT_GATEWAY, *yes, *force, json_output).await?;
        }
    }
    Ok(())
}

async fn switch_gateway(
    config: &mut ConfigStore,
    input: &str,
    yes: bool,
    force: bool,
    json_output: bool,
) -> Result<bool> {
    let target = normalize_gateway(input)?;
    if target == config.gateway_url() {
        if json_output {
            emit(
                json!({ "gateway": target, "source": config.gateway_source(), "outcome": "unchanged" }),
            )?;
        } else {
            println!("Already using {target}.");
        }
        return Ok(true);
    }
    if !force {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let _ = discover_client(&http, &target).await?;
    }
    let signed_in = load_credentials()?.is_some();
    let has_state =
        config.data().device_name.is_some() || !config.data().projects.is_empty() || signed_in;
    if has_state && !yes {
        if json_output {
            bail!(
                "Switching to {target} would forget the current registration. Pass --yes to confirm."
            );
        }
        let answer = cliclack::confirm(format!("Switching to {target} forgets this machine's registration, projects and session. Switch anyway?")).initial_value(false).interact()?;
        if !answer {
            println!("Left the gateway as it was.");
            return Ok(false);
        }
    }
    clear_credentials()?;
    config.forget_local_state();
    config.data_mut().gateway_url = target.clone();
    config.save()?;
    if json_output {
        emit(
            json!({ "gateway": target, "source": config.gateway_source(), "outcome": "switched" }),
        )?;
    } else {
        println!("Now using {target}.");
    }
    Ok(true)
}

async fn ensure_device(
    config: &mut ConfigStore,
    api: &ApiClient,
    devices: Vec<DeviceView>,
    name: Option<String>,
) -> Result<(String, String)> {
    if let Some(stored) = config.data().device_id.clone()
        && let Some(device) = devices.iter().find(|entry| entry.id == stored)
    {
        if device.revoked_at.is_some() {
            bail!(
                "This machine ({}) was revoked from the dashboard, so it will not serve tool calls. Run `exeora connect --reset` to register it again.",
                device.name
            );
        }
        config.data_mut().device_name = Some(device.name.clone());
        return Ok((device.id.clone(), device.name.clone()));
    }
    let name = name.unwrap_or_else(|| {
        hostname::get()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    });
    let device = api.register_device(&name, platform(), CLI_VERSION).await?;
    config.data_mut().device_id = Some(device.id.clone());
    config.data_mut().device_name = Some(device.name.clone());
    println!("Registered this machine as {}.", device.name);
    Ok((device.id, device.name))
}

fn normalize_gateway(input: &str) -> Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("Give the gateway's base URL, for example https://exeora.example.com.");
    }
    let explicit = trimmed.contains("://");
    let candidate = if explicit {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let mut url = Url::parse(&candidate)?;
    if !explicit && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1")) {
        url.set_scheme("http")
            .map_err(|_| anyhow!("invalid gateway scheme"))?;
    }
    if !matches!(url.scheme(), "http" | "https") {
        bail!("{trimmed} is not an http or https address.");
    }
    if url.scheme() == "http" && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1"))
    {
        bail!(
            "{trimmed} is plain http, which would put your session token on the wire in the clear. Use https, or a loopback address for local development."
        );
    }
    if url.path() != "/" {
        bail!(
            "{trimmed} has a path. A gateway is a whole origin. Use {} instead.",
            url.origin().ascii_serialization()
        );
    }
    Ok(url.origin().ascii_serialization())
}

pub(crate) fn project_root(path: Option<PathBuf>) -> Result<PathBuf> {
    let root = absolute(path.unwrap_or_else(|| PathBuf::from(".")))?;
    let home = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .and_then(|home| PathBuf::from(home).canonicalize().ok());
    validate_project_root(root, home.as_deref())
}

fn validate_project_root(root: PathBuf, home: Option<&Path>) -> Result<PathBuf> {
    if !root.is_dir() {
        bail!("{} is not a directory.", root.display());
    }
    if home.is_some_and(|home| root == home) {
        bail!(
            "That is your home directory, and a project is the boundary an agent is confined to. Run this inside the directory you want to serve."
        );
    }
    if root.parent().is_none() {
        bail!(
            "That is the filesystem root, and a project is the boundary an agent is confined to. Run this inside the directory you want to serve."
        );
    }
    Ok(root)
}

pub(crate) fn slugify(value: &str) -> String {
    let slug = value
        .to_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if slug.is_empty() {
        "project".to_owned()
    } else {
        slug
    }
}
fn absolute(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(env::current_dir()?.join(path))
    }
    .and_then(|path| {
        path.canonicalize()
            .with_context(|| format!("Could not resolve {}", path.display()))
    })
}
pub(crate) fn file_name(path: &Path) -> Result<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .context("The project path has no directory name")
}
pub(crate) fn project_mcp_url(gateway: &str, id: &str) -> Result<Url> {
    Ok(Url::parse(gateway)?.join(&format!("/p/{id}/mcp"))?)
}
fn project_json(entry: &ProjectEntry, gateway: &str) -> Result<Value> {
    Ok(
        json!({ "id": entry.id, "slug": entry.slug, "name": entry.name, "root": entry.root, "mcpUrl": project_mcp_url(gateway, &entry.id)? }),
    )
}
fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}
fn parse_mode(value: &str) -> Result<PolicyMode> {
    match value {
        "allow_all" => Ok(PolicyMode::AllowAll),
        "allow_list" => Ok(PolicyMode::AllowList),
        "read_only" => Ok(PolicyMode::ReadOnly),
        _ => bail!("invalid policy mode: {value}"),
    }
}
pub(crate) fn emit(value: Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
pub(crate) fn platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}
fn source_description(source: &str) -> &'static str {
    match source {
        "env" => "from EXEORA_GATEWAY_URL",
        "default" => "default",
        _ => "configured",
    }
}
/// Whether a call ran in the place a selector names.
///
/// `main` is the root of the default location and nothing else. The root of
/// another location is recorded with no workspace id either, so what tells
/// them apart is the slug on the row: none or `main` from before locations,
/// and `main@<location>` since.
fn ran_in(call: &ToolCallView, selector: &str, project: Option<&ProjectView>) -> bool {
    if call.workspace_id.as_deref() == Some(selector) {
        return true;
    }
    let slug = call.workspace_slug.as_deref();
    if slug.is_some_and(|slug| slug.eq_ignore_ascii_case(selector)) {
        return true;
    }
    if !selector.eq_ignore_ascii_case("main") || call.workspace_id.is_some() {
        return false;
    }
    let Some(slug) = slug else { return true };
    let Some((_, location)) = slug.split_once('@') else {
        return false;
    };
    project.is_some_and(|project| {
        project
            .locations
            .iter()
            .any(|entry| entry.is_default && entry.slug.eq_ignore_ascii_case(location))
    })
}

fn client_name(call: &ToolCallView) -> String {
    call.client_name.clone().unwrap_or_else(|| {
        if call.client_id.is_some() {
            "unknown".to_owned()
        } else {
            "—".to_owned()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ChatgptCommand, Cli, Commands, another_location, chatgpt_authorize_url,
        chatgpt_expiry_millis, chatgpt_local_mode, chatgpt_login_mode, describe_machine,
        listed_projects, machine_item, machine_was_deleted, projects_on_this_machine,
        projects_root_from, ran_in, sync_command, validate_chatgpt_login, validate_project_root,
        workspace_listing,
    };
    use crate::{
        api::{MachineView, ProjectView, ToolCallView},
        config::{ConfigStore, ProjectEntry, WorkspaceEntry, WorkspaceSyncState},
        testing::{Gateway, git, listed_location, listed_project},
    };
    use clap::Parser;
    use serde_json::{Value, json};
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use tempfile::tempdir;

    fn views(projects: Value) -> Vec<ProjectView> {
        serde_json::from_value(projects).expect("project views")
    }

    fn call_in(workspace_id: Option<&str>, workspace_slug: Option<&str>) -> ToolCallView {
        serde_json::from_value(json!({
            "id": "call_1",
            "projectId": "prj_api",
            "workspaceId": workspace_id,
            "workspaceSlug": workspace_slug,
            "tool": "read_file",
            "status": "ok",
            "durationMs": 1,
            "errorCode": null,
            "clientId": null,
            "clientName": null,
            "createdAt": 1,
        }))
        .expect("tool call")
    }

    #[test]
    fn chatgpt_login_errors_fail_even_when_an_old_account_remains_ready() {
        for status in [
            json!({"state":"signed_out","loginError":"access_denied"}),
            json!({"state":"ready","loginError":"invalid_id_token"}),
            json!({"state":"plan_disabled","loginError":"oauth_callback_failed"}),
            json!({"state":"pending"}),
        ] {
            assert!(validate_chatgpt_login(&status).is_err());
        }
        for state in ["ready", "plan_disabled"] {
            assert!(validate_chatgpt_login(&json!({"state":state})).is_ok());
        }
    }

    #[test]
    fn chatgpt_login_reuses_a_saved_registration_after_sign_out_or_token_loss() {
        for state in ["ready", "plan_disabled", "reconnect", "signed_out"] {
            let status = json!({
                "kind": "chatgpt_status",
                "state": state,
                "account": {
                    "label": "Person",
                    "email": "person@example.test",
                    "scopes": [],
                    "planUsage": false,
                    "newRegistration": false,
                },
            });
            assert_eq!(chatgpt_login_mode(&status, false), "reauth", "{state}");
        }
        assert_eq!(
            chatgpt_login_mode(&json!({ "state": "signed_out" }), false),
            "new"
        );
        assert_eq!(
            chatgpt_login_mode(&json!({ "state": "client_invalid", "account": {} }), false),
            "new"
        );
        assert_eq!(
            chatgpt_login_mode(&json!({ "state": "ready", "account": {} }), true),
            "enable_plan"
        );
    }

    #[test]
    fn chatgpt_login_parser_exposes_local_browser_options() {
        let cli = Cli::try_parse_from([
            "exeora",
            "chatgpt",
            "login",
            "--no-browser",
            "--enable-plan",
        ])
        .expect("chatgpt login arguments");
        assert!(matches!(
            cli.command,
            Commands::Chatgpt {
                command: ChatgptCommand::Login {
                    no_browser: true,
                    enable_plan: true,
                }
            }
        ));
    }

    #[test]
    fn chatgpt_terminal_url_can_remove_only_the_hint_and_find_loopback_port() {
        let value = json!({
            "authorizeUrl": "https://auth.openai.com/api/accounts/authorize?state=opaque&id_token_hint=secret&code=also-secret&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback",
        });
        let (safe, port) = chatgpt_authorize_url(&value, true).expect("authorize URL");
        assert_eq!(port, Some(1455));
        assert!(safe.contains("state=opaque"));
        assert!(!safe.contains("id_token_hint"));
        assert!(!safe.contains("code=also-secret"));
        assert!(!safe.contains("secret"));
        assert!(
            chatgpt_authorize_url(
                &json!({ "authorizeUrl": "https://evil.example/api/accounts/authorize" }),
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn chatgpt_expiry_accepts_protocol_milliseconds() {
        assert_eq!(chatgpt_expiry_millis(&json!(1234)), Some(1234));
        assert_eq!(chatgpt_expiry_millis(&json!("1234")), Some(1234));
        assert_eq!(chatgpt_expiry_millis(&json!("not-a-time")), None);
    }

    #[test]
    fn chatgpt_commands_are_local_only_without_reading_environment_in_tests() {
        assert!(chatgpt_local_mode(false, false));
        assert!(!chatgpt_local_mode(true, false));
        assert!(!chatgpt_local_mode(false, true));
    }

    #[test]
    fn main_is_the_root_of_the_default_location_and_of_no_other() {
        let projects = views(json!([listed_project(
            "prj_api",
            "api",
            json!({ "locations": [
                listed_location(Some("dev_laptop"), "laptop", json!({ "default": true })),
                listed_location(Some("dev_desktop"), "desktop", json!({})),
            ] }),
        )]));
        let project = projects.first();

        // Rows from before locations, and the default's own root since.
        assert!(ran_in(&call_in(None, None), "main", project));
        assert!(ran_in(&call_in(None, Some("main")), "MAIN", project));
        assert!(ran_in(&call_in(None, Some("main@laptop")), "main", project));
        // The root of another location is another place.
        assert!(!ran_in(
            &call_in(None, Some("main@desktop")),
            "main",
            project
        ));
        assert!(ran_in(
            &call_in(None, Some("main@desktop")),
            "main@desktop",
            project
        ));
        // A project that is gone says nothing about which location was its default.
        assert!(!ran_in(&call_in(None, Some("main@laptop")), "main", None));
        // A workspace is matched by its id or its slug, and is never main.
        assert!(ran_in(
            &call_in(Some("ws_1"), Some("fix-login")),
            "fix-login",
            project
        ));
        assert!(ran_in(
            &call_in(Some("ws_1"), Some("fix-login")),
            "ws_1",
            project
        ));
        assert!(!ran_in(
            &call_in(Some("ws_1"), Some("fix-login")),
            "main",
            project
        ));
    }

    fn entry(id: &str, slug: &str, root: &str) -> ProjectEntry {
        ProjectEntry::directory(
            id.to_owned(),
            slug.to_owned(),
            slug.to_owned(),
            PathBuf::from(root),
        )
    }

    #[test]
    fn a_project_belongs_here_when_one_of_its_locations_is_this_machine() {
        let remote = views(json!([
            // The default is another machine, and this one holds a copy too.
            listed_project(
                "prj_shared",
                "shared",
                json!({
                    "repoUrl": "https://github.com/acme/shared.git",
                    "defaultBranch": "main",
                    "locations": [
                        listed_location(Some("dev_elsewhere"), "desktop", json!({ "default": true, "localPath": "/elsewhere/shared" })),
                        listed_location(Some("dev_here"), "laptop", json!({ "localPath": "/here/shared" })),
                    ],
                })
            ),
            // Chosen as a location, not cloned yet, and known here already.
            listed_project(
                "prj_pending",
                "pending",
                json!({
                    "locations": [
                        listed_location(Some("dev_elsewhere"), "desktop", json!({ "default": true })),
                        listed_location(Some("dev_here"), "laptop", json!({ "status": "pending", "state": "not cloned" })),
                    ],
                })
            ),
            // Being cloned right now, by a call that has not finished.
            listed_project(
                "prj_cloning",
                "cloning",
                json!({
                    "locations": [
                        listed_location(Some("dev_here"), "laptop", json!({ "status": "cloning", "localPath": "/here/half" })),
                    ],
                })
            ),
            // Lives on another machine and on Exeora Cloud, not here.
            listed_project(
                "prj_away",
                "away",
                json!({
                    "locations": [
                        listed_location(Some("dev_elsewhere"), "desktop", json!({ "default": true })),
                        listed_location(None, "cloud", json!({ "kind": "cloud" })),
                    ],
                })
            ),
            // From a gateway that lists no locations: where it is, is `deviceId`.
            listed_project(
                "prj_legacy",
                "legacy",
                json!({ "deviceId": "dev_here", "localPath": "/here/legacy" })
            ),
            listed_project("prj_legacy_away", "legacy-away", json!({})),
        ]));
        let local = [
            entry("prj_pending", "pending", "/here/pending"),
            entry("prj_away", "away", "/here/away"),
            entry("prj_gone", "gone", "/here/gone"),
        ];

        let next = projects_on_this_machine("dev_here", &remote, &local);
        let roots: Vec<_> = next
            .iter()
            .map(|entry| (entry.id.as_str(), entry.root.to_string_lossy().into_owned()))
            .collect();
        assert_eq!(
            roots,
            [
                ("prj_shared", "/here/shared".to_owned()),
                ("prj_pending", "/here/pending".to_owned()),
                ("prj_legacy", "/here/legacy".to_owned()),
            ]
        );
        assert_eq!(
            next[0].repo_url.as_deref(),
            Some("https://github.com/acme/shared.git")
        );
        assert_eq!(next[0].default_branch.as_deref(), Some("main"));
    }

    #[tokio::test]
    async fn sync_tells_the_gateway_the_repository_of_a_project_it_knows_as_a_directory() {
        let temp = tempdir().expect("temp directory");
        let checkout = fs::canonicalize(temp.path()).expect("path").join("api");
        fs::create_dir(&checkout).expect("checkout");
        git(&checkout, &["init", "--quiet"]);
        git(
            &checkout,
            &["remote", "add", "origin", "git@github.com:Acme/API.git"],
        );
        git(
            &checkout,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/trunk",
            ],
        );
        let plain = fs::canonicalize(temp.path()).expect("path").join("notes");
        fs::create_dir(&plain).expect("directory");

        let mut config = ConfigStore::load_from(temp.path().join("config.json")).expect("config");
        config.data_mut().device_id = Some("dev_here".to_owned());
        config.upsert_project(entry("prj_api", "api", &checkout.to_string_lossy()));
        config.upsert_project(entry("prj_notes", "notes", &plain.to_string_lossy()));
        config.save().expect("save");

        let api_path = checkout.to_string_lossy().into_owned();
        let notes_path = plain.to_string_lossy().into_owned();
        let taught = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let heard = taught.clone();
        let gateway = Gateway::start(move |method, path, _| match (method, path) {
            ("GET", "/api/devices") => (
                200,
                json!([{ "id": "dev_here", "name": "laptop", "platform": "linux", "cliVersion": null, "online": true, "lastSeenAt": null, "revokedAt": null }]),
            ),
            ("GET", "/api/projects") => {
                let known = heard.load(std::sync::atomic::Ordering::SeqCst);
                (
                    200,
                    json!([
                        listed_project("prj_api", "api", json!({
                            "deviceId": "dev_here",
                            "localPath": api_path,
                            "repoUrl": if known { json!("https://github.com/Acme/API.git") } else { Value::Null },
                            "defaultBranch": if known { json!("trunk") } else { Value::Null },
                            "locations": [listed_location(Some("dev_here"), "laptop", json!({ "default": true, "localPath": api_path }))],
                        })),
                        listed_project("prj_notes", "notes", json!({
                            "deviceId": "dev_here",
                            "localPath": notes_path,
                            "locations": [listed_location(Some("dev_here"), "laptop", json!({ "default": true, "localPath": notes_path }))],
                        })),
                    ]),
                )
            }
            ("POST", "/api/projects") => {
                heard.store(true, std::sync::atomic::Ordering::SeqCst);
                (
                    200,
                    json!({ "id": "prj_api", "slug": "api", "name": "api", "location": "updated" }),
                )
            }
            _ => (404, json!({ "error": "not_found" })),
        })
        .await;

        sync_command(&mut config, &gateway.api().await)
            .await
            .expect("sync");

        let sent = gateway.received_as("POST", "/api/projects");
        assert_eq!(sent.len(), 1, "only the checkout with a remote is told");
        assert_eq!(
            sent[0].body,
            json!({
                "deviceId": "dev_here",
                "name": "api",
                "slug": "api",
                "localPath": checkout.to_string_lossy(),
                "repoUrl": "https://github.com/Acme/API.git",
                "defaultBranch": "trunk",
            })
        );
        let saved = ConfigStore::load_from(config.path().to_path_buf()).expect("config");
        let api_entry = saved.find_project("prj_api").expect("entry");
        assert_eq!(
            api_entry.repo_url.as_deref(),
            Some("https://github.com/Acme/API.git")
        );
        assert_eq!(api_entry.default_branch.as_deref(), Some("trunk"));
        assert!(
            saved
                .find_project("prj_notes")
                .expect("entry")
                .repo_url
                .is_none()
        );

        // Once the gateway knows, the next run has nothing to say.
        sync_command(&mut config, &gateway.api().await)
            .await
            .expect("sync");
        assert_eq!(gateway.received_as("POST", "/api/projects").len(), 1);
    }

    #[tokio::test]
    async fn sync_takes_the_slug_the_gateway_stored_for_a_pending_workspace() {
        let temp = tempdir().expect("temp directory");
        let root = fs::canonicalize(temp.path()).expect("path");
        let mut config = ConfigStore::load_from(temp.path().join("config.json")).expect("config");
        config.data_mut().device_id = Some("dev_here".to_owned());
        config.upsert_project(entry("prj_api", "api", &root.to_string_lossy()));
        config.upsert_workspace(WorkspaceEntry {
            id: "wsp_fix".to_owned(),
            project_id: "prj_api".to_owned(),
            slug: "fix-login".to_owned(),
            name: "fix/login".to_owned(),
            branch: Some("fix/login".to_owned()),
            git_root: root.join("fix-login"),
            root: root.join("fix-login"),
            managed: true,
            sync_state: WorkspaceSyncState::PendingUpsert,
        });
        config.save().expect("save");
        let project_path = root.to_string_lossy().into_owned();
        let gateway = Gateway::start(move |method, path, body| match (method, path) {
            ("GET", "/api/devices") => (
                200,
                json!([{ "id": "dev_here", "name": "laptop", "platform": "linux", "cliVersion": null, "online": true, "lastSeenAt": null, "revokedAt": null }]),
            ),
            ("GET", "/api/projects") => (
                200,
                json!([listed_project("prj_api", "api", json!({
                    "deviceId": "dev_elsewhere",
                    "locations": [
                        listed_location(Some("dev_elsewhere"), "desktop", json!({ "default": true })),
                        listed_location(Some("dev_here"), "laptop", json!({ "localPath": project_path })),
                    ],
                }))]),
            ),
            ("PUT", "/api/projects/prj_api/workspaces/wsp_fix") => (
                200,
                json!({
                    "id": "wsp_fix", "projectId": "prj_api", "slug": "fix-login-laptop",
                    "name": "fix/login", "branch": body["branch"], "localPath": body["localPath"],
                    "managed": true, "deviceId": body["deviceId"], "cloud": false,
                    "machine": "laptop", "createdAt": 1, "updatedAt": 1,
                }),
            ),
            _ => (404, json!({ "error": "not_found" })),
        })
        .await;

        sync_command(&mut config, &gateway.api().await)
            .await
            .expect("sync");

        let sent = gateway.received_as("PUT", "/api/projects/prj_api/workspaces/wsp_fix");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].body["deviceId"], "dev_here");
        assert_eq!(sent[0].body["slug"], "fix-login");
        let saved = ConfigStore::load_from(config.path().to_path_buf()).expect("config");
        assert_eq!(saved.data().workspaces.len(), 1);
        assert_eq!(saved.data().workspaces[0].slug, "fix-login-laptop");
        assert_eq!(
            saved.data().workspaces[0].sync_state,
            WorkspaceSyncState::Active
        );
        // The project stayed, though its default location is another machine.
        assert!(saved.find_project("prj_api").is_some());
    }

    fn machine_with_a_workspace(temp: &Path) -> ConfigStore {
        let mut config = ConfigStore::load_from(temp.join("config.json")).expect("config");
        config.data_mut().device_id = Some("dev_here".to_owned());
        config.data_mut().device_name = Some("laptop".to_owned());
        config.upsert_project(entry("prj_api", "api", "/code/api"));
        config.upsert_project(entry("prj_web", "web", "/code/web"));
        for (id, project, slug, state) in [
            (
                "wsp_fix",
                "prj_api",
                "fix-login",
                WorkspaceSyncState::Active,
            ),
            (
                "wsp_new",
                "prj_web",
                "new-page",
                WorkspaceSyncState::PendingUpsert,
            ),
        ] {
            config.upsert_workspace(WorkspaceEntry {
                id: id.to_owned(),
                project_id: project.to_owned(),
                slug: slug.to_owned(),
                name: slug.to_owned(),
                branch: Some(slug.to_owned()),
                git_root: PathBuf::from(format!("/work/{slug}")),
                root: PathBuf::from(format!("/work/{slug}")),
                managed: true,
                sync_state: state,
            });
        }
        config.save().expect("save");
        config
    }

    /// The keys `exeora workspace list --json` printed in 0.17.0, which
    /// was the `WorkspaceEntry` of the config as it was written.
    const WORKSPACE_KEYS_0_17: [&str; 9] = [
        "id",
        "projectId",
        "slug",
        "name",
        "branch",
        "gitRoot",
        "root",
        "managed",
        "syncState",
    ];

    fn has_every_key(row: &Value, keys: &[&str]) {
        for key in keys {
            assert!(row.get(key).is_some(), "{key} is missing from {row}");
        }
    }

    #[tokio::test]
    async fn lists_the_workspaces_of_this_machine_when_the_gateway_is_out_of_reach() {
        let temp = tempdir().expect("temp directory");
        let config = machine_with_a_workspace(temp.path());
        let gone = Gateway::gone();
        let unwell = Gateway::start(|_, _, _| (503, json!({ "error": "unavailable" }))).await;

        for api in [gone.api().await, unwell.api().await] {
            let listing = workspace_listing(&config, &api, None, true, true)
                .await
                .expect("what this machine knows");
            assert!(
                listing
                    .notice
                    .as_deref()
                    .is_some_and(|notice| notice.contains("could not be reached")
                        && notice.contains("what this machine knows"))
            );
            // Each project's root, named in full, and then its workspaces.
            assert_eq!(
                listing.items,
                [
                    json!({
                        "kind": "root", "selector": "main@laptop", "id": null,
                        "projectId": "prj_api", "slug": "main@laptop", "name": "main",
                        "branch": null, "gitRoot": "/code/api", "root": "/code/api",
                        "localPath": "/code/api", "managed": false, "syncState": null,
                        "deviceId": "dev_here", "machine": "laptop", "location": "laptop",
                        "cloud": false, "default": false, "projectSlug": "api",
                        "thisMachine": true, "offline": true,
                    }),
                    json!({
                        "kind": "workspace", "selector": "fix-login", "id": "wsp_fix",
                        "projectId": "prj_api", "slug": "fix-login", "name": "fix-login",
                        "branch": "fix-login", "gitRoot": "/work/fix-login",
                        "root": "/work/fix-login", "localPath": "/work/fix-login",
                        "managed": true, "syncState": "active", "deviceId": "dev_here",
                        "machine": "laptop", "location": "laptop", "cloud": false,
                        "projectSlug": "api", "thisMachine": true, "offline": true,
                    }),
                    json!({
                        "kind": "root", "selector": "main@laptop", "id": null,
                        "projectId": "prj_web", "slug": "main@laptop", "name": "main",
                        "branch": null, "gitRoot": "/code/web", "root": "/code/web",
                        "localPath": "/code/web", "managed": false, "syncState": null,
                        "deviceId": "dev_here", "machine": "laptop", "location": "laptop",
                        "cloud": false, "default": false, "projectSlug": "web",
                        "thisMachine": true, "offline": true,
                    }),
                    json!({
                        "kind": "workspace", "selector": "new-page", "id": "wsp_new",
                        "projectId": "prj_web", "slug": "new-page", "name": "new-page",
                        "branch": "new-page", "gitRoot": "/work/new-page",
                        "root": "/work/new-page", "localPath": "/work/new-page",
                        "managed": true, "syncState": "pendingUpsert", "deviceId": "dev_here",
                        "machine": "laptop", "location": "laptop", "cloud": false,
                        "projectSlug": "web", "thisMachine": true, "offline": true,
                    }),
                ]
            );
            for row in &listing.items {
                has_every_key(row, &WORKSPACE_KEYS_0_17);
            }
            assert_eq!(listing.lines.len(), 4);
            assert!(listing.lines[0].starts_with("main@laptop "));
            assert!(listing.lines[1].contains("laptop (this machine)"));
            assert!(listing.lines[3].ends_with("[pendingupsert]"));
        }

        let one = workspace_listing(&config, &gone.api().await, Some("web"), false, true)
            .await
            .expect("what this machine knows");
        assert_eq!(one.items.len(), 2);
        assert_eq!(one.items[0]["slug"], "main@laptop");
        assert_eq!(one.items[1]["slug"], "new-page");
        // A project this machine does not have cannot be listed from here.
        assert!(
            workspace_listing(&config, &gone.api().await, Some("other"), false, true)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn lists_a_root_for_each_location_that_holds_a_copy_and_then_the_workspaces() {
        let temp = tempdir().expect("temp directory");
        let config = machine_with_a_workspace(temp.path());
        let gateway = Gateway::start(|_, path, _| match path {
            "/api/projects" => (
                200,
                json!([listed_project("prj_api", "api", json!({
                    "deviceId": "dev_desktop",
                    "locations": [
                        listed_location(Some("dev_desktop"), "desktop", json!({ "default": true, "localPath": "/home/me/exeora/api" })),
                        listed_location(Some("dev_here"), "laptop", json!({ "localPath": "/code/api" })),
                        // Chosen and not cloned, being cloned, failed, removed:
                        // none of them has a root to name.
                        listed_location(Some("dev_a"), "chosen", json!({ "status": "pending", "state": "not cloned" })),
                        listed_location(Some("dev_b"), "cloning", json!({ "status": "cloning", "state": "setting up" })),
                        listed_location(Some("dev_c"), "broken", json!({ "status": "error", "state": "failed" })),
                        listed_location(Some("dev_d"), "sold", json!({ "state": "removed" })),
                        // Exeora Cloud holding workspaces and no root.
                        listed_location(None, "cloud", json!({ "kind": "cloud", "name": "Exeora Cloud", "state": "asleep" })),
                    ],
                }))]),
            ),
            "/api/projects/prj_api/workspaces" => (
                200,
                json!([
                    {
                        "id": "wsp_fix", "projectId": "prj_api", "slug": "fix-login",
                        "name": "fix/login", "branch": "fix/login", "localPath": "/work/fix-login",
                        "managed": true, "deviceId": "dev_here", "cloud": false,
                        "machine": "laptop", "createdAt": 10, "updatedAt": 20,
                    },
                    {
                        "id": "wsp_away", "projectId": "prj_api", "slug": "fix-login-desktop",
                        "name": "fix/login", "branch": "fix/login",
                        "localPath": "/home/me/work/fix-login", "managed": true,
                        "deviceId": "dev_desktop", "cloud": false, "machine": "desktop",
                        "createdAt": 11, "updatedAt": 21,
                    },
                ]),
            ),
            _ => (404, json!({ "error": "not_found" })),
        })
        .await;

        let listing = workspace_listing(&config, &gateway.api().await, Some("api"), false, true)
            .await
            .expect("listing");
        assert!(listing.notice.is_none());
        let selectors: Vec<_> = listing
            .items
            .iter()
            .map(|row| {
                (
                    row["kind"].as_str().unwrap_or_default(),
                    row["selector"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            selectors,
            [
                ("root", "main"),
                ("root", "main@laptop"),
                ("workspace", "fix-login"),
                ("workspace", "fix-login-desktop"),
            ]
        );
        for row in &listing.items {
            has_every_key(row, &WORKSPACE_KEYS_0_17);
        }

        // The root of the default location, which is another machine.
        assert_eq!(
            listing.items[0],
            json!({
                "kind": "root", "selector": "main", "id": null, "projectId": "prj_api",
                "slug": "main", "name": "main", "branch": null, "gitRoot": null, "root": null,
                "localPath": "/home/me/exeora/api", "managed": false, "syncState": null,
                "deviceId": "dev_desktop", "machine": "desktop", "location": "desktop",
                "cloud": false, "default": true, "projectSlug": "api", "thisMachine": false,
            })
        );
        // The root here, where the config says it is.
        assert_eq!(listing.items[1]["root"], "/code/api");
        assert_eq!(listing.items[1]["gitRoot"], "/code/api");
        assert_eq!(listing.items[1]["thisMachine"], true);
        assert_eq!(listing.items[1]["default"], false);

        // A workspace of this machine: every key of 0.17.0 with the value
        // the config holds, beside what the gateway says.
        assert_eq!(
            listing.items[2],
            json!({
                "kind": "workspace", "selector": "fix-login", "id": "wsp_fix",
                "projectId": "prj_api", "slug": "fix-login", "name": "fix/login",
                "branch": "fix/login", "gitRoot": "/work/fix-login", "root": "/work/fix-login",
                "localPath": "/work/fix-login", "managed": true, "syncState": "active",
                "deviceId": "dev_here", "machine": "laptop", "location": "laptop",
                "cloud": false, "projectSlug": "api", "thisMachine": true,
                "createdAt": 10, "updatedAt": 20,
            })
        );
        // One on another machine has no directory here.
        assert_eq!(listing.items[3]["root"], json!(null));
        assert_eq!(listing.items[3]["gitRoot"], json!(null));
        assert_eq!(listing.items[3]["syncState"], json!(null));
        assert_eq!(listing.items[3]["localPath"], "/home/me/work/fix-login");
        assert_eq!(listing.items[3]["location"], "desktop");

        assert_eq!(listing.lines.len(), 4);
        assert!(listing.lines[0].starts_with("main "));
        assert!(listing.lines[0].contains(" desktop "));
        assert!(listing.lines[1].starts_with("main@laptop "));
        assert!(listing.lines[1].contains("laptop (this machine)"));
        assert!(listing.lines[3].starts_with("fix-login-desktop "));
    }

    #[tokio::test]
    async fn json_holds_only_workspaces_unless_the_roots_are_asked_for() {
        let temp = tempdir().expect("temp directory");
        let config = machine_with_a_workspace(temp.path());
        let online = Gateway::start(|_, path, _| match path {
            "/api/projects" => (
                200,
                json!([listed_project("prj_api", "api", json!({
                    "deviceId": "dev_here",
                    "locations": [
                        listed_location(Some("dev_here"), "laptop", json!({ "default": true, "localPath": "/code/api" })),
                        listed_location(Some("dev_desktop"), "desktop", json!({ "localPath": "/home/me/exeora/api" })),
                    ],
                }))]),
            ),
            _ => (200, json!([])),
        })
        .await;
        let offline = Gateway::gone();

        for api in [online.api().await, offline.api().await] {
            let plain = workspace_listing(&config, &api, Some("api"), false, false)
                .await
                .expect("listing");
            // What a script written for 0.17.0 reads: workspaces, each with
            // an id that is a string and every key it knew.
            assert_eq!(plain.items.len(), 1);
            for row in &plain.items {
                assert_eq!(row["kind"], "workspace");
                assert!(row["id"].is_string(), "{row}");
                has_every_key(row, &WORKSPACE_KEYS_0_17);
            }
            assert_eq!(plain.items[0]["id"], "wsp_fix");

            let with_roots = workspace_listing(&config, &api, Some("api"), false, true)
                .await
                .expect("listing");
            let roots: Vec<_> = with_roots
                .items
                .iter()
                .filter(|row| row["kind"] == "root")
                .collect();
            assert!(!roots.is_empty());
            for root in roots {
                assert_eq!(root["id"], json!(null));
                assert!(
                    root["selector"]
                        .as_str()
                        .is_some_and(|selector| selector.starts_with("main"))
                );
            }
            assert_eq!(
                with_roots.items.len(),
                plain.items.len() + with_roots.lines.len() - 1
            );
            // The table shows the roots whether or not they were asked for.
            assert_eq!(plain.lines, with_roots.lines);
            assert!(plain.lines[0].starts_with("main"));
        }
    }

    #[test]
    fn a_machine_is_printed_with_the_keys_of_0_17_beside_the_gateways() {
        let listed = json!({
            "deviceId": "dev_here", "kind": "local", "name": "laptop", "platform": "linux",
            "cliVersion": "0.18.0", "online": true, "state": "online", "lastSeenAt": 123,
            "createdAt": 100, "revokedAt": null,
            "projects": [{ "projectId": "prj_a", "slug": "alpha", "name": "Alpha", "localPath": "/code/alpha", "status": "ready", "default": true, "workspaces": 2 }],
        });
        let item = machine_item(listed.clone(), Some("dev_here"));
        // What 0.17.0 printed, key by key.
        assert_eq!(item["id"], "dev_here");
        assert_eq!(item["name"], "laptop");
        assert_eq!(item["platform"], "linux");
        assert_eq!(item["cliVersion"], "0.18.0");
        assert_eq!(item["online"], true);
        assert_eq!(item["lastSeenAt"], 123);
        assert_eq!(item["revokedAt"], json!(null));
        assert_eq!(item["thisMachine"], true);
        // And everything the gateway said is still there.
        for (key, value) in listed.as_object().expect("an object") {
            assert_eq!(&item[key], value, "{key}");
        }

        // A machine that was revoked was never online in 0.17.0.
        let revoked = machine_item(
            json!({ "deviceId": "dev_old", "kind": "local", "name": "old", "online": true, "revokedAt": 5 }),
            Some("dev_here"),
        );
        assert_eq!(revoked["id"], "dev_old");
        assert_eq!(revoked["online"], false);
        assert_eq!(revoked["thisMachine"], false);
        assert_eq!(revoked["revokedAt"], 5);
        for key in ["platform", "cliVersion", "lastSeenAt"] {
            assert!(revoked.get(key).is_some(), "{key}");
        }
    }

    #[tokio::test]
    async fn a_refusal_is_not_answered_with_what_this_machine_knows() {
        let temp = tempdir().expect("temp directory");
        let config = machine_with_a_workspace(temp.path());
        for status in [401, 403, 404] {
            let gateway =
                Gateway::start(move |_, _, _| (status, json!({ "error": "refused" }))).await;
            assert!(
                workspace_listing(&config, &gateway.api().await, None, true, true)
                    .await
                    .is_err(),
                "{status}"
            );
        }
        // The gateway answers, and its workspaces are listed without a notice.
        let gateway = Gateway::start(|_, path, _| match path {
            "/api/projects" => (200, json!([listed_project("prj_api", "api", json!({}))])),
            _ => (200, json!([])),
        })
        .await;
        let listing = workspace_listing(&config, &gateway.api().await, None, true, true)
            .await
            .expect("listing");
        assert!(listing.notice.is_none());
        assert_eq!(
            listing.items.len(),
            1,
            "the one the gateway has not heard of"
        );
        assert!(listing.items[0].get("offline").is_none());
    }

    #[test]
    fn lists_the_project_that_was_named_or_all_of_them() {
        let temp = tempdir().expect("temp directory");
        let config = ConfigStore::load_from(temp.path().join("config.json")).expect("config");
        let remote = views(json!([
            listed_project("prj_a", "alpha", json!({})),
            listed_project("prj_b", "beta", json!({})),
        ]));
        let slugs = |project: Option<&str>, all: bool| {
            listed_projects(&config, &remote, project, all).map(|found| {
                found
                    .iter()
                    .map(|project| project.slug.clone())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(slugs(Some("BETA"), false).expect("found"), ["beta"]);
        assert_eq!(slugs(Some("prj_a"), false).expect("found"), ["alpha"]);
        assert_eq!(slugs(None, true).expect("found"), ["alpha", "beta"]);
        assert!(slugs(Some("gamma"), false).is_err());
    }

    #[test]
    fn describes_a_machine_by_what_it_is_doing() {
        let machine =
            |value: Value| -> MachineView { serde_json::from_value(value).expect("machine") };
        let laptop = machine(json!({
            "deviceId": "dev_here", "kind": "local", "name": "laptop", "platform": "linux",
            "cliVersion": "0.18.0", "online": true, "state": "online", "lastSeenAt": 1,
            "createdAt": 1, "revokedAt": null,
            "projects": [
                { "projectId": "prj_a", "slug": "alpha", "name": "Alpha", "localPath": "/code/alpha", "status": "ready", "default": true, "workspaces": 2 },
                { "projectId": "prj_b", "slug": "beta", "name": "Beta", "localPath": null, "status": "pending", "default": false, "workspaces": 0 },
            ],
        }));
        assert_eq!(
            describe_machine(&laptop, Some("dev_here")),
            "laptop                   local  online      linux  alpha* +2, beta [pending]  (this machine)"
        );
        // A cloud machine that is not connected is asleep, which is what it
        // is for, and never offline.
        let cloud = machine(json!({
            "deviceId": "dev_cloud", "kind": "cloud", "name": "alpha-fix", "platform": "linux",
            "cliVersion": "0.18.0", "online": false, "state": "asleep", "lastSeenAt": 1,
            "createdAt": 1, "revokedAt": null,
            "project": { "id": "prj_a", "slug": "alpha", "name": "Alpha" },
            "workspace": { "id": "wsp_1", "slug": "fix", "branch": "fix/login" },
            "status": "ready", "step": null, "error": null,
        }));
        assert_eq!(
            describe_machine(&cloud, Some("dev_here")),
            "alpha-fix                cloud  asleep      alpha/fix (fix/login)"
        );
    }

    #[test]
    fn reads_the_folder_somebody_typed() {
        let suggested = Path::new("/home/me/exeora");
        assert_eq!(
            projects_root_from("", suggested).expect("path"),
            PathBuf::from("/home/me/exeora")
        );
        let absolute = std::env::temp_dir().join("code");
        assert_eq!(
            projects_root_from(&absolute.to_string_lossy(), suggested).expect("path"),
            absolute
        );
        if let Some(home) = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
            assert_eq!(
                projects_root_from("~/code", suggested).expect("path"),
                PathBuf::from(&home).join("code")
            );
            assert_eq!(
                projects_root_from("~", suggested).expect("path"),
                PathBuf::from(&home)
            );
        }
    }

    #[test]
    fn rejects_home_root_and_files_as_project_boundaries() {
        let temp = tempdir().expect("temp directory");
        let home = temp.path().to_path_buf();
        assert!(validate_project_root(home.clone(), Some(&home)).is_err());

        let file = home.join("file.txt");
        fs::write(&file, "not a directory").expect("fixture");
        assert!(validate_project_root(file, None).is_err());

        let filesystem_root = home
            .ancestors()
            .last()
            .map(PathBuf::from)
            .expect("filesystem root");
        assert!(validate_project_root(filesystem_root, None).is_err());
    }

    #[test]
    fn accepts_a_regular_project_directory() {
        let temp = tempdir().expect("temp directory");
        let project = temp.path().join("project");
        fs::create_dir(&project).expect("fixture");
        assert_eq!(
            validate_project_root(project.clone(), Some(temp.path())).expect("valid project"),
            project
        );
    }

    /// A repository whose last machine was removed, as the gateway lists
    /// it: `deviceId` names no machine of the account.
    fn homeless(id: &str, slug: &str) -> Value {
        listed_project(
            id,
            slug,
            json!({
                "deviceId": "dev_none_abc",
                "nowhere": true,
                "repoUrl": format!("https://github.com/acme/{slug}.git"),
                "defaultBranch": "main",
            }),
        )
    }

    /// One that is on Exeora Cloud and nowhere else, after the instance of
    /// its root was destroyed.
    fn released(id: &str, slug: &str) -> Value {
        let mut project = homeless(id, slug);
        project["locations"] = json!([listed_location(
            None,
            "cloud",
            json!({
                "kind": "cloud", "name": "Exeora Cloud", "default": true,
                "online": false, "state": "no instance",
            })
        )]);
        project
    }

    fn this_machine_as_listed() -> Value {
        json!([{ "id": "dev_here", "name": "laptop", "platform": "linux", "cliVersion": null, "online": true, "lastSeenAt": null, "revokedAt": null }])
    }

    #[test]
    fn a_project_that_lives_nowhere_is_not_on_this_machine() {
        let mut odd = homeless("prj_odd", "odd");
        // Whatever `deviceId` holds, a project that lives nowhere has no
        // default machine, and a listing with no locations is not read as
        // one from a gateway older than locations.
        odd["deviceId"] = json!("dev_here");
        let remote = views(json!([
            homeless("prj_api", "api"),
            released("prj_web", "web"),
            odd,
        ]));
        let local = [
            entry("prj_api", "api", "/here/api"),
            entry("prj_web", "web", "/here/web"),
            entry("prj_odd", "odd", "/here/odd"),
        ];
        assert_eq!(projects_on_this_machine("dev_here", &remote, &local), []);
    }

    #[tokio::test]
    async fn sync_forgets_here_a_project_that_lives_nowhere_and_removes_nothing() {
        let temp = tempdir().expect("temp directory");
        let mut config = ConfigStore::load_from(temp.path().join("config.json")).expect("config");
        config.data_mut().device_id = Some("dev_here".to_owned());
        config.upsert_project(entry("prj_api", "api", "/code/api"));
        config.upsert_project(entry("prj_notes", "notes", "/code/notes"));
        config.save().expect("save");
        let gateway = Gateway::start(|method, path, _| match (method, path) {
            ("GET", "/api/devices") => (200, this_machine_as_listed()),
            ("GET", "/api/projects") => (
                200,
                json!([
                    // Taken off this machine, which was the only place it lived.
                    homeless("prj_api", "api"),
                    listed_project("prj_notes", "notes", json!({
                        "deviceId": "dev_here",
                        "locations": [listed_location(Some("dev_here"), "laptop", json!({ "default": true, "localPath": "/code/notes" }))],
                    })),
                ]),
            ),
            _ => (500, json!({ "error": "unexpected" })),
        })
        .await;

        sync_command(&mut config, &gateway.api().await)
            .await
            .expect("sync");

        let saved = ConfigStore::load_from(config.path().to_path_buf()).expect("config");
        let slugs: Vec<_> = saved
            .data()
            .projects
            .iter()
            .map(|entry| entry.slug.as_str())
            .collect();
        assert_eq!(slugs, ["notes"]);
        // It was read and nothing else: the project is the account's, and
        // this machine no longer holding it removes nothing there.
        assert!(
            gateway
                .received()
                .iter()
                .all(|request| request.method == "GET"),
            "{:?}",
            gateway.received()
        );
    }

    #[tokio::test]
    async fn a_machine_that_was_deleted_forgets_what_it_held_and_says_what_stays() {
        let temp = tempdir().expect("temp directory");
        let mut config = ConfigStore::load_from(temp.path().join("config.json")).expect("config");
        config.data_mut().device_id = Some("dev_here".to_owned());
        config.data_mut().device_name = Some("laptop".to_owned());
        config.upsert_project(entry("prj_api", "api", "/code/api"));
        config.save().expect("save");
        let gateway = Gateway::start(|method, path, _| match (method, path) {
            // The machine is gone, and the repository it held lives nowhere.
            ("GET", "/api/devices") => (200, json!([])),
            ("GET", "/api/projects") => (200, json!([homeless("prj_api", "api")])),
            _ => (500, json!({ "error": "unexpected" })),
        })
        .await;

        sync_command(&mut config, &gateway.api().await)
            .await
            .expect("sync");

        let saved = ConfigStore::load_from(config.path().to_path_buf()).expect("config");
        assert_eq!(saved.data().device_id, None);
        assert!(saved.data().projects.is_empty());
        assert!(
            gateway
                .received()
                .iter()
                .all(|request| request.method == "GET")
        );

        let said = machine_was_deleted(1);
        assert_eq!(
            said,
            "This machine was deleted from the dashboard. Forgot its registration and the 1 project(s) it held, on this machine only: no file was deleted. A project with a repository is still in your account, where it lives in its other locations or nowhere. Run `exeora connect` to register this machine again, then `exeora project add .` in a checkout to make it a location of its project."
        );
    }

    #[tokio::test]
    async fn a_project_that_lives_nowhere_is_listed_with_no_root_and_the_way_back() {
        let temp = tempdir().expect("temp directory");
        let mut config = ConfigStore::load_from(temp.path().join("config.json")).expect("config");
        config.data_mut().device_id = Some("dev_here".to_owned());
        config.data_mut().device_name = Some("laptop".to_owned());
        config.save().expect("save");
        let gateway = Gateway::start(|_, path, _| match path {
            "/api/projects" => (
                200,
                json!([homeless("prj_api", "api"), released("prj_web", "web")]),
            ),
            // The instance of a workspace outlives the one of the root.
            "/api/projects/prj_web/workspaces" => (
                200,
                json!([{
                    "id": "wsp_fix", "projectId": "prj_web", "slug": "fix-login",
                    "name": "fix/login", "branch": "fix/login", "localPath": "/workspace",
                    "managed": true, "deviceId": "dev_cloud_fix", "cloud": true,
                    "machine": "web-fix-login", "createdAt": 10, "updatedAt": 20,
                }]),
            ),
            "/api/projects/prj_api/workspaces" => (200, json!([])),
            _ => (404, json!({ "error": "not_found" })),
        })
        .await;
        let api = gateway.api().await;

        let listing = workspace_listing(&config, &api, None, true, true)
            .await
            .expect("listing");
        assert_eq!(
            listing.lines,
            [
                "api lives nowhere at the moment. Give it a place: run `exeora project add .` in a checkout of it, or `exeora project locations add api --on <machine|cloud>`.".to_owned(),
                format!(
                    "{:<24} {:<18} {:<32} -",
                    "main", "web", "Exeora Cloud (no instance)"
                ),
                format!(
                    "{:<24} {:<18} {:<32} fix/login",
                    "fix-login", "web", "Exeora Cloud"
                ),
            ]
        );
        // No instance holds a root, so `--roots` has none to print.
        let kinds: Vec<_> = listing
            .items
            .iter()
            .map(|row| (row["kind"].clone(), row["selector"].clone()))
            .collect();
        assert_eq!(kinds, [(json!("workspace"), json!("fix-login"))]);
        for line in &listing.lines {
            assert!(!line.contains("dev_none"), "{line}");
            assert!(!line.contains("unknown machine"), "{line}");
        }

        // Asked for by name, it is found and said to live nowhere.
        let one = workspace_listing(&config, &api, Some("api"), false, false)
            .await
            .expect("listing");
        assert!(one.items.is_empty());
        assert_eq!(one.lines.len(), 1);
        assert!(one.lines[0].starts_with("api lives nowhere at the moment."));
    }

    #[tokio::test]
    async fn a_workspace_elsewhere_is_asked_of_a_place_the_project_lives_in() {
        let temp = tempdir().expect("temp directory");
        let mut config = ConfigStore::load_from(temp.path().join("config.json")).expect("config");
        config.data_mut().device_id = Some("dev_here".to_owned());
        config.data_mut().device_name = Some("laptop".to_owned());
        config.save().expect("save");
        let gateway = Gateway::start(|method, path, _| match (method, path) {
            ("GET", "/api/projects") => (200, json!([homeless("prj_api", "api")])),
            _ => (500, json!({ "error": "unexpected" })),
        })
        .await;
        let api = gateway.api().await;

        let error = another_location(&config, &api, Some("api"), "desktop")
            .await
            .expect_err("it lives nowhere");
        assert_eq!(
            error.to_string(),
            "api lives nowhere at the moment. Give it a place with `exeora project locations add api --on desktop`: the first machine a project is given becomes its default location."
        );

        // Exeora Cloud takes any repository, and asking for a workspace
        // there is what gives the project a place again.
        let (project, place) = another_location(&config, &api, Some("api"), "cloud")
            .await
            .expect("asked")
            .expect("somewhere else");
        assert_eq!(project.id, "prj_api");
        assert_eq!(place, "cloud");

        // This machine is handled here, where the project is looked for.
        assert!(
            another_location(&config, &api, Some("api"), "here")
                .await
                .expect("asked")
                .is_none()
        );
    }

    #[test]
    fn the_calls_of_a_project_that_lives_nowhere_are_still_its_own() {
        // No location at all: a call to the root is recorded as `main`.
        let projects = views(json!([homeless("prj_api", "api")]));
        let project = projects.first();
        assert!(ran_in(&call_in(None, None), "main", project));
        assert!(ran_in(&call_in(None, Some("main")), "main", project));
        assert!(ran_in(
            &call_in(Some("ws_1"), Some("fix-login")),
            "fix-login",
            project
        ));
        // The root of a machine that is gone is named in full to be found.
        assert!(!ran_in(
            &call_in(None, Some("main@laptop")),
            "main",
            project
        ));
        assert!(ran_in(
            &call_in(None, Some("main@laptop")),
            "main@laptop",
            project
        ));

        // Exeora Cloud with no instance is the default all the same.
        let projects = views(json!([released("prj_api", "api")]));
        assert!(ran_in(
            &call_in(None, Some("main@cloud")),
            "main",
            projects.first()
        ));
    }

    /// What the scripts of a project leave running in a cloud machine stays.
    #[test]
    fn only_the_connect_of_a_persons_machine_has_a_guard() {
        let serves = |args: &[&str], cloud| {
            let args = ["exeora"].iter().chain(args);
            Cli::try_parse_from(args).unwrap().serves_a_person(cloud)
        };
        assert!(serves(&["connect"], false));
        assert!(serves(&["--json", "connect", "--yes"], false));
        assert!(!serves(&["connect", "--cloud"], false));
        assert!(!serves(&["connect"], true));
        assert!(!serves(&["status"], false));
    }
}
