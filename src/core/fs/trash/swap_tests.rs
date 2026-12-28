//! Another program swaps a folder for a link while the trash is being emptied
//! (issue #206). Everything is below a folder of the test's own.

use std::os::unix::fs::symlink;

use super::tests::{cleanup, tempdir};
use super::*;

fn make(root: &Path, names: &[&str]) {
    for name in names {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"contents").unwrap();
    }
}

const TREE: [&str; 3] = ["a", "sub/b", "sub/c"];

/// Trashes a folder `tree` holding `names` into a trash of its own, and lists
/// that trash.
fn trashed(root: &Path, names: &[&str]) -> (PathBuf, Vec<TrashedItem>) {
    for name in names {
        make(root, &[&format!("work/tree/{name}")]);
    }
    let home = root.join("Trash");
    trash_into(&root.join("work/tree"), &home).unwrap();
    let listed = list_from(&home).unwrap();
    (home, listed)
}

/// Trashes a tree and empties it while `meddle` runs just before the first
/// removal from a folder named `in_folder` (any, if that is empty). Returns
/// what couldn't be removed.
fn empty_meddled(root: &Path, in_folder: &str, meddle: impl FnOnce()) -> Vec<Undeleted> {
    let (home, listed) = trashed(root, &TREE);
    let mut meddle = Some(meddle);
    let undeleted = empty_watched(Some(&home), listed, &mut |step| {
        if let Step::Removing(path) = step
            && (in_folder.is_empty() || path.parent().is_some_and(|in_| in_.ends_with(in_folder)))
            && let Some(meddle) = meddle.take()
        {
            meddle();
        }
    });
    assert!(meddle.is_none(), "the other program never got its turn");
    undeleted
}

fn errors(undeleted: Vec<Undeleted>) -> Vec<VfsError> {
    undeleted.into_iter().map(|item| item.error).collect()
}

fn other(message: String) -> VfsError {
    VfsError::Other { message }
}

/// Puts a link to `to` where `folder` was, which moves to `aside`.
fn swap(folder: PathBuf, to: PathBuf, aside: PathBuf) -> impl FnOnce() {
    move || {
        fs::rename(&folder, aside).unwrap();
        symlink(to, folder).unwrap();
    }
}

#[test]
fn emptying_stays_in_the_trash_when_a_parent_is_swapped_for_a_link() {
    for swapped in ["Trash/files", "Trash"] {
        let root = tempdir();
        // The same names behind the link as in the trash.
        let inside = swapped.strip_prefix("Trash").unwrap();
        let tree = if inside.is_empty() {
            "files/tree"
        } else {
            "tree"
        };
        let behind = ["a", "sub/b", "sub/c"].map(|name| format!("outside/{tree}/{name}"));
        let behind = behind.each_ref().map(String::as_str);
        make(&root, &behind);

        let meddle = swap(root.join(swapped), root.join("outside"), root.join("aside"));
        let undeleted = empty_meddled(&root, "", meddle);

        for name in behind {
            assert!(root.join(name).exists(), "{swapped}: {name}");
        }
        assert_eq!(undeleted, []);
        assert!(!root.join("aside").join(tree).exists(), "{swapped}");
        cleanup(root);
    }
}

#[test]
fn emptying_removes_nothing_behind_a_link_swapped_in_inside_an_item() {
    let root = tempdir();
    make(&root, &["outside/a", "outside/b", "outside/c"]);

    let sub = root.join("Trash/files/tree/sub");
    let meddle = swap(sub, root.join("outside"), root.join("aside"));
    let undeleted = empty_meddled(&root, "sub", meddle);

    // The link that took the folder's place goes, as a link.
    assert_eq!(undeleted, []);
    for name in ["outside/a", "outside/b", "outside/c"] {
        assert!(root.join(name).exists(), "{name}");
    }
    cleanup(root);
}

#[test]
fn emptying_stops_when_the_folder_it_is_in_has_been_moved_away() {
    let root = tempdir();
    let (home, listed) = trashed(&root, &["a/b/c/x"]);
    make(&root, &["elsewhere/kept"]);
    let (from, to) = (home.join("files/tree/a/b"), root.join("elsewhere/b"));

    let undeleted = empty_watched(Some(&home), listed, &mut |step| {
        if let Step::Removing(path) = step
            && path.ends_with("x")
        {
            fs::rename(&from, &to).unwrap();
        }
    });

    assert_eq!(errors(undeleted), [other(tr!("error-folder-moved"))]);
    // Where the folder went, nothing else is touched, and it stays itself.
    assert!(root.join("elsewhere/b").is_dir());
    assert!(root.join("elsewhere/kept").exists());
    cleanup(root);
}

#[test]
fn emptying_removes_only_the_item_that_was_looked_at() {
    let root = tempdir();
    let (home, listed) = trashed(&root, &TREE);
    make(&root, &["other/kept"]);

    let undeleted = empty_watched(Some(&home), listed, &mut |step| {
        if let Step::Looked(path) = step {
            fs::rename(path, root.join("aside")).unwrap();
            fs::rename(root.join("other"), path).unwrap();
        }
    });

    assert_eq!(
        errors(undeleted),
        [other(tr!("trash-changed-since-listed"))]
    );
    assert!(home.join("files/tree/kept").exists());
    cleanup(root);
}

#[test]
fn a_record_is_removed_from_the_folder_that_was_checked() {
    let root = tempdir();
    let (home, listed) = trashed(&root, &TREE);
    make(&root, &["outside/tree.trashinfo"]);

    let undeleted = empty_watched(Some(&home), listed, &mut |step| {
        if let Step::Record(record) = step
            && record.ends_with("tree.trashinfo")
        {
            swap(home.join("info"), root.join("outside"), root.join("aside"))();
        }
    });

    assert_eq!(undeleted, []);
    assert!(root.join("outside/tree.trashinfo").exists());
    assert!(!root.join("aside/tree.trashinfo").exists());
    cleanup(root);
}

#[test]
fn emptying_takes_nothing_from_a_folder_it_could_not_read_completely() {
    let root = tempdir();
    let (home, listed) = trashed(&root, &TREE);
    let failure = other("the disk gave up half way".to_owned());

    let undeleted = empty_watched(Some(&home), listed, &mut |step| {
        if let Step::Listed(path, unread) = step
            && path.ends_with("sub")
        {
            *unread = Some(failure.clone());
        }
    });

    assert_eq!(errors(undeleted), [failure]);
    for name in ["sub/b", "sub/c"] {
        assert!(home.join("files/tree").join(name).exists(), "{name}");
    }
    cleanup(root);
}

#[test]
fn emptying_holds_few_folders_open_however_deep_the_item() {
    let root = tempdir();
    let deep = format!("{}file", "d/".repeat(60));
    let (home, listed) = trashed(&root, &[&deep, "d/beside"]);
    let real = fs::canonicalize(&root).unwrap();
    let mut most = 0;

    let undeleted = empty_watched(Some(&home), listed, &mut |step| {
        if let Step::Removing(_) = step {
            // Only this test has anything open below its folder.
            let held = fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(|fd| fs::read_link(fd.ok()?.path()).ok())
                .filter(|target| target.starts_with(&real))
                .count();
            most = most.max(held);
        }
    });

    assert_eq!(undeleted, []);
    assert!((1..=3).contains(&most), "{most}");
    cleanup(root);
}
