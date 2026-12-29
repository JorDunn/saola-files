//! What stays private when a mode changes during a Move or Copy.

use std::path::Path;
use std::sync::Arc;

use super::mode_tests::{Dest, Scratch, chmod, mode, paste_on, said, two_disks};
use super::*;
use crate::core::fs::undo::{UndoEntry, UndoStack, apply_step, identify};

/// A folder `d` (755) with `a/f` and `b/zz`, walked in that order, and a
/// folder to put it in.
fn tree() -> (Scratch, Scratch) {
    let (src, dst) = (Scratch::new(), Scratch::new());
    for folder in ["d", "d/a", "d/b"] {
        src.dir(folder, 0o755);
    }
    src.file("d/a/f", 0o644);
    src.file("d/b/zz", 0o644);
    (src, dst)
}

/// A disk where `changes` happen once `d/a` has been copied.
fn while_zz_is_written(changes: Vec<(std::path::PathBuf, u32)>) -> Dest {
    Dest {
        meanwhile: changes,
        meanwhile_at: Some("zz"),
        ..Dest::default()
    }
}

async fn move_d(disk: Dest, src: &Scratch, dst: &Scratch) -> Vec<(Location, VfsError)> {
    paste_on(disk, OpKind::Move, &[&src.at("d")], &dst.0)
        .await
        .0
}

/// The one notice, about `at`.
fn only<'a>(errors: &'a [(Location, VfsError)], at: &Path) -> &'a VfsError {
    let [(about, error)] = errors else {
        panic!("one notice: {errors:?}");
    };
    assert_eq!(about, &Location::local(at), "{error}");
    error
}

#[tokio::test]
async fn a_folder_made_private_after_its_files_were_copied_keeps_them() {
    let (src, dst) = tree();
    let disk = while_zz_is_written(vec![(src.at("d/a"), 0o700)]);

    let errors = move_d(disk, &src, &dst).await;

    assert!(src.at("d/a/f").exists(), "{errors:?}");
    let said = only(&errors, &src.at("d/a")).to_string();
    assert!(said.contains("more private"), "{said}");
    assert!(!said.contains("others"), "{said}");
    assert_eq!(mode(&dst.at("d/a")), 0o700, "the copy is closed too");
    assert!(!src.at("d/b").exists(), "the rest has moved");
}

#[tokio::test]
async fn a_file_inside_made_private_with_its_folder_is_not_told_twice() {
    let (src, dst) = tree();
    let disk = while_zz_is_written(vec![(src.at("d/a/f"), 0o600), (src.at("d/a"), 0o700)]);

    let errors = move_d(disk, &src, &dst).await;

    assert!(src.at("d/a/f").exists(), "{errors:?}");
    only(&errors, &src.at("d/a"));
    assert_eq!(mode(&dst.at("d/a")), 0o700);
}

#[tokio::test]
async fn a_file_made_private_after_it_was_copied_closes_its_copy() {
    let (src, dst) = tree();
    let disk = while_zz_is_written(vec![(src.at("d/a/f"), 0o600)]);

    let errors = move_d(disk, &src, &dst).await;

    assert!(src.at("d/a/f").exists(), "{errors:?}");
    let said = only(&errors, &src.at("d/a/f")).to_string();
    assert!(said.contains("more private"), "{said}");
    assert_eq!(mode(&dst.at("d/a/f")), 0o600);
}

#[tokio::test]
async fn a_picked_file_made_private_closes_its_copy() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    let file = src.file("f", 0o644);
    let disk = Dest {
        meanwhile: vec![(file.clone(), 0o600)],
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&file], &dst.0).await;

    only(&errors, &file);
    assert!(file.exists());
    assert_eq!(mode(&dst.at("f")), 0o600);
}

#[tokio::test]
async fn a_picked_folder_made_private_while_originals_are_removed_stays() {
    let (src, dst) = tree();
    let disk = Dest {
        removing: Some(("f", src.at("d"), 0o700)),
        ..Dest::default()
    };

    let errors = move_d(disk, &src, &dst).await;

    assert!(src.at("d").is_dir(), "{errors:?}");
    only(&errors, &src.at("d"));
    assert_eq!(mode(&dst.at("d")), 0o700);
}

