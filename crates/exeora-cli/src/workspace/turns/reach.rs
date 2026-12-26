//! What an action on a project can touch: the project's folder, the working
//! tree it is in, and the git directories behind that, which worktrees share.
//!
//! All of it is read from files, the way git finds it. Two actions meet when
//! a folder of one is inside a folder of the other, or is the same folder.
//! That covers nested repositories, submodules (their git directories are
//! inside the outer one) and folders that are not a repository yet. When a
//! file does not read as expected the answer is everything, never less.

use crate::tools::fold_name;
use serde_json::Value;
use std::{
    collections::HashSet,
    env, fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

/// Any of these points git somewhere else than where the project is.
const GIT_VARIABLES: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];
const MAX_REPOSITORIES: usize = 1_000;
const MAX_FILE: u64 = 4_000_000;

/// The remotes an action talks to, which can be folders of this machine.
#[derive(Clone)]
pub(super) enum Remotes {
    Unused,
    Configured,
    /// And this one, by its name or its address.
    Named(String),
}

impl Remotes {
    pub(super) fn of(action: &Value) -> Self {
        let text = |key| action.get(key).and_then(Value::as_str);
        match text("action") {
            Some("fetch" | "pull" | "push" | "sync") => {
                text("remote").map_or(Self::Configured, |remote| Self::Named(remote.to_owned()))
            }
            _ => Self::Unused,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Reach {
    Everything,
    Folders(Vec<Folder>),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Folder {
    /// The names on the way to it, with case and Unicode forms folded: some
    /// file systems ignore them.
    names: Vec<String>,
    identity: Option<Identity>,
    /// Of the folders above it.
    above: Vec<Identity>,
}

/// What the file system calls a folder, whatever path leads to it.
type Identity = (u64, u64);

impl Folder {
    fn new(path: &Path) -> Self {
        Self {
            names: path
                .components()
                .map(|name| fold_name(&name.as_os_str().to_string_lossy()))
                .collect(),
            identity: identity(path),
            above: path.ancestors().skip(1).filter_map(identity).collect(),
        }
    }

    fn holds(&self, other: &Self) -> bool {
        other.names.starts_with(&self.names)
            || self.identity.is_some_and(|identity| {
                other.identity == Some(identity) || other.above.contains(&identity)
            })
    }
}

#[cfg(unix)]
fn identity(path: &Path) -> Option<Identity> {
    use std::os::unix::fs::MetadataExt;
    let found = fs::metadata(path).ok()?;
    Some((found.dev(), found.ino()))
}

#[cfg(not(unix))]
fn identity(_: &Path) -> Option<Identity> {
    None
}

impl Reach {
    /// Away from the thread that serves the connection: a disk can be slow.
    pub(super) async fn find(root: &Path, remotes: &Remotes) -> Self {
        let (root, remotes) = (root.to_owned(), remotes.clone());
        tokio::task::spawn_blocking(move || Self::look(&root, &remotes))
            .await
            .unwrap_or(Self::Everything)
    }

    pub(super) fn look(root: &Path, remotes: &Remotes) -> Self {
        let mut found = Found::default();
        let elsewhere = GIT_VARIABLES.iter().any(|name| env::var_os(name).is_some());
        if elsewhere || found.project(root, remotes).is_none() {
            return Self::Everything;
        }
        Self::Folders(found.folders.iter().map(|path| Folder::new(path)).collect())
    }

    pub(super) fn meets(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Folders(ours), Self::Folders(theirs)) => ours
                .iter()
                .any(|our| theirs.iter().any(|it| our.holds(it) || it.holds(our))),
            _ => true,
        }
    }

    /// Whether who waited for this may do what needs `now`.
    pub(super) fn covers(&self, now: &Self) -> bool {
        match (self, now) {
            (Self::Everything, _) => true,
            (_, Self::Everything) => false,
            (Self::Folders(held), Self::Folders(needed)) => {
                needed.iter().all(|folder| held.contains(folder))
            }
        }
    }
}

/// The folders found so far. A step answers `None` when it cannot tell.
#[derive(Default)]
struct Found {
    /// Canonical, none of them inside one before it.
    folders: Vec<PathBuf>,
    /// What was read already, and whether with its remotes.
    seen: HashSet<(PathBuf, bool)>,
}

impl Found {
    fn project(&mut self, root: &Path, remotes: &Remotes) -> Option<()> {
        let root = self.add(root)?;
        // Up to the repository git would use. One that git would skip is
        // counted as well.
        for folder in root.ancestors() {
            if self.repository(folder, !matches!(remotes, Remotes::Unused))? {
                if let Remotes::Named(remote) = remotes {
                    self.remote(folder, remote)?;
                }
                break;
            }
        }
        Some(())
    }

    /// The repository whose working tree or git directory is `folder`.
    /// Answers whether git would take it.
    fn repository(&mut self, folder: &Path, remotes: bool) -> Option<bool> {
        let entry = folder.join(".git");
        let git_dir = match fs::metadata(&entry) {
            Ok(kind) if kind.is_dir() => entry,
            Ok(kind) if kind.is_file() => {
                let text = read(&entry)??;
                folder.join(path_of(text.strip_prefix(b"gitdir: ")?)?)
            }
            Ok(_) => return None,
            Err(error) if error.kind() != ErrorKind::NotFound => return None,
            Err(_) if has_head(folder) => folder.to_owned(),
            Err(_) => return Some(false),
        };
        self.add(folder)?;
        let git_dir = self.add(&git_dir)?;
        if !self.seen.insert((git_dir.clone(), remotes)) {
            return Some(true);
        }
        if self.seen.len() > MAX_REPOSITORIES {
            return None;
        }
        let common = match read(&git_dir.join("commondir"))? {
            Some(text) => self.add(&git_dir.join(path_of(&text)?))?,
            None => git_dir.clone(),
        };
        // Links to those of another repository, in some layouts.
        self.add(&common.join("refs"))?;
        self.objects(&common.join("objects"))?;
        for file in [common.join("config"), git_dir.join("config.worktree")] {
            for (name, value) in settings(&file)? {
                match name.as_str() {
                    "worktree" => {
                        self.add(&common.join(value?))?;
                    }
                    "url" | "pushurl" if remotes => self.remote(folder, &value?)?,
                    // The addresses can be others than the ones written here.
                    "insteadof" | "pushinsteadof" | "path" if remotes => return None,
                    _ => {}
                }
            }
        }
        for (name, value) in settings(&folder.join(".gitmodules"))? {
            if name == "path" {
                self.repository(&folder.join(value?), remotes)?;
            }
        }
        let whole = ["objects", "refs"].map(|name| common.join(name).is_dir());
        Some(has_head(&git_dir) && whole == [true, true])
    }

    /// An object directory, and the ones it borrows from.
    fn objects(&mut self, folder: &Path) -> Option<()> {
        let folder = self.add(folder)?;
        if !self.seen.insert((folder.clone(), false)) {
            return Some(());
        }
        let lenders = read(&folder.join("info/alternates"))?.unwrap_or_default();
        for line in lenders.split(|byte| *byte == b'\n') {
            match line.first() {
                None | Some(b'#') => {}
                Some(b'"') => return None,
                Some(_) => self.objects(&folder.join(path_of(line)?))?,
            }
        }
        Some(())
    }

    /// A push changes the repository it goes to, which can be in a folder of
    /// this machine.
    fn remote(&mut self, from: &Path, address: &str) -> Option<()> {
        let path = match address.strip_prefix("file://") {
            Some(path) if path.contains('%') => return None,
            // Whose folder this is, only git can tell.
            None if address.starts_with('~') => return None,
            Some(path) if cfg!(windows) => path.trim_start_matches('/'),
            Some(path) => path,
            None if is_elsewhere(address) => return Some(()),
            None => address,
        };
        for name in [path.to_owned(), format!("{path}.git")] {
            let place = from.join(name);
            if place.is_dir() {
                self.add(&place)?;
                self.repository(&place, false)?;
            }
        }
        Some(())
    }

    fn add(&mut self, path: &Path) -> Option<PathBuf> {
        let path = canonical(path)?;
        if !self.folders.iter().any(|folder| path.starts_with(folder)) {
            self.folders.push(path.clone());
        }
        Some(path)
    }
}

/// The path without links, also when its last parts are not there.
fn canonical(path: &Path) -> Option<PathBuf> {
    match fs::canonicalize(path) {
        Ok(path) => Some(path),
        // A link that leads nowhere could lead anywhere later.
        Err(error) if error.kind() == ErrorKind::NotFound && path.read_link().is_err() => {
            Some(canonical(path.parent()?)?.join(path.file_name()?))
        }
        Err(_) => None,
    }
}

/// The start of a git directory, as git checks it.
fn has_head(folder: &Path) -> bool {
    let head = folder.join("HEAD");
    match read(&head) {
        Some(Some(text)) => {
            text.starts_with(b"ref:")
                || (text.len() >= 40 && text[..40].iter().all(u8::is_ascii_hexdigit))
        }
        _ => head.read_link().is_ok(),
    }
}

/// `Some(None)` when there is no such file.
fn read(path: &Path) -> Option<Option<Vec<u8>>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Some(None);
        }
        Err(_) => return None,
    };
    let mut text = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut text).ok()?;
    (text.len() as u64 <= MAX_FILE).then_some(Some(text))
}

