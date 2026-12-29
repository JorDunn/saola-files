//! The permissions of what is copied or moved.
//!
//! **Closed first.** A new file is created readable by its owner only, and a
//! new folder too. It gets the mode it is meant to have when it is complete:
//! a file when its last byte is written, a folder when everything in it has
//! been dealt with. What a failure, a Cancel or a crash leaves behind is
//! therefore never open to anyone who could not read the original.
//!
//! **Which mode** ([`new_mode`]): a Copy cuts the original's by the umask, as
//! `cp` does; a Move keeps it. Set-user-ID and set-group-ID are never carried
//! over, because the new item need not have the same owner and group. A folder
//! is looked at again when it is filled, which only takes access away
//! ([`narrowed`]).
//!
//! **When it can't be set** ([`UnsetModes`]), the person is told. Where that
//! leaves the new item open to more people than the original was (a server
//! made it that way), a Move also keeps the original. A server
//! that says it set a mode is looked at too, since it may not have.

use std::collections::HashSet;

use crate::core::vfs::{Backend, Caps, Location, VfsError};

/// The mode a new item is to get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct NewMode {
    pub(super) set: u32,
    /// The mode of the original, to tell whether what is there instead is
    /// open to more people.
    pub(super) original: u32,
}

/// The mode for a new copy of something with the mode `source`. `None` when
/// that isn't known: the new item then stays closed.
pub(super) fn new_mode(source: Option<u32>, is_move: bool, umask: u32) -> Option<NewMode> {
    source.map(|original| NewMode {
        set: match is_move {
            // The sticky bit of a shared folder is kept too.
            true => original & 0o1777,
            false => original & 0o777 & !umask,
        },
        original,
    })
}

/// Whether the mode `now` lets group or others do something that the mode
/// `then` did not.
pub(super) fn is_more_open(now: u32, then: u32) -> bool {
    now & 0o077 & !then != 0
}

/// The mode `first`, seen when a folder was about to be listed, after a
/// second look showed `now`. Group and others keep only what both allow. The
/// sticky bit, which limits who may remove, stays if either had it. The rest
/// is the owner's latest word.
pub(super) fn narrowed(first: u32, now: u32) -> u32 {
    (now & (!0o077 | first)) | (first & 0o1000)
}

/// This process's umask. Read from the kernel's report, because the call that
/// returns it also changes it, under the feet of every other thread. Where it
/// can't be read, nothing is given to group and others.
///
/// `std::fs` here is not file access of the kind that goes through a
/// `Backend`: it reads the kernel's report on this process, never a person's
/// file.
pub(super) fn umask() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| parse_umask(&status))
        .unwrap_or(0o077)
}

/// The `Umask:` line of `/proc/<pid>/status`.
fn parse_umask(status: &str) -> Option<u32> {
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))?;
    u32::from_str_radix(value.trim(), 8).ok()
}

/// A mode that could not be set.
#[derive(Debug)]
pub(in crate::core::fs) struct Unset {
    pub(in crate::core::fs) err: VfsError,
    /// The mode the item has instead, where that can be told.
    kept: Option<u32>,
}

/// Gives the item at `at`, which this operation made, the mode `mode`. Never
/// through a link.
///
/// A disk without permissions (FAT, say) refuses, and that is no error: there
/// is nothing it could keep. It is told apart by showing an item as open to
/// others although it was made closed. Nor is a server that says it has no
/// way to set permissions, as long as the item is not open to more than `mode`
/// allows. Any other refusal is an error.
pub(in crate::core::fs) async fn set_mode(
    backend: &dyn Backend,
    at: &Location,
    mode: u32,
) -> Result<(), Unset> {
    if !backend.caps().contains(Caps::SET_PERMISSIONS) {
        return Ok(());
    }
    let is_disk = backend.caps().contains(Caps::LOCAL_PATH);
    let refused = match backend.set_permissions_nofollow(at, mode).await {
        // A server may say yes and not do it, so it is looked at, for one
        // more round trip per item. A disk without modes says yes too, and
        // there is nothing to keep there.
        Ok(()) if is_disk => return Ok(()),
        Ok(()) => None,
        Err(err) => Some(err),
    };
    let kept = match backend.metadata(at).await {
        Ok(entry) if !entry.is_symlink => entry.mode.map(|kept| kept & 0o7777),
        _ => None,
    };
    if kept == Some(mode) {
        return Ok(());
    }
    let is_open = kept.is_some_and(|kept| kept & 0o077 != 0);
    let is_wider = kept.is_some_and(|kept| is_more_open(kept, mode));
    let Some(err) = refused else {
        // Said to be done: only an item left more open tells otherwise.
        let err = VfsError::Unsupported {
            operation: "chmod".to_owned(),
        };
        return match is_wider {
            true => Err(Unset { err, kept }),
            false => Ok(()),
        };
    };
    let has_no_modes = matches!(err, VfsError::Unsupported { .. });
    if (is_disk && is_open) || (has_no_modes && !is_wider) {
        return Ok(());
    }
    Err(Unset { err, kept })
}

