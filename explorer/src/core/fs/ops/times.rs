//! The modification times of what is copied or moved.
//!
//! A new item gets the time its original had **before it was read**, so that
//! an original that changes meanwhile is seen to be newer than its copy. A
//! folder that this operation made gets it when everything in it has been
//! dealt with, since filling it changes its time again. A folder that was
//! there is left to the filesystem. A Copy dates a file as soon as it is in
//! place.
//!
//! **A Move dates a file only after its original has been checked and
//! removed, or kept** ([`Dating`]). A server has no identity to tell files by,
//! only size and time, and the original can be the very file that was just
//! replaced, under a second name (another address of the server, say). The new
//! file's own time is what shows that; with the original's time on it, the
//! Move would remove the only copy. Where the new file shows the original's
//! time all the same (written within the same second), it is given another one
//! first, to see whether the original changes with it ([`Dating::mark`]).
//!
//! Links are not given times, access times are not copied, and how exactly a
//! time is kept is up to where it goes (FAT: two seconds, SFTP: one).
//!
//! **A time that can't be set is only logged.** The item is complete, and a
//! Move goes on to remove the original.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::Seen;
use crate::core::fs::entry::FileEntry;
use crate::core::vfs::{Backend, Location};

/// Gives the item at `at`, which this operation made, the time `modified`.
/// Never through a link. `None` sets nothing.
pub(super) async fn set_modified(
    backend: &dyn Backend,
    at: &Location,
    modified: Option<SystemTime>,
) {
    if modified.is_none() {
        return;
    }
    if let Err(err) = backend.set_times(at, None, modified).await {
        eprintln!("skidbladnir: couldn't set the time of {at}: {err}");
    }
}

/// A file that a Move wrote, and the time it is still to be given.
pub(super) struct Dating {
    pub(super) at: Location,
    modified: Option<SystemTime>,
    /// What it was right after it was written, `None` if it couldn't be
    /// looked at.
    written: Option<FileEntry>,
}

impl Dating {
    /// Looks at the file just written at `at`. `modified` is `None` for what
    /// gets no time (a link).
    pub(super) async fn new(
        backend: &dyn Backend,
        at: Location,
        modified: Option<SystemTime>,
    ) -> Self {
        let written = backend.metadata(&at).await.ok();
        Dating {
            at,
            modified,
            written,
        }
    }

    /// Whether there is a time to give it: not for a link, which the Move
    /// judges as it did before files were dated.
    pub(super) fn is_dated(&self) -> bool {
        self.modified.is_some()
    }

    /// Whether what was written can't be told from the original `before`, if
    /// that is the same file: there is no identity to go by, and it shows the
    /// same size and time.
    pub(super) fn may_be(&self, before: &Seen) -> bool {
        self.written
            .as_ref()
            .is_none_or(|written| looks_the_same(before, Some(written)))
    }

    /// For a file that [`Self::may_be`] the original: gives it a time that
    /// is clearly another one, so that the original, looked at again, shows
    /// whether it is this file. `false` when that didn't take, and nothing can
    /// be learnt from it. [`Self::give`] sets the right time afterwards.
    pub(super) async fn mark(&mut self, backend: &dyn Backend, before: &Seen) -> bool {
        let day = Duration::from_secs(86_400);
        let then = before.entry.modified.unwrap_or(UNIX_EPOCH);
        // A day earlier, or later where that would be before 1970, which a
        // server can't hold.
        let other = match then > UNIX_EPOCH + day {
            true => then - day,
            false => then + day,
        };
        if let Err(err) = backend.set_times(&self.at, None, Some(other)).await {
            eprintln!("skidbladnir: couldn't set the time of {}: {err}", self.at);
            return false;
        }
        self.written = backend.metadata(&self.at).await.ok();
        !self.may_be(before)
    }

    /// Gives the file its time, unless it was written to since.
    pub(super) async fn give(self, backend: &dyn Backend) {
        let Ok(now) = backend.metadata(&self.at).await else {
            return;
        };
        let untouched = self
            .written
            .is_some_and(|was| (was.size, was.modified) == (now.size, now.modified));
        if untouched {
            set_modified(backend, &self.at, self.modified).await;
        }
    }
}

/// Whether `new` could not be told from `was`: there is no identity to go by
/// (a server), and size and time are the same, to the second. Also when `new`
/// is not known.
pub(super) fn looks_the_same(was: &Seen, new: Option<&FileEntry>) -> bool {
    was.id.is_none()
        && new.is_none_or(|new| {
            was.entry.size == new.size
                && was.entry.modified.map(seconds) == new.modified.map(seconds)
        })
}

fn seconds(time: SystemTime) -> Option<Duration> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    Some(Duration::from_secs(since.as_secs()))
}
