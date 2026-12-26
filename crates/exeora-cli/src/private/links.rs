//! Which links may lead to private files.
//!
//! A link is followed when nobody but the person and the system can change
//! where it leads: they made it, and nobody else can replace it or any folder
//! on the way, before it or behind it.

use std::{
    fmt, fs, io,
    path::{Component, Path, PathBuf},
};

/// Links followed on the way to one folder, as many as Linux follows.
const MAX_LINKS: usize = 40;

/// Why a path was refused, and what to do about it.
#[derive(Debug)]
struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

fn refused(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, Refused(message))
}

/// The message for the person when a refused path is what went wrong, however
/// deep in the error. It names folders of theirs and nothing that is in them.
pub(crate) fn refusal(error: &anyhow::Error) -> Option<String> {
    error
        .chain()
        .filter_map(|cause| cause.downcast_ref::<io::Error>()?.get_ref())
        .find_map(|cause| Some(cause.downcast_ref::<Refused>()?.to_string()))
}

/// The same folder without links on the way to it. Its last parts may be
/// missing, but not what a link leads to.
pub(super) fn resolve(path: &Path) -> io::Result<PathBuf> {
    resolve_for(path, &Account::current())
}

fn resolve_for(path: &Path, account: &Account) -> io::Result<PathBuf> {
    let mut current = PathBuf::new();
    // What is still to be walked, the next part last.
    let mut rest = parts(path);
    let mut links = 0;
    while let Some(part) = rest.pop() {
        let holder = current.clone();
        if part == Path::new("..") {
            // Nothing before it is a link any more, so this is its parent.
            if current.as_os_str().is_empty() || current.ends_with("..") {
                current.push(part);
            } else {
                current.pop();
            }
            if links == 0 {
                continue;
            }
        } else {
            current.push(&part);
        }
        match fs::symlink_metadata(or_here(&current)) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                links += 1;
                account.may_follow(&current, &metadata, &holder)?;
                let target = fs::read_link(&current)?;
                if links > MAX_LINKS {
                    return Err(refused(format!(
                        "{} leads through too many links to keep private files there.",
                        path.display()
                    )));
                }
                match fs::metadata(&current) {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Err(refused(format!(
                            "{} is a link to {}, which does not exist. Create that folder, or \
                             change the link.",
                            current.display(),
                            target.display()
                        )));
                    }
                    Err(error) => {
                        return Err(refused(format!(
                            "Could not follow the link {}: {error}",
                            current.display()
                        )));
                    }
                }
                current = holder;
                rest.extend(parts(&target));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "private directory path contains a non-directory",
                ));
            }
            // A plain path is taken as it is, as ever. With a link every folder
            // counts, since the path does not show where it leads.
            Ok(metadata) if links > 0 => account.may_use(or_here(&current), &metadata)?,
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(current)
}

/// The folder a relative path starts from has no name in it.
fn or_here(folder: &Path) -> &Path {
    if folder.as_os_str().is_empty() {
        Path::new(".")
    } else {
        folder
    }
}

/// The parts of a path from the last to the first. Pushing the root of an
/// absolute one starts over from there.
fn parts(path: &Path) -> Vec<PathBuf> {
    let mut parts = path
        .components()
        .filter(|part| *part != Component::CurDir)
        .map(|part| PathBuf::from(part.as_os_str()))
        .collect::<Vec<_>>();
    parts.reverse();
    parts
}

/// Who the CLI runs as.
#[cfg(unix)]
struct Account(u32);

#[cfg(unix)]
impl Account {
    fn current() -> Self {
        Self(unsafe { libc::geteuid() })
    }

    /// The system's own links, such as `/var` on macOS, count as the person's.
    fn owns(&self, metadata: &fs::Metadata) -> bool {
        use std::os::unix::fs::MetadataExt;
        metadata.uid() == 0 || metadata.uid() == self.0
    }

    /// `holder` is the folder the link is in, without links: who can write
    /// there, or in one above it, can put another link in its place.
    fn may_follow(&self, link: &Path, metadata: &fs::Metadata, holder: &Path) -> io::Result<()> {
        if !self.owns(metadata) {
            return Err(refused(format!(
                "{} is a link that another account made, so Exeora keeps no private files \
                 behind it. Replace it with a folder, or with a link of your own.",
                link.display()
            )));
        }
        for folder in or_here(holder).canonicalize()?.ancestors() {
            self.may_use(folder, &fs::symlink_metadata(folder)?)?;
        }
        Ok(())
    }

