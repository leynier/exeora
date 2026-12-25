//! The patches of many untracked files from one `git diff`.
//!
//! `git diff --no-index` takes one file at a time, a process for each. Here
//! an index of their own, in the temporary folder, lists the files as "to be
//! added" (what `git add -N` records), and one `git diff` against it prints
//! the same bytes. The user's index and objects are neither read nor written.
//! What could read differently that way still goes one by one: anything but a
//! regular file, a file with a filter such as LFS (which must not run more
//! often), a project below the top of its repository (where `--no-index` sees
//! other attributes), and a few settings.

use super::{
    GitWorkspace,
    run::{MAX_GIT_OUTPUT, NULL_DEVICE},
};
use crate::error::ExeoraError;
use std::{
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::TempPath;
use tokio_util::sync::CancellationToken;

/// Below this many files, one process for each costs no more than the
/// questions a batch has to ask first.
const MIN_BATCH: usize = 8;
/// The most bytes of files one batch reads, however little they print.
const MAX_BATCH_READ: usize = 16_000_000;
/// About what the header of a new file takes in a patch.
const HEADER: usize = 100;

const EMPTY_BLOB_SHA1: [u8; 20] = [
    0xe6, 0x9d, 0xe2, 0x9b, 0xb2, 0xd1, 0xd6, 0x43, 0x4b, 0x8b, 0x29, 0xae, 0x77, 0x5a, 0xd8, 0xc2,
    0xe4, 0x8c, 0x53, 0x91,
];
const EMPTY_BLOB_SHA256: [u8; 32] = [
    0x47, 0x3a, 0x0f, 0x4c, 0x3b, 0xe8, 0xa9, 0x36, 0x81, 0xa2, 0x67, 0xe3, 0xb1, 0xe9, 0xa7, 0xdc,
    0xda, 0x11, 0x85, 0x43, 0x6f, 0xe1, 0x41, 0xf7, 0x74, 0x91, 0x20, 0xa3, 0x03, 0x72, 0x18, 0x13,
];

/// What a batch needs to know about the repository.
#[derive(Clone, Copy)]
struct Batching {
    empty_blob: &'static [u8],
    /// Whether any filter is configured, so that attributes must be asked.
    filters: bool,
}

impl GitWorkspace {
    /// Appends the patch of each listed file (`ls-files -z`) until the output
    /// cap is reached. Answers whether files were left out.
    pub(super) async fn append_untracked(
        &self,
        root: &Path,
        listed: &[u8],
        patch: &mut Vec<u8>,
        cancel: &CancellationToken,
    ) -> Result<bool, ExeoraError> {
        let files = listed
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .collect::<Vec<_>>();
        let mut batching = None;
        // For the files looked at so far, whether a batch may show them.
        let mut plain: Vec<bool> = Vec::new();
        let tracked = patch.len();
        let mut read = 0;
        let mut next = 0;
        while next < files.len() {
            if patch.len() >= MAX_GIT_OUTPUT {
                return Ok(true);
            }
            let room = MAX_GIT_OUTPUT - patch.len();
            // A batch needs something in the patch already: git's output is
            // read up to the cap, so only then does a byte past it show.
            if plain.len() <= next && !patch.is_empty() && files.len() - next >= MIN_BATCH {
                plain.resize(next, false);
                // Binary files read much and print little.
                let shown = (patch.len() - tracked).max(1);
                let budget = room
                    .saturating_mul((read / shown).max(1))
                    .min(MAX_BATCH_READ);
                let (looked_at, bytes) = look_at(root, &files[next..], budget).await?;
                read += bytes;
                plain.extend(looked_at);
                if plain[next..].iter().filter(|plain| **plain).count() >= MIN_BATCH {
                    if batching.is_none() {
                        batching = Some(self.batching(root, cancel).await?);
                    }
                    match batching.flatten() {
                        Some(Batching { filters: false, .. }) => {}
                        Some(Batching { empty_blob, .. }) => {
                            let until = plain.len();
                            self.exclude_filtered(
                                root,
                                empty_blob,
                                &files[next..until],
                                &mut plain[next..],
                                cancel,
                            )
                            .await?;
                        }
                        None => plain = vec![false; files.len()],
                    }
                }
            }
            let run = plain.iter().skip(next).take_while(|plain| **plain).count();
            if run >= MIN_BATCH
                && let Some(Batching { empty_blob, .. }) = batching.flatten()
            {
                let batch = &files[next..next + run];
                if let Some((mut output, count)) = self
                    .batch_patch(root, empty_blob, batch, room, cancel)
                    .await?
                {
                    patch.append(&mut output);
                    next += count;
                    continue;
                }
                plain[next..next + run].fill(false);
            }
            let relative = String::from_utf8_lossy(files[next]);
            let file = self.untracked_patch(root, &relative, cancel).await?;
            patch.extend_from_slice(&file.stdout);
            next += 1;
        }
        Ok(false)
    }

    /// `None` where a batch could print something else than `--no-index` does.
    async fn batching(
        &self,
        root: &Path,
        cancel: &CancellationToken,
    ) -> Result<Option<Batching>, ExeoraError> {
        let (place, settings) = tokio::try_join!(
            self.run(
                root,
                &["rev-parse", "--show-prefix", "--show-object-format"],
                None,
                cancel,
            ),
            self.run(
                root,
                &[
                    "config",
                    "-z",
                    "--name-only",
                    "--get-regexp",
                    r"^(diff\.(mnemonicprefix|orderfile)$|filter\.)",
                ],
                None,
                cancel,
            )
        )?;
        // The first line is the path from the top of the repository.
        let empty_blob: &[u8] = match place.stdout.as_slice() {
            b"\nsha1\n" => &EMPTY_BLOB_SHA1,
            b"\nsha256\n" => &EMPTY_BLOB_SHA256,
            _ => return Ok(None),
        };
        // 1 means that no setting matches.
        if !place.success || !matches!(settings.code, Some(0 | 1)) {
            return Ok(None);
        }
        let mut names = settings.stdout.split(|byte| *byte == 0);
        if names.any(|name| name.starts_with(b"diff.")) {
            return Ok(None);
        }
        Ok(Some(Batching {
            empty_blob,
            filters: !settings.stdout.is_empty(),
        }))
    }

    /// Takes the files with a `filter` attribute out of `plain`.
    async fn exclude_filtered(
        &self,
        root: &Path,
        empty_blob: &[u8],
        files: &[&[u8]],
        plain: &mut [bool],
        cancel: &CancellationToken,
    ) -> Result<(), ExeoraError> {
        // An empty index, for `--no-index` reads no attributes from the real one.
        let output = match scratch_index(empty_blob, &[]) {
            Some((_index, path)) => Some(
                self.run_with_env(
                    root,
                    &["check-attr", "-z", "--stdin", "filter"],
                    Some(&files.join(&0)),
                    &[("GIT_INDEX_FILE", &path)],
                    cancel,
                )
                .await?,
            ),
            None => None,
        };
        // `path\0filter\0value\0` for each file, in the order asked.
        let answers = output
            .filter(|output| output.success)
            .map(|output| output.stdout)
            .unwrap_or_default();
        let mut fields = answers.split(|byte| *byte == 0);
        for (file, plain) in files.iter().zip(plain) {
            let answer = (fields.next(), fields.next(), fields.next());
            let unfiltered = matches!(
                answer,
                (Some(path), Some(_), Some(b"unspecified" | b"unset")) if path == *file
            );
            *plain &= unfiltered;
        }
        Ok(())
    }

    /// The patches of `files` as far as `room` allows, and how many files they
    /// are. The last one may pass `room`, as when it is appended on its own.
    /// `None` if they did not all come out as new files, because one failed or
    /// went away: then only one by one can tell what each has to say.
    async fn batch_patch(
        &self,
        root: &Path,
        empty_blob: &[u8],
        files: &[&[u8]],
        room: usize,
        cancel: &CancellationToken,
    ) -> Result<Option<(Vec<u8>, usize)>, ExeoraError> {
        let Some((_index, path)) = scratch_index(empty_blob, files) else {
            return Ok(None);
        };
        let output = self
            .run_with_env(
                root,
                &[
                    // The mode comes from the file, as with --no-index.
                    "-c",
                    "core.fileMode=true",
                    // Nothing here is for a hook, a lock or a sparse index.
                    "-c",
                    "core.fsmonitor=false",
                    "-c",
                    "core.sparseCheckout=false",
                    "-c",
                    "diff.autoRefreshIndex=false",
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--unified=3",
                    "--no-renames",
                ],
                None,
                &[("GIT_INDEX_FILE", &path)],
                cancel,
            )
            .await?;
        if !output.success {
            return Ok(None);
        }
        Ok(cut_batch(output.stdout, files.len(), room))
    }
}

/// Which of the first files are regular ones that a batch may show, going no
/// further than `budget` bytes of patch, and the bytes those are thought to take.
async fn look_at(
    root: &Path,
    files: &[&[u8]],
    budget: usize,
) -> Result<(Vec<bool>, usize), ExeoraError> {
    let root = root.to_owned();
    // No patch is shorter than its header, so no more than these fit.
    let names = files
        .iter()
        .take(budget / HEADER + 1)
        .map(|file| std::str::from_utf8(file).ok().map(PathBuf::from))
        .collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || {
        let mut plain = Vec::new();
        let mut bytes = 0;
        for name in names {
            let size = name
                // `--no-index` reads these two as standard input and as no file.
                .filter(|name| {
                    name != Path::new("-") && !name.as_os_str().eq_ignore_ascii_case(NULL_DEVICE)
                })
                .and_then(|name| std::fs::symlink_metadata(root.join(name)).ok())
                .filter(std::fs::Metadata::is_file)
                .map(|metadata| usize::try_from(metadata.len()).unwrap_or(usize::MAX));
            if let Some(size) = size {
                let total = size.saturating_add(HEADER).saturating_add(bytes);
                if total > budget {
                    // On its own if it is the first, or first in the next look.
                    if plain.is_empty() {
                        plain.push(false);
                    }
                    break;
                }
                bytes = total;
            }
            plain.push(size.is_some());
        }
        (plain, bytes)
    })
    .await
    .map_err(|error| ExeoraError::tool(error.to_string()))
}