/// A path as git writes one in a file of its own.
fn path_of(text: &[u8]) -> Option<PathBuf> {
    let end = text
        .iter()
        .rposition(|byte| !matches!(byte, b'\r' | b'\n'))?;
    let text = &text[..=end];
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(std::ffi::OsStr::from_bytes(text).into())
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(text).ok().map(PathBuf::from)
    }
}

/// `host:path` and `scheme://`, told from a path as git does it.
fn is_elsewhere(address: &str) -> bool {
    let drive = cfg!(windows) && address.as_bytes().get(1) == Some(&b':');
    let before = address.split_once(':').map(|(before, _)| before);
    !drive && before.is_some_and(|before| !before.contains('/'))
}

/// The settings of a file in git's format: names without their section, in
/// lower case, and values, or `None` for one that is not on one line.
fn settings(file: &Path) -> Option<Vec<(String, Option<String>)>> {
    let text = read(file)?.unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let mut found = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim_start();
        // A setting can follow the header of its section, and a header can
        // have a bracket inside quotes: what follows any of them counts.
        let after_header = line
            .match_indices(']')
            .filter(|_| line.starts_with('['))
            .map(|(at, _)| &line[at + 1..]);
        for setting in std::iter::once(line).chain(after_header) {
            if let Some((name, value)) = setting.split_once('=') {
                found.push((name.trim().to_ascii_lowercase(), unquoted(value.trim())));
            }
        }
    }
    Some(found)
}

fn unquoted(value: &str) -> Option<String> {
    let mut text = String::new();
    let mut quoted = false;
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        match character {
            '"' => quoted = !quoted,
            '\\' => text.push(match characters.next()? {
                'n' => '\n',
                't' => '\t',
                other => other,
            }),
            '#' | ';' if !quoted => {
                text.truncate(text.trim_end().len());
                break;
            }
            // Not UTF-8, so not the path it seems to be.
            char::REPLACEMENT_CHARACTER => return None,
            other => text.push(other),
        }
    }
    Some(text)
}
