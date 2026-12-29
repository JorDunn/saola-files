//! Modification times of what is copied or moved.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::mode_tests::{Dest, Scratch, chmod, paste, paste_on, two_disks};
use super::*;
use crate::core::fs::undo::{UndoEntry, UndoStack, apply_step, identify};
use crate::modules::local::LocalBackend;

/// The `n`th of the moments the tests date things with, all long ago.
fn then(n: u64) -> SystemTime {
    UNIX_EPOCH + Duration::new(981_000_000 + n * 86_400, 123_456_789)
}

fn date(path: &Path, time: SystemTime) {
    let item = std::fs::File::open(path).unwrap();
    item.set_modified(time).unwrap();
}

fn dated(path: &Path) -> SystemTime {
    std::fs::symlink_metadata(path).unwrap().modified().unwrap()
}

/// Whether `path` was changed in the last hour, as something just made is.
fn is_new(path: &Path) -> bool {
    dated(path) > SystemTime::now() - Duration::from_secs(3600)
}

/// `tree` with a file, a read-only file and a read-only folder holding one,
/// every item with a time of its own.
fn dated_tree(src: &Scratch) {
    src.dir("tree", 0o755);
    src.dir("tree/inner", 0o755);
    src.file("tree/plain", 0o644);
    src.file("tree/readonly", 0o444);
    src.file("tree/inner/deep", 0o644);
    for (n, path) in DATED.iter().enumerate() {
        date(&src.at(path), then(n as u64));
    }
}

/// Folders last: filling one changes its time.
const DATED: [&str; 5] = [
    "tree/plain",
    "tree/readonly",
    "tree/inner/deep",
    "tree/inner",
    "tree",
];

fn assert_dated(dest: &Scratch) {
    for (n, path) in DATED.iter().enumerate() {
        assert_eq!(dated(&dest.at(path)), then(n as u64), "{path}");
    }
}

#[tokio::test]
async fn a_move_to_another_disk_keeps_the_times_of_files_and_folders() {
    let Some((src, dst)) = two_disks() else {
        return;
    };
    dated_tree(&src);

    let errors = paste(
        OpKind::Move,
        &[&src.at("tree")],
        &dst.0,
        ConflictChoice::Skip,
    )
    .await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_dated(&dst);
    assert!(!src.at("tree").exists());
}

#[tokio::test]
async fn a_copy_keeps_the_times_and_leaves_those_of_the_originals() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    dated_tree(&src);
    chmod(&src.at("tree/inner"), 0o555);

    let errors = paste(
        OpKind::Copy,
        &[&src.at("tree")],
        &dst.0,
        ConflictChoice::Skip,
    )
    .await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_dated(&dst);
    assert_dated(&src);
}

#[tokio::test]
async fn a_replaced_file_gets_the_time_of_the_one_that_replaces_it() {
    for kind in [OpKind::Copy, OpKind::Move] {
        let (src, dst) = (Scratch::new(), Scratch::new());
        src.file("f", 0o644);
        date(&src.at("f"), then(1));
        dst.file("f", 0o644);
        date(&dst.at("f"), then(2));

        let (errors, _) = paste_on(Dest::default(), kind, &[&src.at("f")], &dst.0).await;

        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(dated(&dst.at("f")), then(1));
    }
}

#[tokio::test]
async fn keeping_both_gives_the_new_copy_the_time_of_the_original() {
    let dir = Scratch::new();
    dir.file("f", 0o644);
    dir.dir("d", 0o755);
    date(&dir.at("f"), then(1));
    date(&dir.at("d"), then(2));

    let sources = [dir.at("f"), dir.at("d")];
    let sources: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
    let errors = paste(OpKind::Copy, &sources, &dir.0, ConflictChoice::RenameCopy).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(dated(&dir.at("f (copy)")), then(1));
    assert_eq!(dated(&dir.at("d (copy)")), then(2));
}

