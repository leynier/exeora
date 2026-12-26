//! Files that are nobody's business but the user the CLI runs as.
//!
//! A script of the project, the state of its runs, a token for GitHub: each
//! is written whole or not at all, and readable by its owner alone. Written
//! whole means written beside the file and renamed over it, so a reader
//! never finds half of one and a crash leaves the old one in place.
//!
//! A home or a `~/.config` can be behind a link. It is followed when nobody
//! else can change where it leads (`links.rs`), and from then on the path
//! without links is the one that is used.

mod links;

pub(crate) use links::refusal;
use links::resolve;
use std::{
    fs, io,
    io::{Read, Write},
    path::{Path, PathBuf},
};

/// Makes the directory and what leads to it, and closes it to everybody but
/// its owner. One that exists is closed too, whoever made it.
pub(crate) fn directory(path: &Path) -> io::Result<()> {
    restrict(&make_way(path)?, 0o700)
}

/// Makes the directory a private file goes in and leaves one that exists as
/// it is. Answers with where it is, without links.
pub(crate) fn make_way(path: &Path) -> io::Result<PathBuf> {
    make_way_with(path, |place| fs::create_dir_all(place))
}

fn make_way_with(path: &Path, make: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<PathBuf> {
    let place = resolve(path)?;
    make(&place)?;
    // Whatever came into being meanwhile has to pass as well.
    let made = resolve(path)?;
    if made != place {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private directory changed while it was being made",
        ));
    }
    Ok(made)
}

/// Where a private file is, without links on the way to it.
fn place_of(path: &Path) -> io::Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Ok(resolve(parent)?.join(name)),
        _ => Ok(path.to_owned()),
    }
}

/// Replaces the file with `bytes`, with `mode` as its permissions from the
/// moment it exists.
pub(crate) fn write(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let path = &place_of(path)?;
    let temporary = beside(path);
    let written = (|| {
        let mut file = create(&temporary, mode)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    let moved = written.and_then(|()| fs::rename(&temporary, path));
    if moved.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    moved
}

/// Removes a private file without allowing a parent that somebody else linked to
/// redirect the path outside its intended directory. Removing the final symlink itself is
/// safe and is left to the platform's unlink operation.
pub(crate) fn remove(path: &Path) -> io::Result<()> {
    fs::remove_file(place_of(path)?)
}

/// Reads a private file without following a symlink or retaining an
/// unbounded attacker-controlled body. The fallback credential file is
/// user-owned state, so refusing an old/shared file is safer than sending its
/// contents as a bearer token.
pub(crate) fn read(path: &Path, max_bytes: usize) -> io::Result<Vec<u8>> {
    let path = &place_of(path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private file cannot be a symlink",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "private file is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
            || metadata.nlink() != 1
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "private file is not owned exclusively by this account",
            ));
        }
    }
    let mut bytes = Vec::with_capacity(max_bytes.min(4096));
    file.take((max_bytes.saturating_add(1)) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "private file is too large",
        ));
    }
    Ok(bytes)
}

fn beside(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()))
}

#[cfg(unix)]
fn create(path: &Path, mode: u32) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(path)?;
    // The mode asked for at creation is cut down by the umask; this is not.
    restrict(path, mode)?;
    Ok(file)
}

