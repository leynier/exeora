use crate::{
    api::ApiClient,
    config::{ConfigStore, ProjectEntry, WorkspaceEntry, WorkspaceSyncState},
};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use std::{
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
};
use uuid::Uuid;

pub struct CreateWorkspace {
    pub branch: String,
    pub from: Option<String>,
    pub reuse_existing_branch: bool,
    pub name: Option<String>,
    pub slug: Option<String>,
    pub path: Option<PathBuf>,
    /// Directory to run `git worktree add` from. Defaults to the current
    /// checkout of this repository, then the registered project root.
    pub source: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicWorkspace {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub branch: Option<String>,
    pub managed: bool,
}

impl From<&WorkspaceEntry> for PublicWorkspace {
    fn from(entry: &WorkspaceEntry) -> Self {
        Self {
            id: entry.id.clone(),
            slug: entry.slug.clone(),
            name: entry.name.clone(),
            branch: entry.branch.clone(),
            managed: entry.managed,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitWorkspaceInfo {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub primary: bool,
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connected_slug: Option<String>,
}

pub struct WorkspaceOutcome {
    pub entry: WorkspaceEntry,
    pub outcome: &'static str,
    /// Why the gateway did not take it, when trying again would not help.
    pub problem: Option<String>,
}

pub struct RemoveOutcome {
    pub entry: WorkspaceEntry,
    pub outcome: &'static str,
    pub branch_deleted: bool,
    /// What the person has to know about a folder that is still there.
    pub note: Option<String>,
}

pub fn resolve_project(config: &ConfigStore, selector: Option<&str>) -> Result<ProjectEntry> {
    if let Some(selector) = selector {
        return config
            .data()
            .projects
            .iter()
            .find(|project| project.id == selector || project.slug.eq_ignore_ascii_case(selector))
            .cloned()
            .ok_or_else(|| anyhow!("No project called {selector} on this machine."));
    }

    let cwd = fs::canonicalize(env::current_dir()?)?;
    let direct = config
        .data()
        .projects
        .iter()
        .filter_map(|project| {
            fs::canonicalize(&project.root)
                .ok()
                .filter(|root| cwd.starts_with(root))
                .map(|root| (root.components().count(), project.clone()))
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, project)| project);
    if let Some(project) = direct {
        return Ok(project);
    }
    let from_workspace = config
        .data()
        .workspaces
        .iter()
        .filter_map(|entry| {
            fs::canonicalize(&entry.root)
                .ok()
                .filter(|root| cwd.starts_with(root))
                .map(|root| (root.components().count(), entry.project_id.as_str()))
        })
        .max_by_key(|(depth, _)| *depth)
        .and_then(|(_, project_id)| config.find_project(project_id))
        .cloned();
    from_workspace.ok_or_else(|| {
        anyhow!("The current directory is not inside an Exeora project. Pass --project <slug|id>.")
    })
}

/// Waits for git on a thread of its own, for a caller whose thread has other
/// calls to answer meanwhile: a checkout takes as long as the repository is
/// large, and as long as its hooks want.
///
/// Work that has started cannot be stopped, only waited for. Whoever gives up
/// on it has to keep others from starting until it is over.
pub async fn apart<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("Could not wait for git")?
}

pub fn create(
    config: &ConfigStore,
    project: &ProjectEntry,
    input: CreateWorkspace,
) -> Result<WorkspaceEntry> {
    let branch_slug = slugify(&input.branch, "workspace");
    let slug = input.slug.unwrap_or(branch_slug);
    validate_slug(&slug)?;
    ensure_unique(config, project, &slug, None)?;

    let reserved = input.path.is_none();
    let destination = match input.path {
        Some(path) => absolute(path)?,
        None => reserve_folder(
            &absolute(config.workspace_root()?.join(&project.slug))?,
            &slug,
        )?,
    };
    // Only an empty one goes this way.
    let give_back = || {
        if reserved {
            let _ = fs::remove_dir(&destination);
        }
    };
    validate_destination(config, &destination).inspect_err(|_| give_back())?;
    if !reserved && destination.exists() {
        bail!("{} already exists.", destination.display());
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut args = vec!["worktree".to_owned(), "add".to_owned()];
    if input.reuse_existing_branch {
        args.push(destination.to_string_lossy().into_owned());
        args.push(input.branch.clone());
    } else {
        args.push("-b".to_owned());
        args.push(input.branch.clone());
        args.push(destination.to_string_lossy().into_owned());
        args.push(input.from.unwrap_or_else(|| "HEAD".to_owned()));
    }
    let source = input
        .source
        .filter(|path| path.is_dir())
        .or_else(|| current_repository_for(project))
        .unwrap_or_else(|| project.root.clone());
    git_checked(&source, &args).inspect_err(|_| give_back())?;

    match entry_for_path(
        config,
        project,
        &destination,
        input.name.unwrap_or_else(|| input.branch.clone()),
        slug,
        true,
    ) {
        Ok(entry) => Ok(entry),
        Err(error) => {
            let _ = git_checked(
                &project.root,
                &[
                    "worktree".to_owned(),
                    "remove".to_owned(),
                    "--force".to_owned(),
                    destination.to_string_lossy().into_owned(),
                ],
            );
            Err(error)
        }
    }
}

/// Makes the folder for a new workspace: named after it, or with a number behind
/// when something is there already, such as what a removal had to leave. It is
/// made at once, so that nobody else takes the same one; git fills an empty one.
fn reserve_folder(parent: &Path, slug: &str) -> Result<PathBuf> {
    fs::create_dir_all(parent)?;
    let mut folder = parent.join(slug);
    let mut number = 2;
    loop {
        match fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                folder = parent.join(format!("{slug}-{number}"));
                number += 1;
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Could not make {}", folder.display()));
            }
        }
    }
}

fn current_repository_for(project: &ProjectEntry) -> Option<PathBuf> {
    let cwd = env::current_dir().ok()?;
    let current = git_path(&cwd, &["rev-parse", "--git-common-dir"]).ok()?;
    let project_common = git_path(&project.root, &["rev-parse", "--git-common-dir"]).ok()?;
    (fs::canonicalize(current).ok()? == fs::canonicalize(project_common).ok()?).then_some(cwd)
}

pub fn attach(
    config: &ConfigStore,
    project: &ProjectEntry,
    path: &Path,
    name: Option<String>,
    slug: Option<String>,
) -> Result<WorkspaceEntry> {
    let path = fs::canonicalize(path)
        .with_context(|| format!("Could not open workspace {}", path.display()))?;
    let branch =
        git_optional(&path, &["branch", "--show-current"])?.filter(|value| !value.is_empty());
    let fallback = branch
        .as_deref()
        .and_then(|value| value.rsplit('/').next())
        .unwrap_or_else(|| {
            path.file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("workspace")
        });
    let slug = slug.unwrap_or_else(|| slugify(fallback, "workspace"));
    validate_slug(&slug)?;
    ensure_unique(config, project, &slug, None)?;
    entry_for_path(
        config,
        project,
        &path,
        name.unwrap_or_else(|| fallback.to_owned()),
        slug,
        false,
    )
}

pub fn discover(config: &ConfigStore, project: &ProjectEntry) -> Result<Vec<GitWorkspaceInfo>> {
    let main = fs::canonicalize(git_path(&project.root, &["rev-parse", "--show-toplevel"])?)?;
    let output = git_output(&project.root, &["worktree", "list", "--porcelain"])?;
    let mut discovered = parse_worktree_porcelain(&output);

    for item in &mut discovered {
        let canonical = fs::canonicalize(&item.path).unwrap_or_else(|_| item.path.clone());
        item.path = canonical.clone();
        item.primary = canonical == main;
        item.connected_slug = config.data().workspaces.iter().find_map(|entry| {
            let root = fs::canonicalize(&entry.git_root).ok()?;
            (entry.project_id == project.id && root == canonical).then(|| entry.slug.clone())
        });
        item.connected = item.connected_slug.is_some();
    }

    Ok(discovered)
}

pub fn path_for_branch(
    config: &ConfigStore,
    project: &ProjectEntry,
    branch: &str,
) -> Result<PathBuf> {
    let matches: Vec<_> = discover(config, project)?
        .into_iter()
        .filter(|item| item.branch.as_deref() == Some(branch))
        .collect();
    match matches.as_slice() {
        [] => bail!("No Git workspace has branch {branch} checked out."),
        [item] if item.primary => {
            bail!("The primary project root is selected by `main` and cannot be attached again.")
        }
        [item] if item.connected => bail!("That Git workspace is already connected to Exeora."),
        [item] => Ok(item.path.clone()),
        _ => bail!("More than one Git workspace has branch {branch} checked out; attach by path."),
    }
}

pub async fn persist(
    config: &mut ConfigStore,
    api: &ApiClient,
    entry: WorkspaceEntry,
) -> Result<WorkspaceOutcome> {
    record(config, &entry)?;
    register(config, api, entry).await
}

/// Writes down a workspace the gateway has not heard of yet.
pub fn record(config: &mut ConfigStore, entry: &WorkspaceEntry) -> Result<()> {
    config.upsert_workspace(entry.clone());
    config.save()
}

/// Tells the gateway about a workspace that is written down.
pub async fn register(
    config: &mut ConfigStore,
    api: &ApiClient,
    mut entry: WorkspaceEntry,
) -> Result<WorkspaceOutcome> {
    let device_id = config.data().device_id.clone();
    let mut problem = None;
    let outcome = match api
        .put_workspace(&entry.project_id, &entry, device_id.as_deref())
        .await
    {
        Ok(stored) => {
            adopt_registration(&mut entry, &stored);
            entry.sync_state = WorkspaceSyncState::Active;
            config.upsert_workspace(entry.clone());
            config.save()?;
            "active"
        }
        Err(error) => {
            problem = refusal(&error);
            "pendingUpsert"
        }
    };
    Ok(WorkspaceOutcome {
        entry,
        outcome,
        problem,
    })
}

/// What to do about a refusal that `exeora sync` alone would meet again.
fn refusal(error: &anyhow::Error) -> Option<String> {
    match crate::api::error_code(error)? {
        "not_a_location" => Some(
            "This machine is not one of the project's locations. Add it with `exeora project locations add <project> --on here`, then run `exeora sync`.".to_owned(),
        ),
        "slug_conflict" => Some(
            "Another workspace of the project on this machine has that slug. Detach this one and attach it again with another --slug.".to_owned(),
        ),
        _ => None,
    }
}

/// Takes the slug and the name the gateway stored, which are the ones it
/// routes by. They are what was sent unless the same branch already has a
/// workspace in another location of the project: then the gateway keeps both
/// apart with a suffix, and a local entry under the slug that was asked for
/// would never match a call again.
pub fn adopt_registration(entry: &mut WorkspaceEntry, stored: &crate::api::WorkspaceView) {
    if stored.id != entry.id {
        return;
    }
    if validate_slug(&stored.slug).is_ok() && !stored.slug.eq_ignore_ascii_case("main") {
        entry.slug = stored.slug.clone();
    }
    if !stored.name.trim().is_empty() {
        entry.name = stored.name.clone();
    }
}

/// Disconnects a workspace and leaves its files alone. `leaving` runs once no
/// new call can be sent to it.
pub async fn detach(
    config: &mut ConfigStore,
    api: &ApiClient,
    mut entry: WorkspaceEntry,
    leaving: impl Future<Output = ()>,
) -> Result<WorkspaceOutcome> {
    entry.sync_state = WorkspaceSyncState::Disabled;
    config.upsert_workspace(entry.clone());
    config.save()?;
    leaving.await;
    let outcome = match api.remove_workspace(&entry.project_id, &entry.id).await {
        Ok(_) => {
            config.remove_workspace(&entry.id);
            config.save()?;
            "detached"
        }
        Err(_) => {
            entry.sync_state = WorkspaceSyncState::PendingDelete;
            config.upsert_workspace(entry.clone());
            config.save()?;
            "pendingDelete"
        }
    };
    Ok(WorkspaceOutcome {
        entry,
        outcome,
        problem: None,
    })
}

pub async fn remove(
    config: &mut ConfigStore,
    api: &ApiClient,
    project: &ProjectEntry,
    entry: WorkspaceEntry,
    force: bool,
    delete_branch_after: bool,
) -> Result<RemoveOutcome> {
    let removed =
        remove_checkout(config, project, entry, force, delete_branch_after, async {}).await?;
    unregister(config, api, project, removed).await
}

/// A workspace whose checkout is gone and that the gateway still knows.
pub struct RemovedCheckout {
    entry: WorkspaceEntry,
    /// The branch to delete once the gateway has been told.
    branch: Option<String>,
    /// Said about a folder that is still there.
    note: Option<String>,
}

/// Takes the checkout away and writes down that it is gone. `leaving` runs in
/// between, once no new call can be sent to the workspace.
///
/// When something appears in the folder while git deletes it, git fails and has
/// forgotten the worktree all the same, so no later try could succeed. What is
/// in the folder then stays, and the rest of the removal goes on.
pub async fn remove_checkout(
    config: &mut ConfigStore,
    project: &ProjectEntry,
    mut entry: WorkspaceEntry,
    force: bool,
    delete_branch_after: bool,
    leaving: impl Future<Output = ()>,
) -> Result<RemovedCheckout> {
    let (from, checked) = (project.clone(), entry.clone());
    let (record, dirty) = apart(move || {
        let record = git_record(&from, &checked);
        // Nothing will be deleted then, so nothing can be lost.
        Ok((record, !record.is_gone() && is_dirty(&checked)?))
    })
    .await?;
    if dirty && !force {
        bail!(
            "{} has uncommitted changes. Pass force: true to remove it anyway.",
            entry.slug
        );
    }
    let mut branch = if delete_branch_after {
        Some(
            entry
                .branch
                .clone()
                .context("The workspace is detached at HEAD, so it has no branch to delete")?,
        )
    } else {
        None
    };
    entry.sync_state = WorkspaceSyncState::Removing;
    config.upsert_workspace(entry.clone());
    config.save()?;
    leaving.await;
    let mut forgotten = record.is_gone();
    if !forgotten {
        let (from, removing) = (project.clone(), entry.clone());
        let removal = apart(move || match remove_git_worktree(&from, &removing, force) {
            // It was there a moment ago, so it is this repository that forgot.
            Err(_) if record == GitRecord::Kept && git_record(&from, &removing).is_gone() => {
                Ok(true)
            }
            result => result.map(|()| false),
        });
        match removal.await {
            Ok(left) => forgotten = left,
            Err(error) => {
                entry.sync_state = WorkspaceSyncState::Active;
                config.upsert_workspace(entry);
                config.save()?;
                return Err(error);
            }
        }
    }
    let mut note = forgotten.then(|| {
        format!(
            "The folder {} is still there. The project's repository does not know it, so nothing that is left in it was deleted.",
            entry.git_root.display()
        )
    });
    // The branch of that name could be one of another repository.
    if record == GitRecord::Untold
        && let (Some(note), Some(branch)) = (&mut note, branch.take())
    {
        note.push_str(&format!(
            " The branch {branch} was kept, since the folder does not say which repository it belonged to."
        ));
    }
    entry.sync_state = WorkspaceSyncState::PendingDelete;
    config.upsert_workspace(entry.clone());
    config.save()?;
    Ok(RemovedCheckout {
        entry,
        branch,
        note,
    })
}

/// Tells the gateway that a workspace is gone, then deletes its branch when
/// that was asked for.
pub async fn unregister(
    config: &mut ConfigStore,
    api: &ApiClient,
    project: &ProjectEntry,
    removed: RemovedCheckout,
) -> Result<RemoveOutcome> {
    let RemovedCheckout {
        entry,
        branch,
        note,
    } = removed;
    let remote_removed = api
        .remove_workspace(&entry.project_id, &entry.id)
        .await
        .is_ok();
    if remote_removed {
        config.remove_workspace(&entry.id);
        config.save()?;
    }
    let branch_deleted = match branch {
        Some(branch) => {
            let project = project.clone();
            let deleted = apart(move || delete_branch(&project, &branch)).await;
            // The folder is told of also when this is where it ends.
            deleted.map_err(|error| match &note {
                Some(note) => anyhow!("{error}\n{note}"),
                None => error,
            })?;
            true
        }
        None => false,
    };
    Ok(RemoveOutcome {
        entry,
        outcome: if remote_removed {
            "removed"
        } else {
            "pendingDelete"
        },
        branch_deleted,
        note,
    })
}

fn parse_worktree_porcelain(output: &str) -> Vec<GitWorkspaceInfo> {
    let mut result = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch: Option<String> = None;
    let flush = |result: &mut Vec<GitWorkspaceInfo>,
                 path: &mut Option<PathBuf>,
                 branch: &mut Option<String>| {
        if let Some(path) = path.take() {
            result.push(GitWorkspaceInfo {
                path,
                branch: branch.take(),
                primary: false,
                connected: false,
                connected_slug: None,
            });
        }
    };
    for line in output.lines() {
        if let Some(value) = line.strip_prefix("worktree ") {
            flush(&mut result, &mut path, &mut branch);
            path = Some(PathBuf::from(value));
        } else if let Some(value) = line.strip_prefix("branch refs/heads/") {
            branch = Some(value.to_owned());
        } else if line.is_empty() {
            flush(&mut result, &mut path, &mut branch);
        }
    }
    flush(&mut result, &mut path, &mut branch);
    result
}

fn entry_for_path(
    config: &ConfigStore,
    project: &ProjectEntry,
    path: &Path,
    name: String,
    slug: String,
    managed: bool,
) -> Result<WorkspaceEntry> {
    let main_git_root = git_path(&project.root, &["rev-parse", "--show-toplevel"])?;
    let worktree_git_root = git_path(path, &["rev-parse", "--show-toplevel"])?;
    let main_git_root = fs::canonicalize(main_git_root)?;
    let worktree_git_root = fs::canonicalize(worktree_git_root)?;
    if main_git_root == worktree_git_root {
        bail!("The primary project root is selected by `main` and cannot be attached again.");
    }
    if config
        .data()
        .workspaces
        .iter()
        .any(|entry| fs::canonicalize(&entry.git_root).ok().as_ref() == Some(&worktree_git_root))
    {
        bail!("That Git workspace is already connected to Exeora.");
    }
    let main_common = git_path(&project.root, &["rev-parse", "--git-common-dir"])?;
    let worktree_common = git_path(path, &["rev-parse", "--git-common-dir"])?;
    if fs::canonicalize(main_common)? != fs::canonicalize(worktree_common)? {
        bail!(
            "{} is not a workspace of the repository serving {}.",
            path.display(),
            project.slug
        );
    }
    let relative_root = fs::canonicalize(&project.root)?
        .strip_prefix(&main_git_root)
        .context("The registered project root is outside its Git workspace")?
        .to_path_buf();
    let root = worktree_git_root.join(relative_root);
    if !root.is_dir() {
        bail!(
            "The branch does not contain the registered project subdirectory {}.",
            root.display()
        );
    }
    let branch = git_optional(&worktree_git_root, &["branch", "--show-current"])?
        .filter(|value| !value.is_empty());
    Ok(WorkspaceEntry {
        id: format!("wsp_{}", Uuid::new_v4().simple()),
        project_id: project.id.clone(),
        slug,
        name,
        branch,
        git_root: worktree_git_root,
        root: fs::canonicalize(root)?,
        managed,
        sync_state: WorkspaceSyncState::PendingUpsert,
    })
}

pub fn ensure_unique(
    config: &ConfigStore,
    project: &ProjectEntry,
    slug: &str,
    except_id: Option<&str>,
) -> Result<()> {
    if slug.eq_ignore_ascii_case("main") {
        bail!("`main` is reserved for the project's primary workspace.");
    }
    if config.data().workspaces.iter().any(|entry| {
        entry.project_id == project.id
            && entry.slug.eq_ignore_ascii_case(slug)
            && except_id != Some(entry.id.as_str())
    }) {
        bail!("Workspace {slug} is already connected to {}.", project.slug);
    }
    Ok(())
}

pub fn validate_destination(config: &ConfigStore, destination: &Path) -> Result<()> {
    let destination = normalized_nonexistent(destination)?;
    for (kind, root) in config
        .data()
        .projects
        .iter()
        .map(|entry| ("project", &entry.root))
        .chain(
            config
                .data()
                .workspaces
                .iter()
                .map(|entry| ("workspace", &entry.git_root)),
        )
    {
        if let Ok(root) = fs::canonicalize(root)
            && destination.starts_with(&root)
        {
            bail!(
                "Refusing to create a workspace inside the existing {kind} at {}.",
                root.display()
            );
        }
    }
    Ok(())
}

pub fn is_dirty(entry: &WorkspaceEntry) -> Result<bool> {
    Ok(!git_output(&entry.git_root, &["status", "--porcelain"])?.is_empty())
}

/// Any of these makes git answer for another repository than the one that is
/// there.
const GIT_VARIABLES: [&str; 3] = ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE"];

/// What git still has of a workspace that Exeora made and whose folder is there.
#[derive(Clone, Copy, Debug, PartialEq)]
enum GitRecord {
    /// The repository of the project lists it.
    Kept,
    /// The folder names that repository, which has no record of it any more.
    Dropped,
    /// The same, except that nothing in the folder says whose it was: git had
    /// already deleted that.
    Untold,
    /// Anything else, an error and another repository included.
    Unsure,
}

impl GitRecord {
    fn is_gone(self) -> bool {
        matches!(self, Self::Dropped | Self::Untold)
    }
}

fn git_record(project: &ProjectEntry, entry: &WorkspaceEntry) -> GitRecord {
    let redirected = GIT_VARIABLES.iter().any(|name| env::var_os(name).is_some());
    // The list ends a path with a line break in it early.
    let plain = !entry.git_root.to_string_lossy().contains('\n');
    if redirected || !plain || !entry.managed || !entry.git_root.is_dir() {
        return GitRecord::Unsure;
    }
    ask_git(project, entry).unwrap_or(GitRecord::Unsure)
}

fn ask_git(project: &ProjectEntry, entry: &WorkspaceEntry) -> Result<GitRecord> {
    let folder = fs::canonicalize(&entry.git_root)?;
    let listed = git_output(&project.root, &["worktree", "list", "--porcelain"])?;
    if parse_worktree_porcelain(&listed).into_iter().any(|item| {
        item.path == entry.git_root || fs::canonicalize(&item.path).is_ok_and(|path| path == folder)
    }) {
        return Ok(GitRecord::Kept);
    }
    // A repository that is gone can lie inside another one, which would answer
    // in its place. The workspace has the project where its repository has it.
    let top = git_path(&project.root, &["rev-parse", "--show-toplevel"])?;
    let place = entry.root.strip_prefix(&entry.git_root)?;
    if fs::canonicalize(top)?.join(place) != fs::canonicalize(&project.root)? {
        return Ok(GitRecord::Unsure);
    }
    let link = match fs::read_to_string(folder.join(".git")) {
        Ok(link) => link,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(GitRecord::Untold),
        Err(error) => return Err(error.into()),
    };
    // `<repository>/worktrees/<name>`, which git deletes to forget it.
    let record = folder.join(
        link.trim_end()
            .strip_prefix("gitdir: ")
            .context("Not the link of a worktree")?,
    );
    let gone = fs::symlink_metadata(&record)
        .is_err_and(|error| matches!(error.kind(), ErrorKind::NotFound));
    let owner = record
        .ancestors()
        .nth(2)
        .context("Not the record of a worktree")?;
    let repository = git_path(&project.root, &["rev-parse", "--git-common-dir"])?;
    Ok(
        if gone && fs::canonicalize(owner)? == fs::canonicalize(repository)? {
            GitRecord::Dropped
        } else {
            GitRecord::Unsure
        },
    )
}

pub fn remove_git_worktree(
    project: &ProjectEntry,
    entry: &WorkspaceEntry,
    force: bool,
) -> Result<()> {
    let mut args = vec!["worktree".to_owned(), "remove".to_owned()];
    if force {
        args.push("--force".to_owned());
    }
    args.push(entry.git_root.to_string_lossy().into_owned());
    git_checked(&project.root, &args)
}

pub fn delete_branch(project: &ProjectEntry, branch: &str) -> Result<()> {
    git_checked(
        &project.root,
        &["branch".to_owned(), "-d".to_owned(), branch.to_owned()],
    )
}

fn validate_slug(slug: &str) -> Result<()> {
    let valid = !slug.is_empty()
        && slug.len() <= 60
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && slug.as_bytes()[0].is_ascii_alphanumeric();
    if !valid {
        bail!("Workspace slugs use lowercase letters, digits and hyphens (max 60 characters).");
    }
    Ok(())
}

/// Lowercase letters, digits and single hyphens, at most 60 characters, or
/// `fallback` when nothing of the value is left.
pub(crate) fn slugify(value: &str, fallback: &str) -> String {
    let mut result = String::new();
    let mut hyphen = false;
    for character in value.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            result.push(character);
            hyphen = false;
        } else if !result.is_empty() && !hyphen {
            result.push('-');
            hyphen = true;
        }
        if result.len() >= 60 {
            break;
        }
    }
    while result.ends_with('-') {
        result.pop();
    }
    if result.is_empty() {
        fallback.to_owned()
    } else {
        result
    }
}

