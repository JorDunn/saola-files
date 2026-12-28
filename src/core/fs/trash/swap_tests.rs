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

/// Trashes `tree` into a trash of its own, and empties it while `meddle` runs
/// just before the first removal from a folder named `in_folder` (any, if
/// that is empty). Returns what couldn't be removed.
fn empty_meddled(root: &Path, in_folder: &str, meddle: impl FnOnce()) -> Vec<Undeleted> {
    make(root, &["work/tree/a", "work/tree/sub/b", "work/tree/sub/c"]);
    let home = root.join("Trash");
    trash_into(&root.join("work/tree"), &home).unwrap();
    let listed = list_from(&home).unwrap();
    let mut meddle = Some(meddle);
    let undeleted = empty_watched(Some(&home), listed, &mut |removing| {
        let holder = removing.parent().unwrap_or(removing);
        if (in_folder.is_empty() || holder.ends_with(in_folder))
            && let Some(meddle) = meddle.take()
        {
            meddle();
        }
    });
    assert!(meddle.is_none(), "the other program never got its turn");
    undeleted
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