#[tokio::test]
async fn a_folder_made_private_between_the_removals_keeps_what_is_left() {
    let (src, dst) = tree();
    src.file("d/later", 0o644);
    let disk = Dest {
        removing: Some(("f", src.at("d"), 0o700)),
        ..Dest::default()
    };

    let errors = move_d(disk, &src, &dst).await;

    assert!(src.at("d/later").exists(), "{errors:?}");
    only(&errors, &src.at("d"));
    assert_eq!(mode(&dst.at("d")), 0o700);
}

#[tokio::test]
async fn a_parent_made_private_before_its_folder_is_done_closes_the_copy() {
    let (src, dst) = tree();
    let disk = while_zz_is_written(vec![(src.at("d"), 0o700)]);

    let errors = move_d(disk, &src, &dst).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("d")), 0o700);
    assert!(!src.at("d").exists(), "the copy is as private as it was");
}

#[tokio::test]
async fn a_private_folder_replaced_by_an_open_one_arrives_private() {
    for kind in [OpKind::Copy, OpKind::Move] {
        let (src, dst) = (Scratch::new(), Scratch::new());
        let folder = src.dir("d", 0o700);
        src.file("d/f", 0o644);
        let disk = Dest {
            replaces: Some((folder.clone(), 0o755)),
            ..Dest::default()
        };

        let (errors, _) = paste_on(disk, kind, &[&folder], &dst.0).await;

        assert_eq!(mode(&dst.at("d")) & 0o077, 0, "{kind:?}: {errors:?}");
    }
}

#[tokio::test]
async fn a_folder_made_more_open_meanwhile_arrives_as_it_was_first_seen() {
    let (src, dst) = tree();
    chmod(&src.at("d/a"), 0o700);
    let disk = while_zz_is_written(vec![(src.at("d/a"), 0o755), (src.at("d"), 0o1777)]);

    let errors = move_d(disk, &src, &dst).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("d/a")), 0o700);
    // Only the bit that limits who may remove is taken from the second look.
    assert_eq!(mode(&dst.at("d")), 0o1755);
    assert!(!src.at("d").exists());
}

#[tokio::test]
async fn a_folder_made_private_on_the_way_to_a_shared_folder_keeps_its_group_bit() {
    let (src, dst) = tree();
    let shared = dst.dir("shared", 0o2775);
    let disk = while_zz_is_written(vec![(src.at("d/a"), 0o1700)]);

    let (errors, _) = paste_on(disk, OpKind::Move, &[&src.at("d")], &shared).await;

    only(&errors, &src.at("d/a"));
    assert_eq!(mode(&shared.join("d/a")), 0o2700);
}

#[tokio::test]
async fn a_disk_without_modes_is_said_to_leave_the_copy_open() {
    let (src, dst) = tree();
    let disk = Dest {
        no_permissions: true,
        ..while_zz_is_written(vec![(src.at("d/a"), 0o700)])
    };

    let errors = move_d(disk, &src, &dst).await;

    assert!(src.at("d/a/f").exists(), "{errors:?}");
    let said = only(&errors, &src.at("d/a")).to_string();
    assert!(said.contains("others may be able to open"), "{said}");
}

#[tokio::test]
async fn a_merged_folder_made_private_keeps_its_files_and_the_other_folders_mode() {
    let (src, dst) = tree();
    dst.dir("d", 0o755);
    let disk = while_zz_is_written(vec![(src.at("d"), 0o700)]);

    let errors = move_d(disk, &src, &dst).await;

    assert!(src.at("d/a/f").exists(), "{errors:?}");
    let said = only(&errors, &src.at("d")).to_string();
    assert!(said.contains("others may be able to open"), "{said}");
    assert_eq!(mode(&dst.at("d")), 0o755);
}

