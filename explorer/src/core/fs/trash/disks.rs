//! The trash folders of other disks: what an item deleted from a USB stick
//! or a second drive ends up in, because moving it to the home trash would
//! mean copying it.
//!
//! A disk's top folder can hold two of them for one person: `.Trash/$uid`
//! and `.Trash-$uid` (see [`super::resolve_topdir_trash`]). Both are listed.
//!
//! A disk may have been written by anybody, so nothing on it is trusted to
//! point away from it: a trash folder, `files` or `info` that is a link, or
//! that belongs to someone else ([`super::Account`]), is not used, and a
//! record that names a path outside the disk counts as no record. Whatever is
//! left out is said in [`DiskTrash::problems`].
//!
//! Nothing here looks for disks; the caller says which top folders to read.
//! Any of these calls can hang for as long as the disk doesn't answer.

use std::fs;
use std::io;
use std::path::Path;

use super::{
    Account, FILES, INFO, SHARED, TrashedItem, WatchedFolder, folders_to_watch, is_absent,
    is_valid_shared_trash, list_folder, own_name, path_err,
};
use crate::core::vfs::VfsError;

/// What this person has in the trash of one disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiskTrash {
    pub items: Vec<TrashedItem>,
    /// Why a trash folder that is there is not shown, one for each.
    pub problems: Vec<VfsError>,
    /// Another trash folder of the disk is shown.
    pub partly: bool,
    /// The folders of what is shown, to watch for changes.
    pub watch: Vec<WatchedFolder>,
}

/// Reads the trash of the disk mounted at `topdir`; empty when there is none.
/// Leaves nothing behind on the disk.
pub fn list_disk(topdir: &Path) -> Result<DiskTrash, VfsError> {
    Ok(list_disk_for(topdir, &Account::current()?))
}

/// [`list_disk`] for `account`, so a test can be somebody else.
fn list_disk_for(topdir: &Path, account: &Account) -> DiskTrash {
    // A top folder this person can't enter holds nothing of theirs. It is also
    // what the folder of a mount point looks like before the disk is over it
    // and after it has gone, when a word about permissions would be wrong.
    let own = topdir.join(own_name(account.uid));
    if let Err(err) = fs::symlink_metadata(&own)
        && err.kind() == io::ErrorKind::PermissionDenied
    {
        return DiskTrash::default();
    }

    let mut candidates = Vec::new();
    let shared = topdir.join(SHARED);
    if is_valid_shared_trash(&shared) {
        candidates.push(shared.join(account.uid.to_string()));
    }
    candidates.push(own);

    let mut found = DiskTrash::default();
    for trash in candidates {
        // One that can't be read doesn't hide the other.
        match list_trash(&trash, topdir, account) {
            Ok(None) => {}
            Ok(Some(items)) => {
                found.items.extend(items);
                found.partly = true;
                found.watch.extend(folders_to_watch(&trash));
            }
            Err(err) => {
                eprintln!("skidbladnir: {} is not shown: {err}", trash.display());
                found.problems.push(err);
            }
        }
    }
    found
}

