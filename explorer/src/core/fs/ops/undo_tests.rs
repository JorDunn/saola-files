//! A Move followed by its undo (issue #150): what the Move writes down, and
//! that the undo takes back that and nothing else. The Move runs on a disk
//! that can play two disks; the undo runs on the real local backend.

use super::cancel_tests::{Disk, cancel_after, exists, fixture, put, read, request, run_on};
use super::depth_tests::DeepDir;
use super::*;
use crate::core::fs::move_record::UndoMoveStep;
use crate::core::fs::undo::{Applied, UndoEntry, UndoStack, Undone, apply_step, identify};
use crate::core::fs::undo_told::Told;
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, SystemTime};

const SKIP: ConflictChoice = ConflictChoice::Skip;

fn disk(one_disk: bool) -> Disk {
    Disk {
        hook: Arc::new(|_, _| {}),
        one_disk,
        broken: Vec::new(),
    }
}

/// Moves `names` from `src` into `out`. Returns what was written down, and
/// the last event.
async fn move_on(
    disk: Disk,
    request: OpRequest,
    choice: ConflictChoice,
) -> (Option<MoveRecord>, OpEvent) {
    let mut events = run_on(disk, request, choice).await;
    let last = events.pop().expect("a last event");
    let mut records = events.into_iter().filter_map(|event| match event {
        OpEvent::Moved(record) => Some(record),
        _ => None,
    });
    let record = records.next();
    assert!(records.next().is_none(), "sent once");
    (record, last)
}

fn errors(last: &OpEvent) -> &[(Location, VfsError)] {
    match last {
        OpEvent::Finished { errors, .. } => errors,
        other => panic!("expected Finished, got {other:?}"),
    }
}

/// A stack with the undo of `record` on it, looked up as the app does.
async fn stack_of(record: MoveRecord) -> UndoStack {
    let entry = UndoEntry::Move(record);
    let mut stack = UndoStack::new();
    let id = stack.push(entry.clone());
    stack.record(id, identify(entry).await);
    stack
}

async fn undo(record: MoveRecord) -> Applied {
    apply_step(stack_of(record).await.pop_step().unwrap()).await
}

/// Everything under `dir`: path, contents (or `None` for a folder), mode, and
/// a folder's time.
type Snapshot = Vec<(PathBuf, Option<Vec<u8>>, u32, Option<SystemTime>)>;

fn snapshot(dir: &DeepDir, side: &str) -> Snapshot {
    let mut found = Vec::new();
    let mut open = vec![dir.at(side)];
    while let Some(path) = open.pop() {
        for entry in std::fs::read_dir(&path).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let time = meta.is_dir().then(|| meta.modified().unwrap());
            let contents = (!meta.is_dir()).then(|| std::fs::read(&path).unwrap());
            found.push((path.clone(), contents, meta.permissions().mode(), time));
            if meta.is_dir() {
                open.push(path);
            }
        }
    }
    found.sort();
    found
}

/// Without the times, which change in a folder that something went into and
/// came out of again.
fn untimed(mut snapshot: Snapshot) -> Snapshot {
    for entry in &mut snapshot {
        entry.3 = None;
    }
    snapshot
}

