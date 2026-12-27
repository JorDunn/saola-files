//! The trash folders of other disks: what an item deleted from a USB stick
//! or a second drive ends up in, because moving it to the home trash would
//! mean copying it.
//!
//! A disk's top folder can hold two of them for one person: `.Trash/$uid`
//! and `.Trash-$uid` (see [`super::resolve_topdir_trash`]). Both are listed.
//!
//! A disk may have been written by anybody, so nothing on it is trusted to
//! point away from it: a trash folder, `files` or `info` that is a link, or
//! that belongs to someone else, is not used, and a record that names a path
//! outside the disk counts as no record.
//!
//! Nothing here looks for disks; the caller says which top folders to read.
//! Any of these calls can hang for as long as the disk doesn't answer.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::{
    FILES, INFO, SHARED, TrashedItem, current_uid, dev_of, is_valid_shared_trash, list_folder,
    own_name, path_err,
};
use crate::core::vfs::VfsError;

/// What this person has in the trash of the disk mounted at `topdir`; empty
/// when it has none. Creates nothing.
pub fn list_disk(topdir: &Path) -> Result<Vec<TrashedItem>, VfsError> {
    list_disk_for(topdir, current_uid()?)
}

/// [`list_disk`] for the user `uid`, so a test can be somebody else.
fn list_disk_for(topdir: &Path, uid: u32) -> Result<Vec<TrashedItem>, VfsError> {
    let mut items = Vec::new();
    let mut failed = None;
    for folder in existing_folders(topdir, uid)? {
        match list_folder(&folder, Some(topdir)) {
            Ok(found) => items.extend(found),
            Err(err) => {
                eprintln!("skidbladnir: couldn't read {}: {err}", folder.display());
                failed = Some(err);
            }
        }
    }
    match failed {
        // The readable half is worth more than the reason the other isn't.
        Some(err) if items.is_empty() => Err(err),
        _ => Ok(items),
    }
}