fn absolute(path: PathBuf) -> Result<PathBuf> {
    Ok(if path.is_absolute() {
        path
    } else {
        env::current_dir()?.join(path)
    })
}

fn normalized_nonexistent(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        return Ok(fs::canonicalize(path)?);
    }
    let parent = path
        .parent()
        .context("Workspace destination has no parent")?;
    fs::create_dir_all(parent)?;
    Ok(fs::canonicalize(parent)?.join(
        path.file_name()
            .context("Workspace destination has no name")?,
    ))
}

fn git_path(cwd: &Path, args: &[&str]) -> Result<PathBuf> {
    let value = git_output(cwd, args)?;
    let path = PathBuf::from(value);
    Ok(if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    })
}

fn git_optional(cwd: &Path, args: &[&str]) -> Result<Option<String>> {
    Ok(Some(git_output(cwd, args)?))
}

fn git_output(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git").arg("-C").arg(cwd).args(args).output()?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn git_checked(cwd: &Path, args: &[String]) -> Result<()> {
    let output = Command::new("git").arg("-C").arg(cwd).args(args).output()?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        CreateWorkspace, adopt_registration, attach, create, discover, is_dirty, path_for_branch,
        persist, record, remove, remove_git_worktree, reserve_folder, slugify,
    };
    use crate::{
        config::{ConfigStore, ProjectEntry, WorkspaceEntry, WorkspaceSyncState},
        testing::{Gateway, git},
    };
    use serde_json::json;
    use std::{fs, path::Path};
    use tempfile::tempdir;

    #[test]
    fn creates_safe_slugs_from_branch_names() {
        assert_eq!(
            slugify("feature/Workspaces!", "workspace"),
            "feature-workspaces"
        );
        assert_eq!(slugify("///", "project"), "project");
    }

    #[test]
    fn creates_and_tracks_a_native_git_workspace() {
        let temp = tempdir().expect("temp directory");
        let repository = temp.path().join("repository");
        fs::create_dir(&repository).expect("repository");
        git(&repository, &["init"]);
        git(&repository, &["config", "user.email", "test@example.com"]);
        git(&repository, &["config", "user.name", "Exeora Test"]);
        fs::write(repository.join("tracked.txt"), "main\n").expect("fixture");
        git(&repository, &["add", "tracked.txt"]);
        git(&repository, &["commit", "-m", "initial"]);

        let mut config = ConfigStore::load_from(temp.path().join("config.json")).expect("config");
        let project = ProjectEntry {
            id: "prj_test".to_owned(),
            slug: "repository".to_owned(),
            name: "Repository".to_owned(),
            root: fs::canonicalize(&repository).expect("root"),
            repo_url: None,
            default_branch: None,
        };
        config.upsert_project(project.clone());
        let destination = temp.path().join("feature-workspace");

        let entry = create(
            &config,
            &project,
            CreateWorkspace {
                branch: "feature/workspaces".to_owned(),
                from: None,
                reuse_existing_branch: false,
                name: None,
                slug: None,
                path: Some(destination),
                source: None,
            },
        )
        .expect("workspace");

        assert_eq!(entry.slug, "feature-workspaces");
        assert_eq!(entry.branch.as_deref(), Some("feature/workspaces"));
        assert_eq!(entry.sync_state, WorkspaceSyncState::PendingUpsert);
        assert!(entry.root.join("tracked.txt").is_file());
        assert!(!is_dirty(&entry).expect("status"));

        remove_git_worktree(&project, &entry, false).expect("remove");
        assert!(!entry.git_root.exists());
    }

    #[test]
    fn discovers_and_attaches_an_existing_workspace_by_branch() {
        let temp = tempdir().expect("temp directory");
        let repository = temp.path().join("repository");
        fs::create_dir(&repository).expect("repository");
        git(&repository, &["init"]);
        git(&repository, &["config", "user.email", "test@example.com"]);
        git(&repository, &["config", "user.name", "Exeora Test"]);
        fs::write(repository.join("tracked.txt"), "main\n").expect("fixture");
        git(&repository, &["add", "tracked.txt"]);
        git(&repository, &["commit", "-m", "initial"]);

        let external = temp.path().join("external");
        let external_text = external.to_string_lossy().into_owned();
        git(
            &repository,
            &["worktree", "add", "-b", "feature/existing", &external_text],
        );
        let mut config = ConfigStore::load_from(temp.path().join("config.json")).expect("config");
        let project = ProjectEntry {
            id: "prj_test".to_owned(),
            slug: "repository".to_owned(),
            name: "Repository".to_owned(),
            root: fs::canonicalize(&repository).expect("root"),
            repo_url: None,
            default_branch: None,
        };
        config.upsert_project(project.clone());

        let inventory = discover(&config, &project).expect("inventory");
        assert_eq!(inventory.len(), 2);
        let candidate = inventory
            .iter()
            .find(|item| item.branch.as_deref() == Some("feature/existing"))
            .expect("feature workspace");
        assert!(!candidate.primary);
        assert!(!candidate.connected);
        assert_eq!(
            path_for_branch(&config, &project, "feature/existing").expect("branch path"),
            fs::canonicalize(&external).expect("external path")
        );

        let entry = attach(
            &config,
            &project,
            &external,
            None,
            Some("existing".to_owned()),
        )
        .expect("attached workspace");
        assert!(!entry.managed);
        config.upsert_workspace(entry);
        let connected = discover(&config, &project).expect("connected inventory");
        let candidate = connected
            .iter()
            .find(|item| item.branch.as_deref() == Some("feature/existing"))
            .expect("feature workspace");
        assert!(candidate.connected);
        assert_eq!(candidate.connected_slug.as_deref(), Some("existing"));
        assert!(path_for_branch(&config, &project, "feature/existing").is_err());
    }

    /// A repository with one commit and a workspace of it that is not yet
    /// known to the gateway.
    fn pending_workspace(temp: &std::path::Path) -> (ConfigStore, crate::config::WorkspaceEntry) {
        let repository = temp.join("repository");
        fs::create_dir(&repository).expect("repository");
        git(&repository, &["init"]);
        git(&repository, &["config", "user.email", "test@example.com"]);
        git(&repository, &["config", "user.name", "Exeora Test"]);
        fs::write(repository.join("tracked.txt"), "main\n").expect("fixture");
        git(&repository, &["add", "tracked.txt"]);
        git(&repository, &["commit", "-m", "initial"]);

        let mut config = ConfigStore::load_from(temp.join("config.json")).expect("config");
        config.data_mut().device_id = Some("dev_laptop".to_owned());
        let project = ProjectEntry {
            id: "prj_test".to_owned(),
            slug: "repository".to_owned(),
            name: "Repository".to_owned(),
            root: fs::canonicalize(&repository).expect("root"),
            repo_url: None,
            default_branch: None,
        };
        config.upsert_project(project.clone());
        let entry = create(
            &config,
            &project,
            CreateWorkspace {
                branch: "fix/login".to_owned(),
                from: None,
                reuse_existing_branch: false,
                name: None,
                slug: None,
                path: Some(temp.join("fix-login")),
                source: None,
            },
        )
        .expect("workspace");
        (config, entry)
    }

    #[tokio::test]
    async fn takes_the_slug_and_the_name_the_gateway_stored() {
        let temp = tempdir().expect("temp directory");
        let (mut config, entry) = pending_workspace(temp.path());
        assert_eq!(entry.slug, "fix-login");
        // The same branch already has a workspace in another location of the
        // project, so the gateway keeps this one apart with a suffix.
        let gateway = Gateway::start(|_, _, body| {
            (
                200,
                json!({
                    "id": "wsp_other",
                    "projectId": "prj_test",
                    "slug": format!("{}-laptop", body["slug"].as_str().unwrap_or_default()),
                    "name": "fix/login (laptop)",
                    "branch": body["branch"],
                    "localPath": body["localPath"],
                    "managed": true,
                    "deviceId": body["deviceId"],
                    "cloud": false,
                    "machine": "laptop",
                    "createdAt": 1,
                    "updatedAt": 1,
                }),
            )
        })
        .await;
        let api = gateway.api().await;

        // An answer about another workspace is not this one's to take.
        let foreign = persist(&mut config, &api, entry.clone())
            .await
            .expect("outcome");
        assert_eq!(foreign.outcome, "active");
        assert_eq!(foreign.entry.slug, "fix-login");

        let gateway = Gateway::start(|_, path, body| {
            (
                200,
                json!({
                    "id": path.rsplit('/').next().unwrap_or_default(),
                    "projectId": "prj_test",
                    "slug": format!("{}-laptop", body["slug"].as_str().unwrap_or_default()),
                    "name": "fix/login (laptop)",
                    "branch": body["branch"],
                    "localPath": body["localPath"],
                    "managed": true,
                    "deviceId": body["deviceId"],
                    "cloud": false,
                    "machine": "laptop",
                    "createdAt": 1,
                    "updatedAt": 1,
                }),
            )
        })
        .await;
        let api = gateway.api().await;
        let outcome = persist(&mut config, &api, entry.clone())
            .await
            .expect("outcome");

        assert_eq!(outcome.outcome, "active");
        assert_eq!(outcome.entry.slug, "fix-login-laptop");
        assert_eq!(outcome.entry.name, "fix/login (laptop)");
        assert_eq!(outcome.entry.sync_state, WorkspaceSyncState::Active);
        let sent = gateway.received();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, "PUT");
        assert_eq!(
            sent[0].path,
            format!("/api/projects/prj_test/workspaces/{}", entry.id)
        );
        assert_eq!(sent[0].body["deviceId"], "dev_laptop");
        assert_eq!(sent[0].body["slug"], "fix-login");

        // What was written is what the next call is resolved against.
        let saved = ConfigStore::load_from(config.path().to_path_buf()).expect("config");
        let stored = saved
            .data()
            .workspaces
            .iter()
            .find(|workspace| workspace.id == entry.id)
            .expect("stored workspace");
        assert_eq!(stored.slug, "fix-login-laptop");
        assert_eq!(stored.name, "fix/login (laptop)");
    }

    #[tokio::test]
    async fn keeps_a_workspace_pending_when_the_gateway_refuses_it() {
        let temp = tempdir().expect("temp directory");
        let (mut config, entry) = pending_workspace(temp.path());
        let gateway = Gateway::start(|_, _, _| (409, json!({ "error": "slug_conflict" }))).await;
        let api = gateway.api().await;

        let outcome = persist(&mut config, &api, entry).await.expect("outcome");
        assert_eq!(outcome.outcome, "pendingUpsert");
        assert!(
            outcome
                .problem
                .as_deref()
                .is_some_and(|problem| problem.contains("--slug"))
        );
        assert_eq!(outcome.entry.slug, "fix-login");
        assert_eq!(outcome.entry.sync_state, WorkspaceSyncState::PendingUpsert);
    }

    #[test]
    fn refuses_a_stored_slug_that_could_not_be_routed() {
        let mut entry = crate::config::WorkspaceEntry {
            id: "wsp_1".to_owned(),
            project_id: "prj_1".to_owned(),
            slug: "fix-login".to_owned(),
            name: "fix/login".to_owned(),
            branch: None,
            git_root: "/code/fix-login".into(),
            root: "/code/fix-login".into(),
            managed: true,
            sync_state: WorkspaceSyncState::PendingUpsert,
        };
        let stored = |slug: &str, name: &str| crate::api::WorkspaceView {
            id: "wsp_1".to_owned(),
            project_id: "prj_1".to_owned(),
            slug: slug.to_owned(),
            name: name.to_owned(),
            branch: None,
            local_path: "/code/fix-login".to_owned(),
            managed: true,
            device_id: None,
            machine: None,
            cloud: false,
            created_at: 0,
            updated_at: 0,
        };
        for slug in ["main", "", "Fix Login", "../x"] {
            adopt_registration(&mut entry, &stored(slug, ""));
            assert_eq!(entry.slug, "fix-login", "{slug:?}");
            assert_eq!(entry.name, "fix/login");
        }
        adopt_registration(&mut entry, &stored("fix-login-desktop", "Fix login"));
        assert_eq!(entry.slug, "fix-login-desktop");
        assert_eq!(entry.name, "Fix login");
    }

    /// A workspace in the folder that Exeora chose, known to a gateway.
    async fn removable(temp: &Path) -> (ConfigStore, ProjectEntry, WorkspaceEntry, Gateway) {
        let (mut config, made) = pending_workspace(temp);
        let project = config.data().projects[0].clone();
        remove_git_worktree(&project, &made, true).expect("remove");
        config.data_mut().workspace_root = Some(temp.join("workspaces"));
        let mut entry = create(&config, &project, again()).expect("workspace");
        entry.sync_state = WorkspaceSyncState::Active;
        record(&mut config, &entry).expect("record");
        let gateway = Gateway::start(|_, _, _| (200, json!({ "removed": true }))).await;
        (config, project, entry, gateway)
    }

    fn again() -> CreateWorkspace {
        CreateWorkspace {
            branch: "fix/login".to_owned(),
            from: None,
            reuse_existing_branch: true,
            name: None,
            slug: None,
            path: None,
            source: None,
        }
    }

    /// What a removal leaves when a file appears while git deletes the folder.
    fn forget(project: &ProjectEntry, entry: &WorkspaceEntry) {
        remove_git_worktree(project, entry, true).expect("remove");
        fs::create_dir(&entry.git_root).expect("folder");
        fs::write(entry.git_root.join("saved.txt"), "mine\n").expect("file");
    }

    #[tokio::test]
    async fn a_removal_that_git_left_half_done_ends_and_its_folder_stays() {
        let temp = tempdir().expect("temp directory");
        let (mut config, project, entry, gateway) = removable(temp.path()).await;
        let api = gateway.api().await;
        forget(&project, &entry);
        // One around it answers in the folder, with changes of its own.
        git(temp.path(), &["init"]);
        let saved = entry.git_root.join("saved.txt");

        let outcome = remove(&mut config, &api, &project, entry.clone(), false, false)
            .await
            .expect("removed");

        assert_eq!(outcome.outcome, "removed");
        assert!(!outcome.branch_deleted);
        let note = outcome.note.expect("a note");
        assert!(note.contains(&entry.git_root.display().to_string()));
        assert!(note.contains("nothing that is left in it was deleted"));
        assert_eq!(fs::read_to_string(&saved).expect("kept"), "mine\n");
        assert!(config.data().workspaces.is_empty());
        assert_eq!(gateway.received().len(), 1);

        // The branch is there, and so is the name.
        let next = create(&config, &project, again()).expect("the same again");
        assert_eq!(next.slug, entry.slug);
        assert_eq!(
            next.git_root,
            entry.git_root.with_file_name("fix-login-2"),
            "beside what was left"
        );
        assert!(next.root.join("tracked.txt").is_file());
        assert_eq!(fs::read_to_string(&saved).expect("kept"), "mine\n");

        // Nothing there says whose branch it is, so it stays when asked for too.
        forget(&project, &next);
        let outcome = remove(&mut config, &api, &project, next.clone(), false, true)
            .await
            .expect("removed");
        assert!(!outcome.branch_deleted);
        let note = outcome.note.expect("a note");
        assert!(note.contains("The branch fix/login was kept"), "{note}");
        git(
            &project.root,
            &["rev-parse", "--verify", "--quiet", "fix/login"],
        );
    }

    #[tokio::test]
    async fn the_folder_says_whose_it_was_and_its_branch_goes_as_ever() {
        for refused in [false, true] {
            let temp = tempdir().expect("temp directory");
            let (mut config, project, entry, gateway) = removable(temp.path()).await;
            let api = gateway.api().await;
            let link = fs::read(entry.git_root.join(".git")).expect("link");
            forget(&project, &entry);
            fs::write(entry.git_root.join(".git"), link).expect("link");
            if refused {
                git(&project.root, &["checkout", "--quiet", "fix/login"]);
            }

            let outcome = remove(&mut config, &api, &project, entry.clone(), false, true).await;

            assert!(entry.git_root.join("saved.txt").exists());
            assert!(config.data().workspaces.is_empty());
            let folder = entry.git_root.display().to_string();
            if refused {
                let error = outcome.err().expect("checked out").to_string();
                assert!(error.starts_with("git branch -d"), "{error}");
                assert!(error.contains(&folder), "{error}");
            } else {
                let outcome = outcome.expect("removed");
                assert!(outcome.branch_deleted);
                assert!(outcome.note.expect("a note").contains(&folder));
            }
        }
    }

    /// Runs itself again, with a git that is sent to another repository. That
    /// one has a merged branch of the same name.
    #[tokio::test]
    async fn a_git_that_is_sent_elsewhere_removes_nothing() {
        const FOLDER: &str = "EXEORA_TEST_SENT_ELSEWHERE";
        if let Some(folder) = std::env::var_os(FOLDER) {
            let mut config =
                ConfigStore::load_from(Path::new(&folder).join("config.json")).expect("config");
            let project = config.data().projects[0].clone();
            let entry = config.data().workspaces[0].clone();
            let gateway = Gateway::start(|_, _, _| (200, json!({ "removed": true }))).await;
            let api = gateway.api().await;
            for force in [false, true] {
                let outcome = remove(&mut config, &api, &project, entry.clone(), force, true).await;
                assert!(outcome.is_err(), "{force}");
                assert_eq!(config.data().workspaces.len(), 1);
            }
            assert!(gateway.received().is_empty());
            return;
        }
        for (variable, forgotten) in [
            ("GIT_DIR", false),
            ("GIT_DIR", true),
            ("GIT_COMMON_DIR", false),
            ("GIT_COMMON_DIR", true),
        ] {
            let temp = tempdir().expect("temp directory");
            let (_, project, entry, _) = removable(temp.path()).await;
            fs::write(entry.git_root.join("new.txt"), "mine\n").expect("file");
            if forgotten {
                forget(&project, &entry);
            }
            let other = temp.path().join("other");
            git(
                &project.root,
                &["clone", "--quiet", ".", &other.display().to_string()],
            );
            git(&other, &["branch", "fix/login"]);
            let run = std::process::Command::new(std::env::current_exe().expect("this program"))
                .args([
                    "--exact",
                    "workspaces::tests::a_git_that_is_sent_elsewhere_removes_nothing",
                ])
                .env(FOLDER, temp.path())
                .env(variable, other.join(".git"))
                .output()
                .expect("run");
            let said = String::from_utf8_lossy(&run.stdout);
            assert!(run.status.success(), "{variable}, {forgotten}: {said}");
            assert!(said.contains("1 passed"), "{said}");
            assert!(entry.git_root.is_dir());
            git(&other, &["rev-parse", "--verify", "--quiet", "fix/login"]);
        }
    }

    #[test]
    fn two_workspaces_never_get_the_same_folder() {
        let temp = tempdir().expect("temp directory");
        let parent = temp.path().join("workspaces");
        let mut folders: Vec<_> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| reserve_folder(&parent, "same").expect("a folder")))
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().expect("thread"))
                .collect()
        });
        folders.sort();
        folders.dedup();
        assert_eq!(folders.len(), 16);
    }

    #[tokio::test]
    async fn a_workspace_that_could_not_be_made_leaves_no_folder() {
        let temp = tempdir().expect("temp directory");
        let (config, project, entry, _) = removable(temp.path()).await;
        let failed = create(
            &config,
            &project,
            CreateWorkspace {
                branch: "nowhere".to_owned(),
                ..again()
            },
        );
        assert!(failed.is_err());
        assert!(!entry.git_root.with_file_name("nowhere").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_removal_ends_at_the_first_try_when_git_cannot_delete_a_file() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempdir().expect("temp directory");
        let (mut config, project, entry, gateway) = removable(temp.path()).await;
        let api = gateway.api().await;
        let closed = entry.git_root.join("closed");
        fs::create_dir(&closed).expect("folder");
        fs::write(closed.join("kept.txt"), "kept\n").expect("file");
        let allow = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).unwrap();
        allow(0o555);

        let outcome = remove(&mut config, &api, &project, entry.clone(), true, true).await;
        allow(0o755);

        let outcome = outcome.expect("removed");
        assert_eq!(outcome.outcome, "removed");
        assert!(outcome.branch_deleted);
        assert!(outcome.note.is_some());
        assert!(closed.join("kept.txt").exists());
        assert!(config.data().workspaces.is_empty());
    }

    /// A path as git takes it. The long form that Windows gives does not work
    /// for all of its commands.
    fn for_git(path: &Path) -> String {
        let path = path.display().to_string();
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    }

    #[tokio::test]
    async fn a_removal_fails_as_before_unless_git_says_that_it_forgot_the_folder() {
        type Break = fn(&ProjectEntry, &mut WorkspaceEntry);
        let cases: [(&str, Break); 8] = [
            ("changes are there", |_, entry| {
                fs::write(entry.git_root.join("new.txt"), "new\n").unwrap();
            }),
            ("git still lists it", |_, entry| {
                fs::remove_file(entry.git_root.join(".git")).unwrap();
            }),
            ("Exeora did not make it", |project, entry| {
                forget(project, entry);
                entry.managed = false;
            }),
            ("the project is another clone now", |project, entry| {
                fs::write(entry.git_root.join("new.txt"), "new\n").unwrap();
                let old = project.root.with_file_name("old");
                fs::rename(&project.root, &old).unwrap();
                git(&old, &["worktree", "repair"]);
                let from = for_git(&old);
                let to = for_git(&project.root);
                git(&old, &["clone", "--quiet", &from, &to]);
                git(&project.root, &["branch", "fix/login"]);
            }),
            ("the record is of another folder now", |project, entry| {
                let link = fs::read(entry.git_root.join(".git")).unwrap();
                let from = for_git(&entry.git_root);
                let to = for_git(&entry.git_root.with_file_name("moved"));
                git(&project.root, &["worktree", "move", &from, &to]);
                fs::create_dir(&entry.git_root).unwrap();
                fs::write(entry.git_root.join(".git"), link).unwrap();
            }),
            ("another clone's record is gone", |project, entry| {
                let link = fs::read(entry.git_root.join(".git")).unwrap();
                forget(project, entry);
                let old = project.root.with_file_name("old");
                // Git writes the path with these slashes on Windows too.
                let name = project.root.file_name().unwrap().to_string_lossy();
                let record = |name: &str| format!("/{name}/.git/worktrees/");
                let link = String::from_utf8(link).unwrap();
                let moved = link.replace(&record(&name), &record("old"));
                assert_ne!(moved, link);
                fs::write(entry.git_root.join(".git"), moved).unwrap();
                fs::rename(&project.root, &old).unwrap();
                let from = for_git(&old);
                let to = for_git(&project.root);
                git(&old, &["clone", "--quiet", &from, &to]);
                git(&project.root, &["branch", "fix/login"]);
            }),
            ("the repository is gone", |project, entry| {
                forget(project, entry);
                fs::rename(project.root.join(".git"), project.root.join("gone")).unwrap();
            }),
            ("another repository answers", |project, entry| {
                forget(project, entry);
                fs::rename(project.root.join(".git"), project.root.join("gone")).unwrap();
                git(project.root.parent().unwrap(), &["init"]);
            }),
        ];
        for (what, broken) in cases {
            let temp = tempdir().expect("temp directory");
            let (mut config, project, mut entry, gateway) = removable(temp.path()).await;
            let api = gateway.api().await;
            broken(&project, &mut entry);
            record(&mut config, &entry).expect("record");
            for force in [false, true] {
                // Forced, git deletes what was only changed.
                if force && what == "changes are there" {
                    continue;
                }
                let outcome =
                    remove(&mut config, &api, &project, entry.clone(), force, false).await;
                assert!(outcome.is_err(), "{what}, {force}");
                assert!(entry.git_root.exists(), "{what}, {force}");
                assert_eq!(
                    config.data().workspaces[0].sync_state,
                    WorkspaceSyncState::Active,
                    "{what}, {force}"
                );
            }
            assert!(gateway.received().is_empty(), "{what}");
        }
    }
}