fn chmod(dir: &DeepDir, path: &str, mode: u32) {
    std::fs::set_permissions(dir.at(path), std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Dates the folder `path` a day back, so that a changed time shows.
fn age(dir: &DeepDir, path: &str) {
    let then = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    let folder = std::fs::File::open(dir.at(path)).unwrap();
    folder.set_modified(then).unwrap();
}

/// `src/p` and `out/p` with a folder and names in common.
fn merging() -> DeepDir {
    let dir = fixture(&["p/mine", "p/both", "p/sub/mine", "p/sub/inner/deep"]);
    dir.dir("src/p/empty");
    dir.dir("out/p/empty");
    for theirs in ["p/both", "p/theirs", "p/sub/theirs"] {
        put(&dir, &format!("out/{theirs}"), "old");
    }
    for (folder, mode) in [
        ("src/p", 0o700),
        ("src/p/sub", 0o550),
        ("src/p/empty", 0o711),
    ] {
        // Writable for the Move; the undo has to bring back exactly this.
        chmod(&dir, folder, mode | 0o200);
    }
    for folder in ["src/p/sub/inner", "src/p/sub", "src/p/empty", "src/p"] {
        age(&dir, folder);
    }
    dir
}

#[tokio::test]
async fn undoing_a_merge_takes_back_only_what_was_moved() {
    for choice in [SKIP, ConflictChoice::RenameCopy] {
        let dir = merging();
        let before = (snapshot(&dir, "src"), untimed(snapshot(&dir, "out")));
        let request = request(&dir, OpKind::Move, &["p"]);
        let (record, last) = move_on(disk(true), request, choice).await;
        assert_eq!(errors(&last), [], "{choice:?}");
        assert_eq!(read(&dir, "out/p/sub/inner/deep").as_deref(), Some("new"));
        assert_eq!(exists(&dir, "src/p"), choice == SKIP);
        assert!(!exists(&dir, "src/p/sub"), "{choice:?}");

        let record = record.expect("something was moved");
        assert_eq!(record.items().len(), 1, "one item was picked");
        assert_eq!(undo(record).await.result, Ok(Undone::Reverted));
        let after = (snapshot(&dir, "src"), untimed(snapshot(&dir, "out")));
        if choice == SKIP {
            // `src/p` itself was never removed, so its time did change.
            assert_eq!(untimed(after.0), untimed(before.0));
        } else {
            assert_eq!(after.0, before.0);
        }
        assert_eq!(after.1, before.1, "{choice:?}");
    }
}

#[tokio::test]
async fn a_skipped_file_deep_in_a_folder_ends_without_an_error() {
    for one_disk in [true, false] {
        let dir = fixture(&["p/a/b/skipped", "p/a/moved", "p/c/moved"]);
        put(&dir, "out/p/a/b/skipped", "old");
        let request = request(&dir, OpKind::Move, &["p"]);
        let (_, last) = move_on(disk(one_disk), request, SKIP).await;
        assert_eq!(errors(&last), [], "one disk: {one_disk}");
        assert_eq!(read(&dir, "src/p/a/b/skipped").as_deref(), Some("new"));
        assert_eq!(read(&dir, "out/p/a/b/skipped").as_deref(), Some("old"));
        assert!(!exists(&dir, "src/p/a/moved") && !exists(&dir, "src/p/c"));
    }
}

#[tokio::test]
async fn a_folder_that_stays_because_of_a_new_file_is_still_reported() {
    let dir = fixture(&["p/file"]);
    let appears = dir.at("src/p/appeared");
    let mut busy = disk(false);
    busy.hook = Arc::new(move |did, _| {
        if did == "read" {
            std::fs::write(&appears, "precious").unwrap();
        }
    });
    let new = request(&dir, OpKind::Move, &["p"]);
    let (_, last) = move_on(busy, new, SKIP).await;
    assert_eq!(errors(&last).len(), 1);
    assert_eq!(read(&dir, "src/p/appeared").as_deref(), Some("precious"));
}

#[tokio::test]
async fn what_replaced_another_item_stays_and_the_rest_comes_back() {
    for one_disk in [true, false] {
        let dir = fixture(&["p/both", "p/mine"]);
        put(&dir, "out/p/both", "old");
        put(&dir, "out/p/theirs", "old");
        let request = request(&dir, OpKind::Move, &["p"]);
        let (record, last) = move_on(disk(one_disk), request, ConflictChoice::Overwrite).await;
        assert_eq!(errors(&last), []);
        let record = record.unwrap();
        assert!(!record.can_be_undone(), "something stays on either");
        let applied = undo(record).await;
        let error = applied.result.expect_err("something stays");
        assert!(error.contains("“both” replaced another item"), "{error}");
        assert_eq!(error.contains("copied"), !one_disk, "{error}");
        assert_eq!(read(&dir, "out/p/both").as_deref(), Some("new"));
        assert_eq!(read(&dir, "out/p/theirs").as_deref(), Some("old"));
        assert_eq!(exists(&dir, "src/p/mine"), one_disk);
        assert_eq!(
            exists(&dir, "src/p"),
            one_disk,
            "no empty folder comes back"
        );
        // An older undo step must not take these for its own items.
        let both = Location::local(dir.at("out/p/both"));
        assert!(applied.unsettled.contains(&both));
    }
}

#[tokio::test]
async fn a_move_between_disks_is_never_half_undone() {
    let dir = fixture(&["p/a", "p/sub/b", "file"]);
    dir.dir("src/p/empty");
    let request = request(&dir, OpKind::Move, &["p", "file"]);
    let (record, last) = move_on(disk(false), request, SKIP).await;
    assert_eq!(errors(&last), []);
    let record = record.unwrap();
    assert!(!record.can_be_undone(), "so no toast offers it");
    let before = snapshot(&dir, "out");
    let error = undo(record).await.result.unwrap_err();
    assert_eq!(
        error,
        "2 items were copied to another place and their originals removed, so they were left \
         where they are (starting with “p”)"
    );
    assert_eq!(snapshot(&dir, "out"), before);
    assert_eq!(snapshot(&dir, "src"), []);
}

/// A disk on which a rename from under one of `paths` fails, because it is
/// another disk than the destination.
fn across(paths: &[&str]) -> Disk {
    let mut disk = disk(true);
    let cross = |path: &&str| ("cross", (*path).to_owned());
    disk.broken = paths.iter().map(cross).collect();
    disk
}

#[tokio::test]
async fn a_move_whose_rename_fails_across_disks_offers_no_undo() {
    let dir = fixture(&["p/a", "p/sub/b", "file"]);
    let request = request(&dir, OpKind::Move, &["p", "file"]);
    let (record, last) = move_on(across(&["src/"]), request, SKIP).await;
    assert_eq!(errors(&last), []);
    let record = record.unwrap();
    assert!(!record.can_be_undone(), "so no toast offers it");
    let before = snapshot(&dir, "out");
    let error = undo(record).await.result.unwrap_err();
    assert!(error.contains("copied"), "{error}");
    assert_eq!(snapshot(&dir, "out"), before);
    assert_eq!(snapshot(&dir, "src"), []);
}

/// The toast would promise all of it. Ctrl+Z still takes back what it can.
#[tokio::test]
async fn a_move_partly_across_disks_offers_no_undo_and_says_what_stayed() {
    let dir = fixture(&["far", "near"]);
    let request = request(&dir, OpKind::Move, &["far", "near"]);
    let (record, last) = move_on(across(&["src/far"]), request, SKIP).await;
    assert_eq!(errors(&last), []);
    let record = record.unwrap();
    assert!(!record.can_be_undone(), "so no toast offers it");
    let applied = undo(record).await;
    let error = applied.result.unwrap_err();
    assert!(error.starts_with("“far” was copied"), "{error}");
    assert!(applied.partly);
    assert!(exists(&dir, "src/near") && !exists(&dir, "out/near"));
    assert!(exists(&dir, "out/far") && !exists(&dir, "src/far"));
}

/// A folder the Move made and left empty is no reason to change anything.
#[tokio::test]
async fn an_undo_that_brings_nothing_back_changes_nothing() {
    let dir = fixture(&["p/a", "p/sub/x"]);
    let mut disk = across(&["src/"]);
    disk.broken.push(("read", "p/sub/x".to_owned()));
    let request = request(&dir, OpKind::Move, &["p"]);
    let (record, last) = move_on(disk, request, SKIP).await;
    // The file, and the two folders that can't be removed with it in them.
    assert_eq!(errors(&last).len(), 3, "{last:?}");
    assert!(exists(&dir, "out/p/sub"));
    let record = record.unwrap();
    assert!(!record.can_be_undone());
    let before = snapshot(&dir, "out");
    let error = undo(record).await.result.unwrap_err();
    assert!(error.contains("copied"), "{error}");
    assert_eq!(snapshot(&dir, "out"), before);
}

#[tokio::test]
async fn an_empty_folder_moved_between_disks_comes_back() {
    let dir = fixture(&[]);
    dir.dir("src/p/empty");
    let before = snapshot(&dir, "src");
    let request = request(&dir, OpKind::Move, &["p"]);
    let (record, _) = move_on(disk(false), request, SKIP).await;
    assert!(exists(&dir, "out/p/empty") && !exists(&dir, "src/p"));
    assert_eq!(undo(record.unwrap()).await.result, Ok(Undone::Reverted));
    assert_eq!(snapshot(&dir, "src"), before);
    assert_eq!(snapshot(&dir, "out"), []);
}

#[tokio::test]
async fn a_cancelled_move_says_what_it_moved_and_that_is_undone() {
    // Cancelled between two picked items, and in the middle of a merge.
    for (names, last_moved) in [(&["p", "q"][..], "p/b"), (&["p"][..], "p/a")] {
        let dir = fixture(&["p/a", "p/b", "q"]);
        put(&dir, "out/p/theirs", "old");
        let before = (
            untimed(snapshot(&dir, "src")),
            untimed(snapshot(&dir, "out")),
        );
        let request = request(&dir, OpKind::Move, names);
        // A taken name keeps `q` off the fast path, so it waits its turn.
        put(&dir, "out/q", "old");
        let stop = cancel_after(&request, true, "renamed", last_moved);
        let (record, last) = move_on(stop, request, SKIP).await;
        assert!(matches!(last, OpEvent::Cancelled), "{names:?}: {last:?}");
        assert!(exists(&dir, "out/p/a"));
        assert_eq!(
            undo(record.expect("some were moved")).await.result,
            Ok(Undone::Reverted)
        );
        std::fs::remove_file(dir.at("out/q")).unwrap();
        let after = (
            untimed(snapshot(&dir, "src")),
            untimed(snapshot(&dir, "out")),
        );
        assert_eq!(after, before, "{names:?}");
    }
}

#[tokio::test]
async fn a_move_or_copy_that_moved_nothing_says_so_by_saying_nothing() {
    for (kind, one_disk, choice) in [
        (OpKind::Copy, true, ConflictChoice::Overwrite),
        (OpKind::Move, true, SKIP),
        (OpKind::Move, false, SKIP),
    ] {
        let dir = fixture(&["a"]);
        put(&dir, "out/a", "old");
        let request = request(&dir, kind, &["a"]);
        let (record, _) = move_on(disk(one_disk), request, choice).await;
        assert_eq!(record, None, "{kind:?}");
    }
    // Cut and pasted where it already is.
    let dir = fixture(&["a"]);
    let mut request = request(&dir, OpKind::Move, &["a"]);
    request.dest_dir = Location::local(dir.at("src"));
    assert_eq!(move_on(disk(true), request, SKIP).await.0, None);
}

/// The Move could empty `p` but not remove it, because its parent is
/// read-only, so it made another `p`.
#[tokio::test]
async fn a_folder_the_move_made_goes_only_while_it_is_empty() {
    for filled in [false, true] {
        let dir = fixture(&["p/a"]);
        chmod(&dir, "src", 0o555);
        if std::fs::write(dir.at("src/probe"), "").is_ok() {
            return; // root is not held back by permissions
        }
        let request = request(&dir, OpKind::Move, &["p"]);
        let (record, last) = move_on(disk(true), request, SKIP).await;
        chmod(&dir, "src", 0o755);
        assert_eq!(errors(&last).len(), 1, "`p` couldn't be removed");
        assert_eq!(read(&dir, "out/p/a").as_deref(), Some("new"));
        let record = record.unwrap();
        let made = Location::local(dir.at("out/p"));
        assert!(
            record
                .plan()
                .steps
                .contains(&UndoMoveStep::RemoveFolder(made))
        );
        if filled {
            put(&dir, "out/p/later", "precious");
        }
        let undone = undo(record).await.result;
        assert_eq!(read(&dir, "src/p/a").as_deref(), Some("new"));
        if filled {
            assert_eq!(read(&dir, "out/p/later").as_deref(), Some("precious"));
            assert!(undone.unwrap_err().contains("“p” isn't empty"));
        } else {
            assert_eq!(undone, Ok(Undone::Reverted));
            assert!(!exists(&dir, "out/p"));
        }
    }
}

/// Without any refused undo before it.
#[tokio::test]
async fn items_in_another_folder_of_that_name_are_left_alone() {
    // Moved whole, and merged.
    for merged in [false, true] {
        let dir = fixture(&["p/a"]);
        if merged {
            put(&dir, "out/p/theirs", "old");
        }
        let request = request(&dir, OpKind::Move, &["p"]);
        let (record, _) = move_on(disk(true), request, SKIP).await;
        let mut stack = stack_of(record.unwrap()).await;
        std::fs::rename(dir.at("out/p"), dir.at("aside")).unwrap();
        put(&dir, "out/p/a", "somebody else's");
        let applied = apply_step(stack.pop_step().unwrap()).await;
        assert_eq!(read(&dir, "out/p/a").as_deref(), Some("somebody else's"));
        let error = applied.result.expect_err("refused");
        assert!(error.contains("has been replaced since then"), "{error}");
        assert_eq!(read(&dir, "aside/a").as_deref(), Some("new"));
    }
}

/// What took the name of a folder that has to come back is not filled.
#[tokio::test]
async fn nothing_is_put_through_what_took_a_removed_folders_name() {
    let dir = fixture(&["p/a"]);
    put(&dir, "out/p/theirs", "old");
    let request = request(&dir, OpKind::Move, &["p"]);
    let (record, _) = move_on(disk(true), request, SKIP).await;
    dir.dir("elsewhere");
    std::os::unix::fs::symlink(dir.at("elsewhere"), dir.at("src/p")).unwrap();
    let undone = undo(record.unwrap()).await.result;
    assert!(undone.is_err());
    assert_eq!(read(&dir, "out/p/a").as_deref(), Some("new"));
    assert!(!exists(&dir, "elsewhere/a"));
}

/// Items from two folders, one of them opened through a link, pasted into a
/// folder reached through a link: the offer names the folder pasted into, and
/// the undo puts each item back into the folder it was picked in (issue #233).
#[tokio::test]
async fn a_move_from_two_folders_through_links_is_undone_to_where_it_was_picked() {
    // The last item is the link that the second was picked through.
    for (one_disk, merged, with_link) in [
        (true, false, false),
        (true, true, false),
        (true, false, true),
        (true, true, true),
        (false, false, false),
        (false, true, false),
    ] {
        let what = format!("one disk {one_disk}, merged {merged}, with link {with_link}");
        let dir = fixture(&["a"]);
        put(&dir, "other/b/inside", "new");
        link_at(&dir, "via", "other");
        link_at(&dir, "into", "out");
        if merged {
            put(&dir, "out/b/theirs", "old");
        }
        let folders = ["src", "other", "out"];
        let before = folders.map(|side| tree(&dir, side));
        let at = |path: &str| Location::local(dir.at(path));
        let mut request = request(&dir, OpKind::Move, &["a"]);
        request.sources.push(at("via/b"));
        if with_link {
            request.sources.push(at("via"));
        }
        request.dest_dir = at("into");
        let count = request.sources.len();
        let (record, last) = move_on(disk(one_disk), request, SKIP).await;
        assert_eq!(errors(&last), [], "{what}");
        assert_eq!(read(&dir, "out/a").as_deref(), Some("new"), "{what}");
        assert_eq!(read(&dir, "out/b/inside").as_deref(), Some("new"), "{what}");
        assert!(!exists(&dir, "src/a") && !exists(&dir, "other/b"), "{what}");

        let record = record.expect("moved");
        assert_eq!(record.items().len(), count, "{what}");
        // A link that was picked and moved leaves no certainty about which
        // folder was meant by the paths through it: no undo then.
        let comes_back = one_disk && !with_link;
        assert_eq!(record.can_be_undone(), comes_back, "{what}");
        let entry = UndoEntry::Move(record.clone());
        let cut = |name: &str| name.to_owned();
        let offered = Told::offered(&entry);
        assert_eq!(
            offered.sentence(None, &cut),
            format!("Moved {count} items to “into”"),
            "{what}"
        );
        // Looked at by either path, the folder needs no naming.
        for shown in ["into", "out"] {
            let said = offered.sentence(Some(&at(shown)), &cut);
            assert_eq!(said, format!("Moved {count} items"), "{what}: {shown}");
        }
        let told = Told::undone(&entry).sentence(None, &cut);
        assert_eq!(
            told,
            format!("Undone: moved {count} items back to several folders"),
            "{what}"
        );

        let moved = folders.map(|side| tree(&dir, side));
        let result = undo(record).await.result;
        if comes_back {
            assert_eq!(result, Ok(Undone::Reverted), "{what}");
            let after = folders.map(|side| tree(&dir, side));
            assert_eq!(after, before, "{what}");
            let via = std::fs::read_link(dir.at("via")).unwrap();
            assert_eq!(via, Path::new("other"), "{what}");
        } else {
            let says = if with_link {
                "couldn't be looked up"
            } else {
                "copied"
            };
            let error = result.unwrap_err();
            assert!(error.contains(says), "{what}: {error}");
            let after = folders.map(|side| tree(&dir, side));
            assert_eq!(after, moved, "{what}: nothing is changed");
        }
    }
}

// ── every kind of thing a Move can leave ────────────────────────────────

/// Whether a toast offers the undo of a Move.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Offer {
    Yes,
    No,
    /// Nothing was moved, so there is no undo step at all.
    Nothing,
}

/// One thing that can happen to the picked item `src/x`.
struct Case {
    what: &'static str,
    setup: fn(&DeepDir),
    /// `src/x` is on another disk than the destination.
    across: bool,
    choice: ConflictChoice,
    link: LinkChoice,
    /// A file that can't be read.
    unreadable: Option<&'static str>,
    /// Cancel once the disk has done this to this path.
    cancel: Option<(&'static str, &'static str)>,
    /// The offer when `x` alone is picked.
    alone: Offer,
    /// The offer when `near`, which can always come back, is picked too.
    beside: Offer,
    /// Whether `x` is as it was after Ctrl+Z.
    back: bool,
    /// What Ctrl+Z says, alone and beside `near`; empty if all went well.
    says: [&'static str; 2],
}

const CASE: Case = Case {
    what: "",
    setup: |dir| put(dir, "src/x", "new"),
    across: false,
    choice: SKIP,
    link: LinkChoice::Cancel,
    unreadable: None,
    cancel: None,
    alone: Offer::Yes,
    beside: Offer::Yes,
    back: true,
    says: ["", ""],
};

/// Moved by copying: it stays, and no undo is offered.
const COPIED: Case = Case {
    across: true,
    alone: Offer::No,
    beside: Offer::No,
    back: false,
    says: ["copied", "copied"],
    ..CASE
};

/// Took another item's place: it stays, and no undo is offered.
const REPLACED: Case = Case {
    choice: ConflictChoice::Overwrite,
    alone: Offer::No,
    beside: Offer::No,
    back: false,
    says: ["replaced another item", "replaced another item"],
    ..CASE
};

fn link_at(dir: &DeepDir, path: &str, target: &str) {
    std::os::unix::fs::symlink(target, dir.at(path)).unwrap();
}

fn a_taken_name(dir: &DeepDir) {
    put(dir, "src/x", "new");
    put(dir, "out/x", "old");
}

fn a_folder(dir: &DeepDir) {
    put(dir, "src/x/a", "new");
}

fn a_merge(dir: &DeepDir) {
    put(dir, "src/x/a", "new");
    put(dir, "out/x/theirs", "old");
}

/// `src/x/a` meets a file of its name, `src/x/b` doesn't.
fn a_merge_with_a_taken_name(dir: &DeepDir) {
    put(dir, "src/x/a", "new");
    put(dir, "src/x/b", "new");
    put(dir, "out/x/a", "old");
}

fn a_folder_onto_a_link(dir: &DeepDir) {
    a_folder(dir);
    dir.dir("out/real");
    link_at(dir, "out/x", "real");
}

fn a_dangling_link(dir: &DeepDir) {
    link_at(dir, "src/x", "nowhere");
}

fn two_files(dir: &DeepDir) {
    put(dir, "src/x/a", "new");
    put(dir, "src/x/b", "new");
}

fn cases() -> Vec<Case> {
    let renamed = |what, setup| Case {
        what,
        setup,
        ..CASE
    };
    let copied = |what, setup| Case {
        what,
        setup,
        ..COPIED
    };
    let replaced = |what, setup| Case {
        what,
        setup,
        ..REPLACED
    };
    vec![
        renamed("a file", CASE.setup),
        renamed("a folder", a_folder),
        renamed("a link", a_dangling_link),
        renamed("a merged folder", a_merge),
        renamed("a merged empty folder", |dir| {
            dir.dir("src/x");
            dir.dir("out/x");
        }),
        Case {
            link: LinkChoice::Merge,
            ..renamed("a folder merged through a link", a_folder_onto_a_link)
        },
        Case {
            choice: ConflictChoice::RenameCopy,
            ..renamed("kept both", a_taken_name)
        },
        Case {
            across: true,
            ..renamed("an empty folder from another disk", |dir| {
                dir.dir("src/x");
            })
        },
        copied("a copied file", CASE.setup),
        copied("a copied folder", a_folder),
        copied("a copied link", a_dangling_link),
        copied("copied into a merged folder", a_merge),
        Case {
            choice: ConflictChoice::RenameCopy,
            ..copied("kept both from another disk", a_taken_name)
        },
        replaced("replaced", a_taken_name),
        Case {
            across: true,
            ..replaced("replaced from another disk", a_taken_name)
        },
        replaced("replaced in a merged folder", a_merge_with_a_taken_name),
        Case {
            across: true,
            ..replaced(
                "replaced in a folder from another disk",
                a_merge_with_a_taken_name,
            )
        },
        Case {
            link: LinkChoice::Overwrite,
            ..replaced("a folder over a link", a_folder_onto_a_link)
        },
        Case {
            link: LinkChoice::Overwrite,
            across: true,
            ..replaced("a folder over a link, across disks", a_folder_onto_a_link)
        },
        Case {
            alone: Offer::Nothing,
            ..renamed("left out", a_taken_name)
        },
        renamed("left out of a merged folder", a_merge_with_a_taken_name),
        Case {
            across: true,
            unreadable: Some("src/x"),
            alone: Offer::Nothing,
            ..renamed("failed", CASE.setup)
        },
        Case {
            unreadable: Some("x/b"),
            ..copied("failed part way, from another disk", two_files)
        },
        Case {
            cancel: Some(("renamed", "x/a")),
            ..renamed("cancelled part way", |dir| {
                two_files(dir);
                dir.dir("out/x");
            })
        },
        // Nothing of `x` was removed. What had been copied by then stays at
        // the destination, so its folder there can't be taken away.
        Case {
            across: true,
            cancel: Some(("read", "x/a")),
            alone: Offer::Nothing,
            says: ["", "isn't empty"],
            ..renamed("cancelled part way, from another disk", two_files)
        },
    ]
}

/// Runs `case` with `names` picked, and returns what was written down.
async fn run_case(case: &Case, dir: &DeepDir, names: &[&str]) -> Option<MoveRecord> {
    let request = request(dir, OpKind::Move, names);
    let mut disk = match case.cancel {
        Some((step, path)) => cancel_after(&request, true, step, path),
        None => disk(true),
    };
    if case.across {
        disk.broken.push(("cross", "src/x".to_owned()));
    }
    if let Some(path) = case.unreadable {
        disk.broken.push(("read", path.to_owned()));
    }
    let resolve: Resolve = Arc::new(move |_| Some(Box::new(disk.clone())));
    let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    tokio::spawn(execute(request, tx, resolve));
    let mut record = None;
    while let Some(event) = rx.next().await {
        match event {
            OpEvent::Conflict { mut reply, .. } => reply
                .try_send(ConflictDecision {
                    choice: case.choice,
                    apply_to_all: false,
                })
                .unwrap(),
            OpEvent::LinkConflict { mut reply, .. } => reply
                .try_send(LinkDecision {
                    choice: case.link,
                    apply_to_all: false,
                })
                .unwrap(),
            OpEvent::Moved(moved) => record = Some(moved),
            _ => {}
        }
    }
    record
}

/// Everything at and under `path`, and what each file holds or link says.
fn tree(dir: &DeepDir, path: &str) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut open = vec![dir.at(path)];
    while let Some(path) = open.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let holds = if meta.is_symlink() {
            std::fs::read_link(&path)
                .unwrap()
                .into_os_string()
                .into_encoded_bytes()
        } else if meta.is_dir() {
            let inside = std::fs::read_dir(&path).unwrap();
            open.extend(inside.map(|entry| entry.unwrap().path()));
            Vec::new()
        } else {
            std::fs::read(&path).unwrap()
        };
        found.push((path, holds));
    }
    found.sort();
    found
}

