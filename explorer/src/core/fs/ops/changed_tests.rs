//! A Move that copies keeps a file that changed, or was replaced, while it
//! was copied (issue #227).
//!
//! Every change here is made from inside a backend call, so it lands at an
//! exact point of the operation and no test waits for time to pass.

use super::cancel_tests::{Disk, exists, fixture, put, read, request, run_on};
use super::depth_tests::DeepDir;
use super::*;
use std::fs::File;
use std::sync::Mutex;

/// What another program does to the source.
#[derive(Debug, Clone, Copy)]
enum Change {
    /// Writes more into it.
    Grow,
    /// Writes into it without changing its size, a moment later.
    SameSize,
    /// Puts another file of the same size and time in its place.
    Replace,
}

impl Change {
    fn apply(self, at: &Path) {
        let modified = std::fs::metadata(at).unwrap().modified().unwrap();
        match self {
            Change::Grow => std::fs::write(at, "changed, and longer").unwrap(),
            Change::SameSize => {
                std::fs::write(at, "NEW").unwrap();
                let later = modified + std::time::Duration::from_secs(2);
                let file = File::options().write(true).open(at).unwrap();
                file.set_modified(later).unwrap();
            }
            Change::Replace => {
                let spare = at.with_extension("spare");
                std::fs::write(&spare, "NEW").unwrap();
                let file = File::options().write(true).open(&spare).unwrap();
                file.set_modified(modified).unwrap();
                std::fs::rename(&spare, at).unwrap();
            }
        }
    }

    fn contents(self) -> &'static str {
        match self {
            Change::Grow => "changed, and longer",
            Change::SameSize | Change::Replace => "NEW",
        }
    }
}

/// A disk without renames, as a Move to another one, that makes `change` to
/// the source `path` once, right after `step` happened to it.
fn changing(dir: &DeepDir, step: &'static str, path: &str, change: Change) -> Disk {
    let (at, done) = (dir.at("src").join(path), Mutex::new(false));
    Disk {
        hook: Arc::new(move |did, hit| {
            let mut done = done.lock().unwrap();
            if did == step && hit == at && !*done {
                *done = true;
                change.apply(&at);
            }
        }),
        one_disk: false,
        broken: Vec::new(),
    }
}

/// `source` is reported as kept because it changed, and nothing else failed
/// but the folders around it.
fn assert_kept(events: &[OpEvent], source: &Path, what: &str) {
    let Some(OpEvent::Finished { errors, .. }) = events.last() else {
        panic!("{what}: {events:?}");
    };
    let told = crate::tr!("move-file-changed");
    let of_source: Vec<_> = errors.iter().filter(|(at, _)| at.path == source).collect();
    assert!(
        matches!(&of_source[..], [(_, VfsError::Other { message })] if *message == told),
        "{what}: {errors:?}"
    );
    assert!(
        errors.iter().all(|(at, _)| source.starts_with(&at.path)),
        "{what}: {errors:?}"
    );
}

/// The paths a Move says it has taken from their old place.
fn moved_paths(events: &[OpEvent]) -> String {
    let records: Vec<_> = events
        .iter()
        .filter(|event| matches!(event, OpEvent::Moved(_)))
        .collect();
    format!("{records:?}")
}

#[tokio::test]
async fn a_file_picked_by_itself_that_changes_while_it_is_copied_is_kept() {
    for change in [Change::Grow, Change::SameSize, Change::Replace] {
        let what = format!("{change:?}");
        let dir = fixture(&["a"]);
        let request = request(&dir, OpKind::Move, &["a"]);
        let disk = changing(&dir, "read", "a", change);
        let events = run_on(disk, request, ConflictChoice::Overwrite).await;
        assert_kept(&events, &dir.at("src/a"), &what);
        assert_eq!(read(&dir, "src/a").as_deref(), Some(change.contents()));
        assert!(exists(&dir, "out/a"), "{what}");
        assert!(!moved_paths(&events).contains("src/a"), "{what}");
    }
}

/// A server gives no identity, only size and time.
#[tokio::test]
async fn without_an_identity_the_size_and_the_time_still_keep_a_changed_file() {
    for change in [Change::Grow, Change::SameSize] {
        let dir = fixture(&["a"]);
        let request = request(&dir, OpKind::Move, &["a"]);
        let mut disk = changing(&dir, "read", "a", change);
        disk.broken = vec![("identity", "src/a".to_owned())];
        let events = run_on(disk, request, ConflictChoice::Overwrite).await;
        assert_kept(&events, &dir.at("src/a"), &format!("{change:?}"));
        assert_eq!(read(&dir, "src/a").as_deref(), Some(change.contents()));
    }
}

#[tokio::test]
async fn of_several_picked_files_only_the_changed_one_is_kept() {
    let dir = fixture(&["a", "b", "c"]);
    let request = request(&dir, OpKind::Move, &["a", "b", "c"]);
    let disk = changing(&dir, "read", "b", Change::Grow);
    let events = run_on(disk, request, ConflictChoice::Overwrite).await;
    assert_kept(&events, &dir.at("src/b"), "several");
    assert!(exists(&dir, "src/b"));
    assert!(!exists(&dir, "src/a") && !exists(&dir, "src/c"));
    assert_eq!(read(&dir, "out/b").as_deref(), Some("new"));
}

