//! Which entries of a folder git ignores, for the Explorer.
//!
//! `git check-ignore` compares every path it is asked about with every entry
//! of the index, because a tracked file is never ignored. In a large
//! repository nearly all of that work is for paths no rule covers. So the
//! rules are asked first, without the index, and then the index only about
//! the paths a rule covers.

use super::git::{GitOutput, GitWorkspace, MAX_GIT_OUTPUT};
use crate::error::ExeoraError;
use std::{
    collections::HashSet,
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

const WITH_INDEX: &[&str] = &["check-ignore", "-z", "--stdin"];
const RULES_ONLY: &[&str] = &["check-ignore", "--no-index", "-z", "--stdin"];
/// Paths times index entries from which comparing them costs more than the
/// one or two processes that avoid it. Under it one command does it all.
const WORTH_SPLITTING: usize = 200_000;

/// Which of the paths, all of them entries of `directory`, git ignores. None
/// outside a repository.
pub(super) async fn ignored_paths(
    git: &GitWorkspace,
    root: &Path,
    directory: &str,
    paths: &[String],
    cancel: &CancellationToken,
) -> Result<HashSet<String>, ExeoraError> {
    ignored_from(git, root, directory, paths, WORTH_SPLITTING, cancel).await
}

/// The answer is the one `check-ignore` gives for all the paths at once. It
/// names a path when a rule covers it and the index does not hold it, nor
/// anything under it. The rules are the same with and without the index but
/// for one case, which `comparable_entries` leaves out, so a path that no rule
/// covers without the index is not in the answer, and for the rest the same
/// command decides.
async fn ignored_from(
    git: &GitWorkspace,
    root: &Path,
    directory: &str,
    paths: &[String],
    worth_splitting: usize,
    cancel: &CancellationToken,
) -> Result<HashSet<String>, ExeoraError> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let all = paths.join("\0");
    let checked = root.to_owned();
    let entries = tokio::task::spawn_blocking(move || comparable_entries(&checked))
        .await
        .map_err(|error| ExeoraError::tool(format!("Could not read the index: {error}")))?;
    // An answer that `run` could cut short is left to the one command.
    let split = all.len() < MAX_GIT_OUTPUT
        && entries.is_some_and(|entries| entries.saturating_mul(paths.len()) >= worth_splitting);
    if !split {
        return with_index(git, root, &all, cancel).await;
    }

    // The folder goes along when its name means only itself to git, which
    // reads these paths as patterns.
    let folder = (!directory.is_empty()
        && !directory.starts_with(':')
        && !directory.contains(['*', '?', '[', '\\']))
    .then_some(directory);
    let asked = folder.map_or_else(|| all.clone(), |folder| format!("{folder}\0{all}"));
    let rules = git
        .run(root, RULES_ONLY, Some(asked.as_bytes()), cancel)
        .await?;
    match rules.code {
        Some(0) => {}
        Some(1) => return Ok(HashSet::new()),
        // Not a repository, a name git refuses or a git without the option.
        _ => return with_index(git, root, &all, cancel).await,
    }
    let mut covered = names(&rules).collect::<Vec<_>>();
    if let Some(folder) = folder
        && covered.first().is_some_and(|first| first == folder)
    {
        covered.remove(0);
        // An ignored folder has nothing tracked in it, and a rule that covers
        // a folder covers all it holds: one comparison answers for them all,
        // as in `node_modules`.
        if !with_index(git, root, folder, cancel).await?.is_empty() {
            return Ok(paths.iter().cloned().collect());
        }
    }
    with_index(git, root, &covered.join("\0"), cancel).await
}

async fn with_index(
    git: &GitWorkspace,
    root: &Path,
    input: &str,
    cancel: &CancellationToken,
) -> Result<HashSet<String>, ExeoraError> {
    let output = git
        .run(root, WITH_INDEX, Some(input.as_bytes()), cancel)
        .await?;
    // 1 is "none of them"; anything else that is not success is not a repository.
    if !output.success {
        return Ok(HashSet::new());
    }
    Ok(names(&output).collect())
}

fn names(output: &GitOutput) -> impl Iterator<Item = String> + '_ {
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
}

/// How many entries the index holds, when the rules are sure to be the same
/// without it.
///
/// Git reads a `.gitignore` that is not on disk from the index if its entry is
/// marked `skip-worktree`, as in a sparse checkout. Version 2 of the index
/// cannot hold that mark. Other versions, a split index and whatever this does
/// not recognize give nothing, and then one command answers with the index.
fn comparable_entries(root: &Path) -> Option<usize> {
    if ["GIT_DIR", "GIT_INDEX_FILE"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return None;
    }
    // Git looks for the repository from where the folder really is.
    let git_dir = git_dir(&fs::canonicalize(root).ok()?)?;
    let index = git_dir.join("index");
    if !fs::metadata(&index).ok()?.is_file() {
        return None;
    }
    let mut header = [0; 12];
    fs::File::open(index).ok()?.read_exact(&mut header).ok()?;
    let entries = header.strip_prefix(b"DIRC\0\0\0\x02")?;
    let split_index = fs::read_dir(git_dir).ok()?.flatten().any(|entry| {
        entry
            .file_name()
            .to_string_lossy()
            .starts_with("sharedindex.")
    });
    if split_index {
        return None;
    }
    usize::try_from(u32::from_be_bytes(entries.try_into().ok()?)).ok()
}

/// The `.git` directory of the checkout, or the one a worktree or a submodule
/// points at from its `.git` file.
fn git_dir(root: &Path) -> Option<PathBuf> {
    let (parent, found, metadata) = root.ancestors().find_map(|parent| {
        let found = parent.join(".git");
        let metadata = fs::metadata(&found).ok()?;
        Some((parent, found, metadata))
    })?;
    if metadata.is_dir() {
        return Some(found);
    }
    if !metadata.is_file() {
        return None;
    }
    let pointer = fs::read_to_string(found).ok()?;
    let target = pointer.strip_prefix("gitdir: ")?;
    Some(parent.join(target.trim_end_matches(['\r', '\n'])))
}

#[cfg(test)]
mod tests;