/// Which variant `step` is. A new one doesn't compile until it is added
/// here, and then fails the test until a case leaves it behind.
fn variant(step: &MoveStep) -> usize {
    match step {
        MoveStep::Renamed { .. } => 0,
        MoveStep::Replaced { .. } => 1,
        MoveStep::Copied { .. } => 2,
        MoveStep::FolderMade { .. } => 3,
        MoveStep::FolderRemoved(_) => 4,
    }
}

/// An undo is offered only if it takes back all that was moved.
#[tokio::test]
async fn an_undo_is_offered_only_if_it_takes_back_everything() {
    let mut seen = [false; 5];
    for case in cases() {
        for beside in [false, true] {
            let what = format!("{}, beside another: {beside}", case.what);
            let dir = fixture(&["near"]);
            (case.setup)(&dir);
            let (all, x) = ((tree(&dir, "src"), tree(&dir, "out")), tree(&dir, "src/x"));
            let names: &[&str] = if beside { &["near", "x"] } else { &["x"] };
            let record = run_case(&case, &dir, names).await;
            let expected = if beside { case.beside } else { case.alone };
            let Some(record) = record else {
                assert_eq!(expected, Offer::Nothing, "{what}");
                continue;
            };
            record.clone().respell(|step| seen[variant(step)] = true);
            let offered = record.can_be_undone();
            let offer = if offered { Offer::Yes } else { Offer::No };
            assert_eq!(offer, expected, "{what}");
            if offered {
                let label = match (beside, record.items().len()) {
                    (false, _) => "Moved “x”",
                    (true, 1) => "Moved “near”",
                    (true, _) => "Moved 2 items",
                };
                assert_eq!(UndoEntry::Move(record.clone()).label(), label, "{what}");
            }
            let result = undo(record).await.result;
            match case.says[usize::from(beside)] {
                "" => assert_eq!(result, Ok(Undone::Reverted), "{what}"),
                says => {
                    let error = result.expect_err(&what);
                    assert!(error.contains(says), "{what}: {error}");
                }
            }
            assert_eq!(tree(&dir, "src/x") == x, case.back, "{what}");
            assert!(!beside || exists(&dir, "src/near"), "{what}");
            // What was offered is carried out in full.
            if offered && case.says[usize::from(beside)].is_empty() {
                assert_eq!((tree(&dir, "src"), tree(&dir, "out")), all, "{what}");
            }
        }
    }
    assert_eq!(seen, [true; 5], "every variant of MoveStep was met");
}