#[tokio::test]
async fn a_cancel_after_a_folder_was_made_private_keeps_everything() {
    let (src, dst) = tree();
    let disk = Dest {
        cancel: Some(Arc::default()),
        cancel_at: Some("zz"),
        ..while_zz_is_written(vec![(src.at("d/a"), 0o700)])
    };

    let errors = move_d(disk, &src, &dst).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert!(src.at("d/a/f").exists() && src.at("d/b/zz").exists());
    assert_eq!(mode(&dst.at("d")) & 0o077, 0, "unfinished, so closed");
}

#[tokio::test]
async fn undo_after_a_folder_stayed_loses_nothing() {
    let Some((src, dst)) = two_disks() else {
        return;
    };
    src.dir("d", 0o755);
    src.dir("d/a", 0o755);
    src.dir("d/b", 0o755);
    src.file("d/a/f", 0o644);
    src.file("d/b/zz", 0o644);
    let disk = while_zz_is_written(vec![(src.at("d/a"), 0o700)]);
    let (_, record) = paste_on(disk, OpKind::Move, &[&src.at("d")], &dst.0).await;

    let entry = UndoEntry::Move(record.expect("a record"));
    let mut stack = UndoStack::new();
    let id = stack.push(entry.clone());
    stack.record(id, identify(entry).await);
    if let Some(step) = stack.pop_step() {
        apply_step(step).await;
    }

    assert!(src.at("d/a/f").exists() && dst.at("d/a/f").exists());
    assert!(src.at("d/b/zz").exists() || dst.at("d/b/zz").exists());
    assert_eq!(mode(&src.at("d/a")), 0o700);
    assert_eq!(mode(&dst.at("d/a")), 0o700);
}

#[tokio::test]
async fn a_replacement_that_fails_is_not_said_to_be_at_the_new_place() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    let file = src.file("secret", 0o600);
    dst.file("secret", 0o644);
    let disk = Dest {
        refuses: true,
        open_files: true,
        fails_placing: true,
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&file], &dst.0).await;

    let said = said(&errors);
    assert!(!said.contains("new place"), "{said}");
    only(&errors, &file);
    assert!(file.exists());
}

#[tokio::test]
async fn a_server_that_says_it_set_a_mode_and_did_not_keeps_a_private_folder() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    let folder = src.dir("private", 0o700);
    src.file("private/secret", 0o600);
    let disk = Dest {
        ignores_modes: true,
        open_folders: true,
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&folder], &dst.0).await;

    assert!(src.at("private/secret").exists(), "{errors:?}");
    let said = said(&errors);
    assert!(said.contains("original was kept"), "{said}");
}

#[tokio::test]
async fn a_folder_that_replaced_a_link_is_closed_in_its_place() {
    let (src, dst) = tree();
    let target = dst.dir("target", 0o755);
    std::os::unix::fs::symlink(&target, dst.at("d")).unwrap();
    let disk = while_zz_is_written(vec![(src.at("d/a"), 0o700)]);

    let errors = move_d(disk, &src, &dst).await;

    assert!(src.at("d/a/f").exists(), "{errors:?}");
    only(&errors, &src.at("d/a"));
    assert_eq!(mode(&dst.at("d/a")), 0o700);
}

#[tokio::test]
async fn a_cancel_after_a_copied_file_was_made_private_leaves_its_copy_closed() {
    let (src, dst) = tree();
    let disk = Dest {
        meanwhile: vec![(src.at("d/a/f"), 0o600)],
        meanwhile_at: Some("f"),
        cancel: Some(Arc::default()),
        cancel_at: Some("zz"),
        ..Dest::default()
    };

    move_d(disk, &src, &dst).await;

    assert!(src.at("d/a/f").exists());
    assert_eq!(mode(&dst.at("d/a/f")), 0o600);
}

#[tokio::test]
async fn a_folder_taken_away_before_its_files_are_removed_is_told_once() {
    let (src, dst) = tree();
    let disk = Dest {
        takes_away: Some(src.at("d/a")),
        meanwhile_at: Some("zz"),
        ..Dest::default()
    };

    let errors = move_d(disk, &src, &dst).await;

    only(&errors, &src.at("d/a"));
    assert!(src.at("d/a.aside/f").exists());
}