#[cfg(not(unix))]
fn create(path: &Path, _mode: u32) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{directory, read, write};
    #[cfg(unix)]
    use super::{make_way_with, remove};

    #[test]
    fn replaces_a_file_whole_and_leaves_nothing_beside_it() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("a/b");
        directory(&folder).unwrap();
        let path = folder.join("state.json");
        write(&path, b"one", 0o600).unwrap();
        write(&path, b"two", 0o600).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        let names: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(names, ["state.json"]);
    }

    #[test]
    fn reads_only_a_private_regular_file_within_the_limit() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("private");
        directory(&folder).unwrap();
        let path = folder.join("state.json");
        write(&path, b"{}", 0o600).unwrap();
        assert_eq!(read(&path, 16).unwrap(), b"{}");
        assert!(read(&path, 1).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlink_when_reading_a_private_file() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("secret");
        std::fs::write(&target, b"token").unwrap();
        let path = home.path().join("link");
        std::os::unix::fs::symlink(target, &path).unwrap();
        assert!(read(&path, 16).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn keeps_everybody_else_out() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("hooks");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        directory(&folder).unwrap();
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        write(&folder.join("state.json"), b"{}", 0o600).unwrap();
        assert_eq!(mode(&folder.join("state.json")), 0o600);
        write(&folder.join("install.sh"), b"true", 0o700).unwrap();
        assert_eq!(mode(&folder.join("install.sh")), 0o700);
    }

    /// A home on another disk, a `~/.config` kept with other dotfiles.
    #[cfg(unix)]
    #[test]
    fn keeps_files_behind_the_links_of_their_owner() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        let config = disk.path().join("dotfiles/config");
        std::fs::create_dir_all(&config).unwrap();
        symlink(&config, home.path().join(".config")).unwrap();
        let folder = home.path().join(".config/exeora");
        directory(&folder).unwrap();
        let path = folder.join("state.json");
        write(&path, b"{}", 0o600).unwrap();
        assert_eq!(read(&path, 16).unwrap(), b"{}");

        // As closed as anywhere else, and the link is still there.
        let real = config.join("exeora");
        for (path, expected) in [(real.clone(), 0o700), (real.join("state.json"), 0o600)] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, expected);
        }
        assert!(home.path().join(".config").is_symlink());

        // The file itself has the same rules as before.
        std::fs::set_permissions(
            real.join("state.json"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(read(&path, 16).is_err());
        remove(&path).unwrap();
        assert!(!real.join("state.json").exists());
        std::fs::write(home.path().join("elsewhere"), b"token").unwrap();
        symlink(home.path().join("elsewhere"), real.join("state.json")).unwrap();
        assert!(read(&path, 16).is_err());
    }

    /// The way is looked at again once the folder is there.
    #[cfg(unix)]
    #[test]
    fn refuses_a_way_that_changes_while_the_folder_is_made() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let place = tempfile::tempdir().unwrap();
        let root = place.path().canonicalize().unwrap();
        let (one, two, link) = (root.join("one"), root.join("two"), root.join("link"));
        std::fs::create_dir(&one).unwrap();
        std::fs::create_dir(&two).unwrap();
        symlink(&one, &link).unwrap();
        let folder = link.join("exeora");
        let make = |place: &std::path::Path| std::fs::create_dir_all(place);

        assert_eq!(make_way_with(&folder, make).unwrap(), one.join("exeora"));
        let moved = make_way_with(&folder, |place| {
            make(place)?;
            std::fs::remove_file(&link)?;
            symlink(&two, &link)
        });
        assert!(moved.unwrap_err().to_string().contains("changed while"));
        let opened = make_way_with(&folder, |place| {
            make(place)?;
            std::fs::set_permissions(&two, std::fs::Permissions::from_mode(0o757))
        });
        assert!(opened.unwrap_err().to_string().contains("can write in"));
    }

    /// Nothing is made on the other side of a link that leads nowhere.
    #[cfg(unix)]
    #[test]
    fn makes_nothing_behind_a_link_to_a_folder_that_is_not_there() {
        let home = tempfile::tempdir().unwrap();
        let disk = tempfile::tempdir().unwrap();
        let gone = disk.path().join("gone");
        std::os::unix::fs::symlink(&gone, home.path().join(".config")).unwrap();
        let folder = home.path().join(".config/exeora");
        let path = folder.join("state.json");
        for error in [
            directory(&folder).unwrap_err(),
            write(&path, b"{}", 0o600).unwrap_err(),
            // Not the "no such file" that means "not signed in".
            read(&path, 16).unwrap_err(),
            remove(&path).unwrap_err(),
        ] {
            let message = error.to_string();
            assert!(message.contains("which does not exist"), "{message}");
            assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
        }
        assert!(!gone.exists());
    }
}