/// The trash folders `uid` already has on the disk at `topdir`.
fn existing_folders(topdir: &Path, uid: u32) -> Result<Vec<PathBuf>, VfsError> {
    let mut candidates = Vec::new();
    let shared = topdir.join(SHARED);
    if is_valid_shared_trash(&shared) {
        candidates.push(shared.join(uid.to_string()));
    }
    candidates.push(topdir.join(own_name(uid)));

    let mut folders = Vec::new();
    for dir in candidates {
        let is_ours = |path: &Path| match fs::symlink_metadata(path) {
            Ok(meta) => Ok(meta.is_dir() && meta.uid() == uid),
            // Not there yet: nothing to distrust.
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(err) => Err(path_err(path, err)),
        };
        if dev_of(&dir).is_err_and(|err| err.kind() == io::ErrorKind::NotFound) {
            continue;
        }
        if is_ours(&dir)? && is_ours(&dir.join(FILES))? && is_ours(&dir.join(INFO))? {
            folders.push(dir);
        } else {
            eprintln!(
                "skidbladnir: {} is a link or belongs to someone else, so it is not used",
                dir.display()
            );
        }
    }
    Ok(folders)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{cleanup, tempdir};
    use super::super::{TrashTarget, empty, restore, trash_to};
    use super::*;
    use jiff::tz::TimeZone;
    use std::os::unix::fs::{PermissionsExt, symlink};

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

    fn originals(items: &[TrashedItem]) -> Vec<PathBuf> {
        let mut paths: Vec<_> = items.iter().map(|i| i.original_path.clone()).collect();
        paths.sort();
        paths
    }

    #[test]
    fn an_item_on_another_disk_is_listed_and_restored() {
        let disk = tempdir();
        let path = throw_away(&disk, &own_folder(), "a");
        let items = list_disk(&disk).unwrap();
        assert_eq!(items[0].original_path, path);
        assert_eq!(items.len(), 1);
        assert_eq!(restore(&items[0].id).as_ref(), Ok(&path));
        assert_eq!(fs::read(&path).unwrap(), b"a");
        assert!(list_disk(&disk).unwrap().is_empty());
        cleanup(disk);
    }

    #[test]
    fn listing_a_disk_without_a_trash_creates_nothing() {
        let disk = tempdir();
        assert_eq!(list_disk(&disk), Ok(Vec::new()));
        assert_eq!(fs::read_dir(&disk).unwrap().count(), 0);
        // Unplugged: its top folder is gone.
        assert_eq!(list_disk(&disk.join("gone")), Ok(Vec::new()));
        cleanup(disk);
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
        assert_eq!(
            originals(&list_disk(&disk).unwrap()),
            std::slice::from_ref(&own)
        );
        sticky(0o1777);
        assert_eq!(originals(&list_disk(&disk).unwrap()), [own.clone(), shared]);

        fs::rename(disk.join(".Trash"), disk.join("real")).unwrap();
        symlink("real", disk.join(".Trash")).unwrap();
        assert_eq!(originals(&list_disk(&disk).unwrap()), [own]);
        cleanup(disk);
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
            symlink(&elsewhere, &link).unwrap();
            assert_eq!(list_disk(&disk), Ok(Vec::new()), "{}", link.display());
            if fs::remove_file(disk.join(&own)).is_err() {
                fs::remove_dir_all(disk.join(&own)).unwrap();
            }
        }
        // Somebody else's: this account asks as another one.
        let other = current_uid().unwrap() + 1;
        throw_away(&disk, &format!(".Trash-{other}"), "theirs");
        assert_eq!(list_disk_for(&disk, other), Ok(Vec::new()));
        assert!(elsewhere.join("precious").exists());
        cleanup(disk);
        cleanup(elsewhere);
    }

    #[test]
    fn a_record_that_points_off_the_disk_is_no_record() {
        for place in ["/etc/passwd", "../outside", "a/../../outside", ""] {
            let disk = tempdir();
            throw_away(&disk, &own_folder(), "a");
            let record = disk.join(own_folder()).join("info/a.trashinfo");
            fs::write(&record, format!("[Trash Info]\nPath={place}\n")).unwrap();
            let items = list_disk(&disk).unwrap();
            // Shown under its name in the trash, but it can't go anywhere.
            assert_eq!(originals(&items), [PathBuf::from("a")], "{place}");
            assert!(restore(&items[0].id).is_err(), "{place}");
            assert!(items[0].id.files_path().exists(), "{place}");
            cleanup(disk);
        }
    }

    #[test]
    fn a_disk_unplugged_while_it_is_listed_loses_nothing() {
        let (parent, home) = (tempdir(), tempdir());
        let disk = parent.join("disk");
        fs::create_dir(&disk).unwrap();
        throw_away(&disk, &own_folder(), "a");
        let items = list_disk(&disk).unwrap();
        fs::rename(&disk, parent.join("unplugged")).unwrap();

        assert!(restore(&items[0].id).is_err());
        assert_eq!(empty(Some(&home.join("Trash")), items.clone()), Vec::new());
        // Another disk is at the same place now, with an "a" of its own.
        fs::create_dir(&disk).unwrap();
        throw_away(&disk, &own_folder(), "a");
        assert!(restore(&items[0].id).is_err());
        assert_eq!(empty(Some(&home.join("Trash")), items), Vec::new());

        for disk in [disk, parent.join("unplugged")] {
            assert_eq!(list_disk(&disk).unwrap().len(), 1, "{}", disk.display());
        }
        cleanup(parent);
        cleanup(home);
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

        let (one, two) = (list_disk(&disk).unwrap(), list_disk(&again).unwrap());
        assert_ne!(one[0].id, two[0].id);
        assert_eq!(one[0].id.slot(), two[0].id.slot());
        cleanup(parent);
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
            cleanup(disk); // running as root, which ignores mode bits
            cleanup(home);
            return;
        }
        let items = list_disk(&disk).unwrap();
        let restored = restore(&items[0].id);
        let undeleted = empty(Some(&home.join("Trash")), items);
        mode(0o755);
        assert!(restored.is_err());
        assert_eq!(undeleted.len(), 1);
        assert_eq!(undeleted[0].name, "a");
        assert_eq!(originals(&list_disk(&disk).unwrap()), [path]);
        cleanup(disk);
        cleanup(home);
    }
}