    fn may_use(&self, folder: &Path, metadata: &fs::Metadata) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        if !self.owns(metadata) {
            return Err(refused(format!(
                "{} belongs to another account, so Exeora keeps no private files behind a link \
                 that goes through it. Link to a folder of your own.",
                folder.display()
            )));
        }
        if others_can_replace(metadata.mode(), metadata.uid(), metadata.gid()) {
            return Err(refused(format!(
                "Other accounts can write in {0}, so Exeora keeps no private files behind a link \
                 that goes through it. Take that permission away with `chmod go-w {0}`, or link \
                 to another folder.",
                folder.display()
            )));
        }
        Ok(())
    }
}

/// Whether somebody who does not own a folder can replace what is in it. Where
/// the sticky bit is set, as in /tmp, only the owner of an entry can. A group
/// with the number of the owner is the private one many systems give each
/// account.
#[cfg(unix)]
fn others_can_replace(mode: u32, owner: u32, group: u32) -> bool {
    let shared = mode & 0o002 != 0 || (mode & 0o020 != 0 && group != owner);
    shared && mode & 0o1000 == 0
}

/// Who made a link is not looked up here, so none is followed.
#[cfg(not(unix))]
struct Account;

#[cfg(not(unix))]
impl Account {
    fn current() -> Self {
        Self
    }

    fn may_follow(&self, link: &Path, _: &fs::Metadata, _: &Path) -> io::Result<()> {
        Err(refused(format!(
            "{} is a link, and on this system Exeora keeps no private files behind one. Replace \
             it with a folder.",
            link.display()
        )))
    }

    fn may_use(&self, _: &Path, _: &fs::Metadata) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use tempfile::{TempDir, tempdir};