#[tokio::test]
async fn a_folder_that_is_merged_into_is_not_given_the_time_of_the_source() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d", 0o755);
    src.file("d/f", 0o644);
    date(&src.at("d/f"), then(1));
    date(&src.at("d"), then(2));
    dst.dir("d", 0o755);
    date(&dst.at("d"), then(3));

    let errors = paste(OpKind::Copy, &[&src.at("d")], &dst.0, ConflictChoice::Skip).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(dated(&dst.at("d/f")), then(1));
    assert!(is_new(&dst.at("d")), "something was added to it just now");
}

#[tokio::test]
async fn folders_that_replace_a_link_get_their_times_and_the_target_keeps_its_own() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d/inner", 0o755);
    src.file("d/inner/f", 0o644);
    date(&src.at("d/inner"), then(1));
    date(&src.at("d"), then(2));
    let target = dst.dir("target", 0o755);
    date(&target, then(3));
    symlink(&target, dst.at("d")).unwrap();

    let errors = paste(OpKind::Copy, &[&src.at("d")], &dst.0, ConflictChoice::Skip).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(dated(&dst.at("d")), then(2));
    assert_eq!(dated(&dst.at("d/inner")), then(1));
    assert_eq!(dated(&target), then(3));
}

#[tokio::test]
async fn a_link_copied_as_its_file_gets_the_time_of_that_file() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    let target = src.file("target", 0o644);
    date(&target, then(1));
    symlink(&target, src.at("link")).unwrap();

    let errors = paste(
        OpKind::Copy,
        &[&src.at("link")],
        &dst.0,
        ConflictChoice::Skip,
    )
    .await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(dated(&dst.at("link")), then(1));
    assert_eq!(dated(&target), then(1));
}

#[tokio::test]
async fn a_file_that_grows_while_it_is_copied_gets_the_time_from_before_and_stays() {
    for kind in [OpKind::Copy, OpKind::Move] {
        let (src, dst) = (Scratch::new(), Scratch::new());
        let file = src.file("f", 0o644);
        date(&file, then(1));
        let disk = Dest {
            grows: Some((file.clone(), then(2))),
            ..Dest::default()
        };

        let (errors, _) = paste_on(disk, kind, &[&file], &dst.0).await;

        assert_eq!(dated(&dst.at("f")), then(1), "{kind:?}: {errors:?}");
        assert_eq!(dated(&file), then(2));
        assert_eq!(
            errors.len(),
            usize::from(kind == OpKind::Move),
            "{errors:?}"
        );
    }
}

#[tokio::test]
async fn a_cancelled_copy_or_move_dates_what_it_finished_and_no_folder_it_did_not_fill() {
    for kind in [OpKind::Copy, OpKind::Move] {
        cancel_between_two_files(kind).await;
    }
}

async fn cancel_between_two_files(kind: OpKind) {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d", 0o755);
    src.file("d/a", 0o644);
    src.file("d/b", 0o644);
    date(&src.at("d/a"), then(1));
    date(&src.at("d"), then(2));
    let disk = Dest {
        cancel: Some(Arc::default()),
        cancel_at: Some("b"),
        ..Dest::default()
    };

    paste_on(disk, kind, &[&src.at("d")], &dst.0).await;

    assert_eq!(dated(&dst.at("d/a")), then(1));
    assert!(!dst.at("d/b").exists());
    assert!(is_new(&dst.at("d")));
}

#[tokio::test]
async fn a_time_that_cannot_be_set_fails_nothing() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    dated_tree(&src);
    let disk = Dest {
        no_times: true,
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&src.at("tree")], &dst.0).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert!(dst.at("tree/inner/deep").exists());
    assert!(!src.at("tree").exists());
}

/// Where no identity can be told, size and time are what tell that a write
/// that failed left the old item alone. A copy has the time of its original,
/// so a copy of a file that matches in both can't be told from the old one.
#[tokio::test]
async fn a_replacement_that_looks_like_the_old_file_counts_as_there() {
    // A Copy writes a new file; a Move on one backend renames the original.
    for kind in [OpKind::Copy, OpKind::Move] {
        replace_and_lose_the_answer(kind).await;
    }
}

