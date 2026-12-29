//! The modification times of what is copied or moved.
//!
//! A new item gets the time its original had **before it was read**, so that
//! an original that changes meanwhile is seen to be newer than its copy. A
//! file gets it when its last byte is written, a folder that this operation
//! made when everything in it has been dealt with, since filling it changes
//! its time again. A folder that was there is left to the filesystem.
//!
//! Links are not given times, access times are not copied, and how exactly a
//! time is kept is up to where it goes (FAT: two seconds, SFTP: one).
//!
//! **A time that can't be set is only logged.** The item is complete, and a
//! Move goes on to remove the original.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::Seen;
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

/// Whether a file of `size` and time `modified`, written over `was`, could not
/// be told from it afterwards: there is no identity to go by (a server), and
/// both size and time are the same, to the second.
pub(super) fn looks_the_same(was: &Seen, size: u64, modified: Option<SystemTime>) -> bool {
    was.id.is_none()
        && was.entry.size == size
        && was.entry.modified.map(seconds) == modified.map(seconds)
}

fn seconds(time: SystemTime) -> Option<Duration> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    Some(Duration::from_secs(since.as_secs()))
}
