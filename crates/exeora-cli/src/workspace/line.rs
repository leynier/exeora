//! The line that is being typed into a terminal, for the moment it is closed.

use std::collections::VecDeque;

const PASTE_BEGINS: &[u8; 6] = b"\x1b[200~";
const PASTE_ENDS: &[u8; 6] = b"\x1b[201~";

/// Whether the keys so far end in the middle of a line.
#[derive(Default)]
pub(super) struct Line {
    pub(super) begun: bool,
    /// An Enter in a pasted text ends nothing.
    pasted: bool,
    last: VecDeque<u8>,
}

impl Line {
    pub(super) fn add(&mut self, key: u8, interrupt: Option<u8>) {
        if self.last.len() == PASTE_BEGINS.len() {
            self.last.pop_front();
        }
        self.last.push_back(key);
        if self.last.iter().eq(PASTE_BEGINS) {
            self.pasted = true;
        } else if self.last.iter().eq(PASTE_ENDS) || Some(key) == interrupt {
            self.pasted = false;
        }
        let ends = matches!(key, b'\r' | b'\n') || Some(key) == interrupt;
        self.begun = self.pasted || !ends;
    }
}

/// Whether the terminal behind `master` takes a key at once, which it does not
/// when it is full of keys that nobody has read.
#[cfg(unix)]
pub(crate) fn room_of(master: &dyn portable_pty::MasterPty) -> impl Fn() -> bool + Send + use<> {
    use std::os::fd::{AsRawFd, BorrowedFd};
    let terminal = master.as_raw_fd().and_then(|fd| {
        // SAFETY: `master` keeps the descriptor open during this call.
        unsafe { BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .ok()
    });
    move || {
        terminal.as_ref().is_some_and(|terminal| {
            let mut poll = libc::pollfd {
                fd: terminal.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one entry, which outlives the call, for an open descriptor.
            unsafe { libc::poll(&raw mut poll, 1, 0) == 1 && poll.revents & libc::POLLOUT != 0 }
        })
    }
}

/// Nothing is left of the shell there that could run half a line.
#[cfg(not(unix))]
pub(crate) fn room_of(_master: &dyn portable_pty::MasterPty) -> impl Fn() -> bool + Send + use<> {
    || false
}