#[tokio::test]
async fn a_file_inside_a_folder_that_changes_while_it_is_copied_is_kept() {
    for change in [Change::Grow, Change::Replace] {
        let dir = fixture(&["t/a", "t/b"]);
        let request = request(&dir, OpKind::Move, &["t"]);
        let disk = changing(&dir, "read", "t/a", change);
        let events = run_on(disk, request, ConflictChoice::Overwrite).await;
        assert_kept(&events, &dir.at("src/t/a"), &format!("{change:?}"));
        assert_eq!(read(&dir, "src/t/a").as_deref(), Some(change.contents()));
        assert!(!exists(&dir, "src/t/b"));
    }
}

#[tokio::test]
async fn overwrite_and_keep_both_keep_a_file_that_changes_while_it_is_copied() {
    for choice in [ConflictChoice::Overwrite, ConflictChoice::RenameCopy] {
        for names in ["a", "t/a"] {
            let what = format!("{choice:?} {names}");
            let dir = fixture(&[names]);
            put(&dir, &format!("out/{names}"), "old");
            let top = names.split('/').next().unwrap();
            let request = request(&dir, OpKind::Move, &[top]);
            let disk = changing(&dir, "read", names, Change::Grow);
            let events = run_on(disk, request, choice).await;
            assert_kept(&events, &dir.at("src").join(names), &what);
            assert_eq!(
                read(&dir, &format!("src/{names}")).as_deref(),
                Some(Change::Grow.contents()),
                "{what}"
            );
        }
    }
}

/// What changed before the copy was begun is in the copy, so the file moves.
#[tokio::test]
async fn a_file_changed_while_the_conflict_was_being_answered_is_moved_as_it_now_is() {
    for choice in [ConflictChoice::Overwrite, ConflictChoice::RenameCopy] {
        let dir = fixture(&["a"]);
        put(&dir, "out/a", "old");
        let request = request(&dir, OpKind::Move, &["a"]);
        let source = dir.at("src/a");
        let resolve: Resolve = Arc::new(move |_| {
            Some(Box::new(Disk {
                hook: Arc::new(|_, _| {}),
                one_disk: false,
                broken: Vec::new(),
            }))
        });
        let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        tokio::spawn(execute(request, tx, resolve));
        let mut last = None;
        while let Some(event) = rx.next().await {
            if let OpEvent::Conflict { mut reply, .. } = event {
                Change::Grow.apply(&source);
                let apply_to_all = false;
                reply
                    .try_send(ConflictDecision {
                        choice,
                        apply_to_all,
                    })
                    .unwrap();
            } else {
                last = Some(event);
            }
        }
        let Some(OpEvent::Finished { errors, .. }) = last else {
            panic!("{choice:?}: {last:?}");
        };
        assert_eq!(errors, [], "{choice:?}");
        assert!(!exists(&dir, "src/a"), "{choice:?}");
        let landed = if choice == ConflictChoice::Overwrite {
            "out/a".to_owned()
        } else {
            let names = std::fs::read_dir(dir.at("out")).unwrap();
            let fresh = names
                .map(|entry| entry.unwrap().file_name())
                .find(|name| name != "a")
                .unwrap();
            format!("out/{}", fresh.to_string_lossy())
        };
        assert_eq!(
            read(&dir, &landed).as_deref(),
            Some(Change::Grow.contents())
        );
    }
}

/// Both reasons to keep an original, in one Move to another disk: a folder
/// that can't be read, and beside it a file that changes while it is copied.
#[tokio::test]
async fn a_folder_that_cannot_be_read_and_a_changed_file_beside_it_both_stay() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = fixture(&["d/a", "d/grows", "d/shut/x", "d/z"]);
    let shut = dir.at("src/d/shut");
    let mode = |bits| {
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(bits)).unwrap();
    };
    mode(0o444);
    let may_enter = std::fs::metadata(shut.join("x")).is_ok(); // root may

    let request = request(&dir, OpKind::Move, &["d"]);
    let disk = changing(&dir, "read", "d/grows", Change::Grow);
    let events = run_on(disk, request, ConflictChoice::Skip).await;
    // Before any assertion, so that a failure leaves nothing locked.
    mode(0o755);
    if may_enter {
        return;
    }

    let Some(OpEvent::Finished { errors, .. }) = events.last() else {
        panic!("{events:?}");
    };
    let message = |text: String| VfsError::Other { message: text };
    let expected = [
        (
            Location::local(&shut),
            message(crate::tr!("items-left-out-move")),
        ),
        (
            Location::local(dir.at("src/d/grows")),
            message(crate::tr!("move-file-changed")),
        ),
    ];
    assert_eq!(errors, &expected);
    assert!(exists(&dir, "src/d/shut/x"));
    assert_eq!(
        read(&dir, "src/d/grows").as_deref(),
        Some("changed, and longer")
    );
    assert!(!exists(&dir, "src/d/a"));
    assert!(!exists(&dir, "src/d/z"));
    assert!(exists(&dir, "out/d/a"));
    assert!(exists(&dir, "out/d/z"));
}