/// What the trash folder `trash` holds; `None` when it doesn't exist.
fn list_trash(
    trash: &Path,
    topdir: &Path,
    account: &Account,
) -> Result<Option<Vec<TrashedItem>>, VfsError> {
    match fs::symlink_metadata(trash) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(path_err(trash, err)),
    }
    let owner = account.accept(trash)?;
    for half in [trash.join(FILES), trash.join(INFO)] {
        // Not there yet: nothing to distrust.
        if !is_absent(&half) {
            account.check_half(&half, owner)?;
        }
    }
    list_folder(trash, Some(topdir)).map(Some)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{set_age, somebody_else, tempdir};
    use super::super::{
        STALE_RECORD_AGE, TrashTarget, current_uid, empty, owner_of_a_new_file, restore, trash_to,
    };
    use super::*;
    use jiff::tz::TimeZone;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::time::Duration;

    /// Trashes a new file `name` on the "disk" `topdir` (a temp folder) into
    /// its trash folder `dir`.
    fn throw_away(topdir: &Path, dir: &str, name: &str) -> PathBuf {
        let path = topdir.join(name);
        fs::write(&path, name).unwrap();
        let folder = topdir.join(dir);
        let target = TrashTarget {
            files_dir: folder.join(FILES),
            info_dir: folder.join(INFO),
            topdir: Some(topdir.to_path_buf()),
        };
        fs::create_dir_all(&target.files_dir).unwrap();
        fs::create_dir_all(&target.info_dir).unwrap();
        trash_to(&path, target, &TimeZone::UTC).unwrap();
        path
    }

    fn own_folder() -> String {
        format!(".Trash-{}", current_uid().unwrap())
    }

    /// What `list_disk` finds when nothing is wrong.
    fn shown(disk: &Path) -> Vec<TrashedItem> {
        let found = list_disk(disk).unwrap();
        assert_eq!(found.problems, Vec::new());
        found.items
    }

    /// What it says about the folders it doesn't show.
    fn problems(found: &DiskTrash) -> Vec<String> {
        found.problems.iter().map(VfsError::to_string).collect()
    }

    fn originals(items: &[TrashedItem]) -> Vec<PathBuf> {
        let mut paths: Vec<_> = items.iter().map(|i| i.original_path.clone()).collect();
        paths.sort();
        paths
    }

    #[test]
    fn an_item_on_another_disk_is_listed_and_restored() {
        let disk = tempdir();
        let path = throw_away(&disk, &own_folder(), "a");
        let items = shown(&disk);
        assert_eq!(items[0].original_path, path);
        assert_eq!(items.len(), 1);
        assert_eq!(restore(&items[0].id).as_ref(), Ok(&path));
        assert_eq!(fs::read(&path).unwrap(), b"a");
        assert!(shown(&disk).is_empty());
    }

    #[test]
    fn listing_a_disk_without_a_trash_creates_nothing() {
        let disk = tempdir();
        assert_eq!(list_disk(&disk), Ok(DiskTrash::default()));
        assert_eq!(fs::read_dir(&*disk).unwrap().count(), 0);
        // Unplugged: its top folder is gone.
        assert_eq!(list_disk(&disk.join("gone")), Ok(DiskTrash::default()));
    }

    #[test]
    fn the_shared_folder_counts_only_when_it_is_real_and_sticky() {
        let disk = tempdir();
        let uid = current_uid().unwrap();
        let shared = throw_away(&disk, &format!(".Trash/{uid}"), "shared");
        let own = throw_away(&disk, &own_folder(), "own");
        let sticky = |bits| {
            fs::set_permissions(disk.join(".Trash"), fs::Permissions::from_mode(bits)).unwrap();
        };
        sticky(0o755);
        assert_eq!(originals(&shown(&disk)), std::slice::from_ref(&own));
        sticky(0o1777);
        assert_eq!(originals(&shown(&disk)), [own.clone(), shared]);

        fs::rename(disk.join(".Trash"), disk.join("real")).unwrap();
        symlink("real", disk.join(".Trash")).unwrap();
        assert_eq!(originals(&shown(&disk)), [own]);
    }

    #[test]
    fn a_folder_that_is_a_link_or_somebody_elses_is_not_used() {
        let (disk, elsewhere) = (tempdir(), tempdir());
        fs::write(elsewhere.join("precious"), b"x").unwrap();
        let own = own_folder();
        // The trash itself, then each of its halves, points somewhere else.
        let trash = disk.join(&own);
        for link in [trash.clone(), trash.join(FILES), trash.join(INFO)] {
            throw_away(&disk, &own, "a");
            fs::remove_dir_all(&link).unwrap();
            symlink(&*elsewhere, &link).unwrap();
            let found = list_disk(&disk).unwrap();
            assert_eq!(found.items, Vec::new(), "{}", link.display());
            let why = format!("{} exists and isn't a directory", link.display());
            assert_eq!(problems(&found), [why], "and that is said");
            assert!(!found.partly);
            if fs::remove_file(disk.join(&own)).is_err() {
                fs::remove_dir_all(disk.join(&own)).unwrap();
            }
        }
        // Somebody else's.
        let account = somebody_else();
        let theirs = disk.join(own_name(account.uid));
        throw_away(&disk, &own_name(account.uid), "theirs");
        let found = list_disk_for(&disk, &account);
        assert_eq!(found.items, Vec::new());
        let why = format!("{} belongs to another user", theirs.display());
        assert_eq!(problems(&found), [why]);
        assert!(elsewhere.join("precious").exists());
    }

    #[test]
    fn a_disk_that_gives_every_file_one_owner_is_listed() {
        let disk = tempdir();
        // What this account makes belongs to somebody else for `account`.
        let account = Account {
            uid: current_uid().unwrap() + 1,
            owner_of_new: owner_of_a_new_file,
        };
        let path = throw_away(&disk, &own_name(account.uid), "a");
        let found = list_disk_for(&disk, &account);
        assert_eq!(originals(&found.items), [path]);
        assert_eq!(found.problems, Vec::new());
        let trash = disk.join(own_name(account.uid));
        assert_eq!(fs::read_dir(trash).unwrap().count(), 2, "nothing is left");
    }

    /// What the folder of a mount point is while a disk is being mounted
    /// there or after it has gone: closed to the person, and empty.
    #[test]
    fn a_top_folder_that_cannot_be_entered_says_nothing() {
        let disk = tempdir();
        let mode = |bits| fs::set_permissions(&*disk, fs::Permissions::from_mode(bits)).unwrap();
        mode(0o000);
        let found = list_disk(&disk);
        mode(0o755);
        assert_eq!(found, Ok(DiskTrash::default()));
    }

    #[test]
    fn a_trash_folder_that_cannot_be_read_is_named_and_does_not_hide_the_other() {
        let uid = current_uid().unwrap();
        let shared = format!(".Trash/{uid}");
        // Which folder gets which mode bits, and which one is then named.
        for (closed, bits, named) in [
            (".Trash", 0o1000, shared.clone()),
            (&shared, 0o000, shared.clone()),
            (&own_folder(), 0o000, own_folder()),
        ] {
            let disk = tempdir();
            let in_shared = throw_away(&disk, &shared, "shared");
            let in_own = throw_away(&disk, &own_folder(), "own");
            let mode = |folder: &str, bits| {
                fs::set_permissions(disk.join(folder), fs::Permissions::from_mode(bits)).unwrap();
            };
            mode(".Trash", 0o1777);
            mode(closed, bits);
            if fs::read_dir(disk.join(&named)).is_ok() {
                // running as root, which ignores mode bits
                return;
            }
            let found = list_disk(&disk).unwrap();
            mode(closed, 0o1777);
            let other = if named == shared { in_own } else { in_shared };
            assert_eq!(originals(&found.items), [other], "{closed}");
            assert!(found.partly, "{closed}");
            let problems = problems(&found);
            assert_eq!(problems.len(), 1, "{closed}");
            assert!(
                problems[0].contains(&disk.join(&named).display().to_string()),
                "{problems:?}"
            );
        }
    }

    #[test]
    fn a_link_put_in_after_the_listing_is_not_followed() {
        for half in [FILES, INFO] {
            let (disk, elsewhere) = (tempdir(), tempdir());
            let path = throw_away(&disk, &own_folder(), "a");
            let items = shown(&disk);
            // The very same files, but by way of a link.
            let folder = disk.join(own_folder()).join(half);
            let away = elsewhere.join(half);
            fs::rename(&folder, &away).unwrap();
            symlink(&away, &folder).unwrap();
            for name in ["precious.txt", "precious.trashinfo"] {
                fs::write(away.join(name), b"x").unwrap();
                set_age(&away.join(name), 2 * STALE_RECORD_AGE);
            }
            assert!(restore(&items[0].id).is_err(), "{half}");
            assert!(!path.exists(), "{half}");
            assert_eq!(empty(None, items).len(), 1, "{half}: and that is said");
            assert_eq!(fs::read_dir(&away).unwrap().count(), 3, "{half}");
        }
    }

    #[test]
    fn a_record_that_points_off_the_disk_is_no_record() {
        for place in ["/etc/passwd", "../outside", "a/../../outside", ""] {
            let disk = tempdir();
            throw_away(&disk, &own_folder(), "a");
            let record = disk.join(own_folder()).join("info/a.trashinfo");
            fs::write(&record, format!("[Trash Info]\nPath={place}\n")).unwrap();
            let items = shown(&disk);
            // Shown under its name in the trash, but it can't go anywhere.
            assert_eq!(originals(&items), [PathBuf::from("a")], "{place}");
            assert!(restore(&items[0].id).is_err(), "{place}");
            assert!(items[0].id.files_path().exists(), "{place}");
        }
    }

    #[test]
    fn a_disk_unplugged_while_it_is_listed_loses_nothing() {
        let (parent, home) = (tempdir(), tempdir());
        let disk = parent.join("disk");
        fs::create_dir(&disk).unwrap();
        throw_away(&disk, &own_folder(), "a");
        let items = shown(&disk);
        fs::rename(&disk, parent.join("unplugged")).unwrap();

        let words = |undeleted: Vec<super::super::Undeleted>| {
            let words = undeleted.iter().map(|item| item.error.to_string());
            words.collect::<Vec<_>>()
        };
        assert!(restore(&items[0].id).is_err());
        assert_eq!(
            words(empty(Some(&home.join("Trash")), items.clone())),
            ["the disk with its trash is not connected"]
        );
        // Another disk is at the same place now, with an "a" of its own.
        fs::create_dir(&disk).unwrap();
        let path = throw_away(&disk, &own_folder(), "a");
        set_age(shown(&disk)[0].id.files_path(), Duration::from_secs(60));
        assert!(restore(&items[0].id).is_err());
        assert!(!path.exists());
        assert_eq!(
            words(empty(Some(&home.join("Trash")), items)),
            ["it may have changed since it was listed, so it was left in the trash"]
        );

        for disk in [disk, parent.join("unplugged")] {
            assert_eq!(shown(&disk).len(), 1, "{}", disk.display());
        }
    }

    #[test]
    fn a_disk_mounted_twice_shows_the_same_items() {
        let parent = tempdir();
        let disk = parent.join("disk");
        fs::create_dir(&disk).unwrap();
        throw_away(&disk, &own_folder(), "a");
        // A link to the top folder plays the second mount point.
        let again = parent.join("again");
        symlink(&disk, &again).unwrap();

        let (one, two) = (shown(&disk), shown(&again));
        assert_ne!(one[0].id, two[0].id);
        assert_eq!(one[0].id.slot(), two[0].id.slot());
    }

    #[test]
    fn a_disk_that_cannot_be_written_is_listed_and_keeps_everything() {
        let (disk, home) = (tempdir(), tempdir());
        let path = throw_away(&disk, &own_folder(), "a");
        let folder = disk.join(own_folder());
        let mode = |bits| {
            for dir in [folder.join(FILES), folder.join(INFO)] {
                fs::set_permissions(dir, fs::Permissions::from_mode(bits)).unwrap();
            }
        };
        mode(0o555);
        if fs::write(folder.join(FILES).join("probe"), b"").is_ok() {
            // running as root, which ignores mode bits
            return;
        }
        let items = shown(&disk);
        let restored = restore(&items[0].id);
        let undeleted = empty(Some(&home.join("Trash")), items);
        mode(0o755);
        assert!(restored.is_err());
        assert_eq!(undeleted.len(), 1);
        assert_eq!(undeleted[0].name, "a");
        assert_eq!(originals(&shown(&disk)), [path]);
    }
}