    /// A home with `link`, and the folder it leads to, without links itself.
    fn linked() -> (TempDir, PathBuf, PathBuf) {
        let place = tempdir().unwrap();
        let root = place.path().canonicalize().unwrap();
        let (home, target) = (root.join("home"), root.join("disk/config"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&target).unwrap();
        symlink(&target, home.join("link")).unwrap();
        (place, home, target)
    }

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn message(path: &Path) -> String {
        let error = resolve(path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        refusal(&anyhow::Error::new(error).context("Could not read it")).unwrap()
    }

    #[test]
    fn follows_the_links_of_the_person_to_the_folder_behind_them() {
        let (_place, home, target) = linked();
        symlink("link", home.join("relative")).unwrap();
        symlink("../home/relative", home.join("chain")).unwrap();
        fs::create_dir(target.join("nested")).unwrap();
        for (way, expected) in [
            ("link", target.clone()),
            ("relative/exeora/chatgpt", target.join("exeora/chatgpt")),
            ("chain/nested", target.join("nested")),
            ("./link/../config", target.clone()),
            ("plain/missing", home.join("plain/missing")),
        ] {
            assert_eq!(resolve(&home.join(way)).unwrap(), expected, "{way}");
        }
    }

    #[test]
    fn refuses_what_another_account_made() {
        use std::os::unix::fs::{chown, lchown};
        let (_place, home, target) = linked();
        // What root owns counts as anybody's own, so root gives it away first.
        let owner = match Account::current().0 {
            0 => 1,
            me => me,
        };
        if owner != Account::current().0 {
            lchown(home.join("link"), Some(owner), None).unwrap();
            for folder in [&home, &target] {
                chown(folder, Some(owner), None).unwrap();
            }
        }
        assert!(resolve_for(&home.join("link"), &Account(owner)).is_ok());
        // Seen by somebody else, all of it is another account's.
        let other = Account(owner + 1);
        let error = resolve_for(&home.join("link/exeora"), &other).unwrap_err();
        let expected = format!(
            "{} is a link that another account made",
            home.join("link").display()
        );
        assert!(error.to_string().starts_with(&expected), "{error}");
        assert!(resolve_for(&home.join("exeora"), &other).is_ok());
        let metadata = fs::symlink_metadata(&home).unwrap();
        let error = other.may_use(&home, &metadata).unwrap_err().to_string();
        assert!(error.contains("belongs to another account"), "{error}");
    }

    #[test]
    fn refuses_a_link_that_others_can_replace() {
        let (_place, home, target) = linked();
        let link = home.join("link");
        chmod(&home, 0o777);
        let refused = message(&link);
        assert!(
            refused.contains(&format!("chmod go-w {}", home.display())),
            "{refused}"
        );
        // Nobody can replace what is not theirs in a folder like /tmp.
        chmod(&home, 0o1777);
        assert_eq!(resolve(&link).unwrap(), target);
        chmod(&home, 0o755);
        assert_eq!(resolve(&link).unwrap(), target);
    }

    #[test]
    fn refuses_a_folder_behind_a_link_that_others_can_change() {
        let (_place, home, target) = linked();
        let link = home.join("link");
        for folder in [target.clone(), target.parent().unwrap().to_owned()] {
            chmod(&folder, 0o757);
            let refused = message(&link.join("exeora"));
            assert!(refused.contains(&folder.display().to_string()), "{refused}");
            chmod(&folder, 0o755);
        }
        // The same folder without a link is taken as ever.
        chmod(&target, 0o757);
        assert!(resolve(&target).is_ok());
    }

    #[test]
    fn refuses_a_link_below_a_folder_that_others_can_change() {
        let (_place, home, target) = linked();
        let deep = home.join("one/two");
        fs::create_dir_all(&deep).unwrap();
        symlink(&target, deep.join("link")).unwrap();
        for folder in [&deep, &home.join("one"), &home] {
            chmod(folder, 0o757);
            let refused = message(&deep.join("link/exeora"));
            let expected = format!("can write in {},", folder.display());
            assert!(refused.contains(&expected), "{refused}");
            // Without a link it is taken as ever.
            assert!(resolve(&deep.join("exeora")).is_ok());
            chmod(folder, 0o755);
        }
        assert_eq!(resolve(&deep.join("link")).unwrap(), target);
    }

    #[test]
    fn refuses_a_way_up_through_a_folder_that_others_can_change() {
        let (_place, home, target) = linked();
        fs::create_dir_all(home.join("one/two")).unwrap();
        symlink("../../../disk/config", home.join("one/two/up")).unwrap();
        symlink(home.join("one/two/.."), home.join("back")).unwrap();
        let (up, back) = (home.join("one/two/up"), home.join("back"));
        assert_eq!(resolve(&up).unwrap(), target);
        assert_eq!(resolve(&back).unwrap(), home.join("one"));
        for way in [&up, &back] {
            chmod(&home.join("one"), 0o757);
            let refused = message(way);
            let expected = format!("can write in {},", home.join("one").display());
            assert!(refused.contains(&expected), "{refused}");
            chmod(&home.join("one"), 0o755);
        }
    }

    #[test]
    fn a_group_counts_as_others_unless_it_is_the_private_one() {
        for (mode, owner, group, expected) in [
            (0o755, 1000, 50, false),
            (0o775, 1000, 1000, false),
            (0o775, 1000, 50, true),
            (0o775, 0, 50, true),
            (0o770, 1000, 50, true),
            (0o757, 1000, 1000, true),
            // Nobody can replace what is not theirs in a folder like /tmp.
            (0o1777, 0, 0, false),
            (0o1775, 1000, 50, false),
        ] {
            let found = others_can_replace(mode, owner, group);
            assert_eq!(found, expected, "{mode:o} {owner} {group}");
        }
    }

    #[test]
    fn says_what_is_wrong_with_a_link_that_leads_nowhere() {
        let (_place, home, target) = linked();
        fs::remove_dir(&target).unwrap();
        assert_eq!(
            message(&home.join("link/exeora")),
            format!(
                "{} is a link to {}, which does not exist. Create that folder, or change the link.",
                home.join("link").display(),
                target.display()
            )
        );
        symlink("two", home.join("one")).unwrap();
        symlink("one", home.join("two")).unwrap();
        assert!(message(&home.join("one/exeora")).starts_with("Could not follow the link"));
    }
}