async fn replace_and_lose_the_answer(kind: OpKind) {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.file("f", 0o644);
    std::fs::write(src.at("f"), "new").unwrap();
    std::fs::write(dst.at("f"), "old").unwrap();
    date(&src.at("f"), then(1));
    date(&dst.at("f"), then(1));
    let disk = Dest {
        loses_renames: true,
        ..Dest::default()
    };

    // The second item is the one the first replaces, picked through a link:
    // a Move of an item into the folder it is in by name is dropped at once.
    symlink(&*dst.0, src.at("alias")).unwrap();
    let sources = [src.at("f"), src.at("alias/f")];
    let sources: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
    let (errors, _) = paste_on(disk, kind, &sources, &dst.0).await;

    assert_eq!(std::fs::read(dst.at("f")).unwrap(), b"new");
    assert_eq!(errors.len(), 2, "the second is left out: {errors:?}");
}

/// A folder `real` holding `f` and `tree/g`, and `alias`, a second way to it
/// that the backend does not know to be one.
fn one_folder_under_two_names() -> (Scratch, Dest) {
    let dir = Scratch::new();
    dir.dir("real/tree", 0o755);
    dir.file("real/f", 0o644);
    dir.file("real/tree/g", 0o644);
    for path in ["real/f", "real/tree/g", "real/tree"] {
        date(&dir.at(path), then(1));
    }
    symlink(dir.at("real"), dir.at("alias")).unwrap();
    let disk = Dest {
        blind: true,
        ..Dest::default()
    };
    (dir, disk)
}

#[tokio::test]
async fn a_move_that_replaced_a_file_with_itself_keeps_it() {
    for (item, kept) in [("alias/f", "real/f"), ("alias/tree", "real/tree/g")] {
        let (dir, disk) = one_folder_under_two_names();
        let contents = std::fs::read(dir.at(kept)).unwrap();

        let (errors, _) = paste_on(disk, OpKind::Move, &[&dir.at(item)], &dir.at("real")).await;

        let now = std::fs::read(dir.at(kept)).ok();
        assert_eq!(now, Some(contents), "{item}: {errors:?}");
        assert!(!errors.is_empty(), "{item}");
    }
}

/// The new file can show the very size and time of the original: a server
/// counts in whole seconds. Another time set on it shows whether it is the
/// original, and where none can be set, nothing does.
#[tokio::test]
async fn a_replacement_that_looks_like_the_original_keeps_it() {
    for (item, kept) in [("alias/f", "real/f"), ("alias/tree", "real/tree/g")] {
        for no_times in [false, true] {
            let (dir, mut disk) = one_folder_under_two_names();
            let real = std::fs::canonicalize(dir.at(kept)).unwrap();
            disk.clock = Some((real, then(1)));
            disk.no_times = no_times;

            let (errors, _) = paste_on(disk, OpKind::Move, &[&dir.at(item)], &dir.at("real")).await;

            let case = format!("{item}, no times: {no_times}");
            assert!(dir.at(kept).exists(), "{case}");
            let said: String = errors.iter().map(|(_, err)| err.to_string()).collect();
            assert!(said.contains("may be the same file"), "{case}: {said}");
            if !no_times {
                assert_eq!(dated(&dir.at(kept)), then(1), "{case}");
            }
        }
    }
}

/// Two files that only look alike: the Move goes on.
#[tokio::test]
async fn a_replacement_that_only_looks_like_the_original_is_moved() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.file("f", 0o644);
    dst.file("f", 0o644);
    std::fs::write(src.at("f"), "new").unwrap();
    date(&src.at("f"), then(1));
    let disk = Dest {
        clock: Some((std::fs::canonicalize(dst.at("f")).unwrap(), then(1))),
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&src.at("f")], &dst.0).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert!(!src.at("f").exists());
    assert_eq!(std::fs::read(dst.at("f")).unwrap(), b"new");
    assert_eq!(dated(&dst.at("f")), then(1));
}

#[tokio::test]
async fn folders_and_files_that_a_move_puts_in_a_links_place_get_their_times() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d/inner", 0o755);
    src.file("d/inner/f", 0o644);
    date(&src.at("d/inner/f"), then(1));
    date(&src.at("d/inner"), then(2));
    let target = dst.dir("target", 0o755);
    symlink(&target, dst.at("d")).unwrap();

    let (errors, _) = paste_on(Dest::default(), OpKind::Move, &[&src.at("d")], &dst.0).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(dated(&dst.at("d/inner/f")), then(1));
    assert_eq!(dated(&dst.at("d/inner")), then(2));
}

