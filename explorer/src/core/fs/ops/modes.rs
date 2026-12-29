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
//! over, because the new item need not have the same owner and group.

use crate::core::vfs::{Backend, Caps, Location, VfsError};

/// The mode for a new copy of something with the mode `source`. `None` when
/// that isn't known: the new item then stays closed.
pub(super) fn new_mode(source: Option<u32>, is_move: bool, umask: u32) -> Option<u32> {
    source.map(|mode| match is_move {
        // The sticky bit of a shared folder is kept too.
        true => mode & 0o1777,
        false => mode & 0o777 & !umask,
    })
}

/// This process's umask. Read from the kernel's report, because the call that
/// returns it also changes it, under the feet of every other thread. Where it
/// can't be read, nothing is given to group and others.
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

/// Gives the item at `at`, which this operation made, the mode `mode`. Never
/// through a link.
///
/// A disk without permissions (FAT, say) refuses, and that is no error: there
/// is nothing it could keep. It is told apart by showing an item as open to
/// others although it was made closed. Nor is a server that says it has no
/// way to set permissions. One that refuses is an error.
pub(in crate::core::fs) async fn set_mode(
    backend: &dyn Backend,
    at: &Location,
    mode: u32,
) -> Result<(), VfsError> {
    if !backend.caps().contains(Caps::SET_PERMISSIONS) {
        return Ok(());
    }
    let err = match backend.set_permissions_nofollow(at, mode).await {
        // A place that can't set modes at all has none to keep.
        Ok(()) | Err(VfsError::Unsupported { .. }) => return Ok(()),
        Err(err) => err,
    };
    let kept = match backend.metadata(at).await {
        Ok(entry) if !entry.is_symlink => entry.mode,
        _ => None,
    };
    let is_disk = backend.caps().contains(Caps::LOCAL_PATH);
    match kept {
        Some(kept) if kept & 0o7777 == mode => Ok(()),
        Some(kept) if is_disk && kept & 0o077 != 0 => Ok(()),
        _ => Err(err),
    }
}

/// The items of one operation whose mode could not be set.
#[derive(Debug, Default)]
pub(super) struct UnsetModes {
    first: Option<Location>,
    count: usize,
}

impl UnsetModes {
    /// [`set_mode`] for the copy of `source` at `dest`. `None` sets nothing.
    pub(super) async fn set(
        &mut self,
        backend: &dyn Backend,
        source: &Location,
        dest: &Location,
        mode: Option<u32>,
    ) {
        let Some(mode) = mode else {
            return;
        };
        if let Err(err) = set_mode(backend, dest, mode).await {
            eprintln!("skidbladnir: couldn't set the permissions of {dest}: {err}");
            self.count += 1;
            self.first.get_or_insert_with(|| source.clone());
        }
    }

    /// The one error that tells of all of them.
    pub(super) fn into_error(self) -> Option<(Location, VfsError)> {
        let message = crate::tr!("copy-mode-not-set", count = self.count);
        self.first.map(|at| (at, VfsError::Other { message }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_is_cut_by_the_umask_and_a_move_is_not() {
        assert_eq!(new_mode(Some(0o777), false, 0o027), Some(0o750));
        assert_eq!(new_mode(Some(0o777), true, 0o027), Some(0o777));
    }

    #[test]
    fn set_id_bits_are_never_kept_and_the_sticky_bit_only_by_a_move() {
        assert_eq!(new_mode(Some(0o7755), false, 0), Some(0o755));
        assert_eq!(new_mode(Some(0o7755), true, 0), Some(0o1755));
    }

    #[test]
    fn an_unknown_mode_stays_unknown() {
        assert_eq!(new_mode(None, false, 0o022), None);
        assert_eq!(new_mode(None, true, 0o022), None);
    }

    #[test]
    fn the_umask_is_read_from_the_status_report() {
        assert_eq!(parse_umask("Name:\tx\nUmask:\t0027\n"), Some(0o027));
        assert_eq!(parse_umask("Name:\tx\n"), None);
        assert_eq!(parse_umask("Umask:\tnine\n"), None);
    }
}