/// The items of one operation whose mode could not be set.
#[derive(Debug, Default)]
pub(super) struct UnsetModes {
    /// The original of each, and whether the new item is open to more people.
    items: Vec<(Location, bool)>,
    /// The originals of those that are.
    open: HashSet<Location>,
}

impl UnsetModes {
    /// [`set_mode`] for the copy of `source` at `dest`. `None` sets nothing.
    pub(super) async fn set(
        &mut self,
        backend: &dyn Backend,
        source: &Location,
        dest: &Location,
        mode: Option<NewMode>,
    ) {
        let Some(mode) = mode else {
            return;
        };
        if let Err(Unset { err, kept }) = set_mode(backend, dest, mode.set).await {
            eprintln!("skidbladnir: couldn't set the permissions of {dest}: {err}");
            let is_open = kept.is_some_and(|kept| is_more_open(kept, mode.original));
            if is_open {
                self.open.insert(source.clone());
            }
            self.items.push((source.clone(), is_open));
        }
    }

    /// Whether a Move has to keep `source`: its copy, or the copy of a folder
    /// it is in, is open to more people than the original was. All that is in
    /// such a folder stays, because the folder around it no longer protects
    /// the copies.
    pub(super) fn holds_back(&self, source: &Location) -> bool {
        if self.open.is_empty() {
            return false;
        }
        let mut next = Some(source.clone());
        while let Some(at) = next {
            if self.open.contains(&at) {
                return true;
            }
            next = at.parent();
        }
        false
    }

    /// How many there are, to [`Self::forget_since`] later.
    pub(super) fn count(&self) -> usize {
        self.items.len()
    }

    /// Forgets those after the first `count`: their copies are gone again.
    pub(super) fn forget_since(&mut self, count: usize) {
        for (source, is_open) in self.items.split_off(count.min(self.items.len())) {
            if is_open {
                self.open.remove(&source);
            }
        }
    }

    /// What tells of all of them: one error for those that are open to more
    /// people, and one for the rest, each naming its first item.
    pub(super) fn into_errors(self, is_move: bool) -> Vec<(Location, VfsError)> {
        let told = |wanted: bool| {
            let mut found = self.items.iter().filter(|(_, is_open)| *is_open == wanted);
            let first = found.next()?.0.clone();
            let count = 1 + found.count();
            let message = match (wanted, is_move) {
                (false, _) => crate::tr!("copy-mode-not-set", count = count),
                (true, false) => crate::tr!("copy-left-open", count = count),
                (true, true) => crate::tr!("move-left-open", count = count),
            };
            Some((first, VfsError::Other { message }))
        };
        [told(true), told(false)].into_iter().flatten().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(source: Option<u32>, is_move: bool, umask: u32) -> Option<u32> {
        new_mode(source, is_move, umask).map(|mode| mode.set)
    }

    #[test]
    fn a_copy_is_cut_by_the_umask_and_a_move_is_not() {
        assert_eq!(set(Some(0o777), false, 0o027), Some(0o750));
        assert_eq!(set(Some(0o777), true, 0o027), Some(0o777));
    }

    #[test]
    fn set_id_bits_are_never_kept_and_the_sticky_bit_only_by_a_move() {
        assert_eq!(set(Some(0o7755), false, 0), Some(0o755));
        assert_eq!(set(Some(0o7755), true, 0), Some(0o1755));
    }

    #[test]
    fn an_unknown_mode_stays_unknown() {
        assert_eq!(new_mode(None, false, 0o022), None);
        assert_eq!(new_mode(None, true, 0o022), None);
    }

    #[test]
    fn only_bits_for_group_and_others_make_a_mode_more_open() {
        assert!(is_more_open(0o755, 0o700));
        assert!(!is_more_open(0o700, 0o500));
        assert!(!is_more_open(0o640, 0o750));
    }

    #[test]
    fn a_second_look_only_takes_access_from_group_and_others() {
        assert_eq!(narrowed(0o700, 0o755), 0o700);
        assert_eq!(narrowed(0o755, 0o700), 0o700);
        assert_eq!(narrowed(0o750, 0o705), 0o700);
        assert_eq!(narrowed(0o1777, 0o755), 0o1755);
        assert_eq!(narrowed(0o755, 0o2555), 0o2555);
    }

    #[test]
    fn the_umask_is_read_from_the_status_report() {
        assert_eq!(parse_umask("Name:\tx\nUmask:\t0027\n"), Some(0o027));
        assert_eq!(parse_umask("Name:\tx\n"), None);
        assert_eq!(parse_umask("Umask:\tnine\n"), None);
    }
}