/// The size to compare with is that of what was written, not what was seen
/// before the question.
#[tokio::test]
async fn a_file_that_changed_during_the_question_counts_as_there() {
    for kind in [OpKind::Copy, OpKind::Move] {
        let (src, dst) = (Scratch::new(), Scratch::new());
        std::fs::write(src.at("f"), "new").unwrap();
        std::fs::write(dst.at("f"), "longer").unwrap();
        date(&dst.at("f"), then(1));
        symlink(&*dst.0, src.at("alias")).unwrap();
        let disk = Dest {
            loses_renames: true,
            asked: Some((src.at("f"), "newest", then(1))),
            ..Dest::default()
        };
        let sources = [src.at("f"), src.at("alias/f")];
        let sources: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();

        let (errors, _) = paste_on(disk, kind, &sources, &dst.0).await;

        assert_eq!(errors.len(), 2, "{kind:?}: {errors:?}");
    }
}

#[tokio::test]
async fn a_link_copied_over_a_file_like_its_target_counts_as_there() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    std::fs::write(src.at("target"), "new").unwrap();
    std::fs::write(dst.at("f"), "old").unwrap();
    date(&src.at("target"), then(1));
    date(&dst.at("f"), then(1));
    symlink(src.at("target"), src.at("f")).unwrap();
    symlink(&*dst.0, src.at("alias")).unwrap();
    let disk = Dest {
        loses_renames: true,
        ..Dest::default()
    };
    let sources = [src.at("f"), src.at("alias/f")];
    let sources: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();

    let (errors, _) = paste_on(disk, OpKind::Copy, &sources, &dst.0).await;

    assert_eq!(errors.len(), 2, "{errors:?}");
}

#[tokio::test]
async fn an_undo_of_a_merge_gives_the_removed_folder_its_time_again() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d", 0o755);
    src.file("d/f", 0o644);
    date(&src.at("d"), then(1));
    chmod(&src.at("d"), 0o755);
    dst.dir("d", 0o755);
    let request = OpRequest::new(
        OpIdSource::default().alloc(),
        OpKind::Move,
        vec![Location::local(src.at("d"))],
        Location::local(&*dst.0),
    );
    let mut events = run(&request);
    let mut record = None;
    while let Some(event) = events.next().await {
        if let OpEvent::Moved(moved) = event {
            record = Some(moved);
        }
    }
    let entry = UndoEntry::Move(record.expect("a record"));
    let mut stack = UndoStack::new();
    let id = stack.push(entry.clone());
    stack.record(id, identify(entry).await);

    let applied = apply_step(stack.pop_step().unwrap()).await;

    assert!(applied.result.is_ok(), "{:?}", applied.result);
    assert_eq!(dated(&src.at("d")), then(1));
}

#[tokio::test]
async fn a_time_is_set_on_what_its_owner_cannot_open() {
    let dir = Scratch::new();
    let file = dir.file("f", 0o000);
    let folder = dir.dir("d", 0o000);
    for path in [&file, &folder] {
        LocalBackend::new()
            .set_times(&Location::local(path), None, Some(then(1)))
            .await
            .unwrap();
        assert_eq!(dated(path), then(1));
    }
}

#[tokio::test]
async fn a_time_is_never_set_through_a_link() {
    let dir = Scratch::new();
    let file = dir.file("f", 0o644);
    date(&file, then(1));
    symlink(&file, dir.at("link")).unwrap();

    let set = LocalBackend::new()
        .set_times(&Location::local(dir.at("link")), None, Some(then(2)))
        .await;

    assert!(set.is_err());
    assert_eq!(dated(&file), then(1));
}

#[tokio::test]
async fn a_time_before_1970_is_kept_on_a_disk() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    let file = src.file("f", 0o644);
    let old = UNIX_EPOCH - Duration::new(5, 250_000_000);
    date(&file, old);

    let errors = paste(OpKind::Copy, &[&file], &dst.0, ConflictChoice::Skip).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(dated(&dst.at("f")), old);
}