/// An index file, removed when dropped, whose entries are all "intent to add".
/// `None` if the temporary folder cannot take it.
fn scratch_index(empty_blob: &[u8], files: &[&[u8]]) -> Option<(TempPath, String)> {
    let mut file = tempfile::Builder::new()
        .prefix("exeora-index-")
        .tempfile()
        .ok()?;
    file.write_all(&index_bytes(empty_blob, files)?).ok()?;
    let index = file.into_temp_path();
    let path = index.to_str()?.to_owned();
    Some((index, path))
}

/// Version 3 of git's index format (`gitformat-index`).
fn index_bytes(empty_blob: &[u8], files: &[&[u8]]) -> Option<Vec<u8>> {
    const REGULAR_FILE: u32 = 0o100_644;
    const EXTENDED: u16 = 0x4000;
    const INTENT_TO_ADD: u16 = 0x2000;
    const NAME_LENGTH: usize = 0x0fff;
    let mut bytes = b"DIRC".to_vec();
    bytes.extend(3_u32.to_be_bytes());
    bytes.extend(u32::try_from(files.len()).ok()?.to_be_bytes());
    for file in files {
        let start = bytes.len();
        // Times, device, inode, mode, owner, group and size: only the mode counts.
        for field in [0, 0, 0, 0, 0, 0, REGULAR_FILE, 0, 0, 0] {
            bytes.extend(field.to_be_bytes());
        }
        bytes.extend(empty_blob);
        let length = u16::try_from(file.len().min(NAME_LENGTH)).ok()?;
        bytes.extend((EXTENDED | length).to_be_bytes());
        bytes.extend(INTENT_TO_ADD.to_be_bytes());
        bytes.extend(*file);
        // One to eight zeros, up to a multiple of eight.
        let padding = 8 - (bytes.len() - start) % 8;
        bytes.resize(bytes.len() + padding, 0);
    }
    // The checksum, which git does not check when it reads an index.
    bytes.resize(bytes.len() + empty_blob.len(), 0);
    Some(bytes)
}

/// Cuts the output of a batch after the file that reaches `room`, and counts
/// the files left in. `None` unless each of the files is in it as a new one.
fn cut_batch(mut output: Vec<u8>, files: usize, room: usize) -> Option<(Vec<u8>, usize)> {
    const NEW_FILE: &[u8] = b"new file mode ";
    // Every line of a file's content has a mark before it, so a line that
    // starts with a "d" is `diff --git`, or `deleted file mode`.
    let first = output.starts_with(b"d").then_some(0);
    let starts = first
        .into_iter()
        .chain(memchr::memmem::find_iter(&output, b"\nd").map(|newline| newline + 1));
    let whole = output.len() <= room;
    let mut count = 0;
    let mut end = output.len();
    for start in starts {
        if start >= room {
            end = start;
            break;
        }
        let header = &output[start..];
        if let Some(newline) = memchr::memchr(b'\n', header) {
            let mode = &header[newline + 1..];
            if !mode.starts_with(&NEW_FILE[..NEW_FILE.len().min(mode.len())]) {
                return None;
            }
        }
        count += 1;
    }
    if count == 0 || count > files || (whole && count < files) {
        return None;
    }
    output.truncate(end);
    Some((output, count))
}

#[cfg(test)]
mod tests;
