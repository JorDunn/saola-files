//! What an operation reports when a Cancel arrives late, and a permanent
//! delete of a tree with a path that is too long (issue #198).
//!
//! Every Cancel here is sent from inside a backend call, so it lands at an
//! exact point of the operation and no test waits for time to pass.

use super::depth_tests::DeepDir;
use super::*;
use crate::core::vfs::{DirEvent, ReadStream, WriteSink};
use crate::modules::local::LocalBackend;
use std::time::SystemTime;

/// Called with what the backend just did ("read", "renamed", "removed",
/// "mkdir", "caps") and to which path.
type Hook = Arc<dyn Fn(&str, &Path) + Send + Sync>;

/// The local backend, telling a hook about each step.
#[derive(Clone)]
struct Disk {
    hook: Hook,
    /// Whether it can rename, so a Move is on one disk; without it a Move
    /// has to copy, as onto another disk.
    one_disk: bool,
}

#[async_trait::async_trait]
impl Backend for Disk {
    fn scheme(&self) -> &'static str {
        "file"
    }
    fn caps(&self) -> Caps {
        (self.hook)("caps", Path::new(""));
        let caps = LocalBackend::new().caps();
        if self.one_disk {
            caps
        } else {
            caps - Caps::RENAME_IN_PLACE
        }
    }
    async fn list(&self, l: &Location) -> Result<Vec<FileEntry>, VfsError> {
        let mut entries = LocalBackend::new().list(l).await?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }
    async fn metadata(&self, l: &Location) -> Result<FileEntry, VfsError> {
        LocalBackend::new().metadata(l).await
    }
    async fn read(&self, l: &Location) -> Result<ReadStream, VfsError> {
        let data = LocalBackend::new().read(l).await?;
        let (hook, path) = (self.hook.clone(), l.path.clone());
        // Runs when all the data has been handed over.
        let end = futures::stream::poll_fn(move |_| {
            hook("read", &path);
            std::task::Poll::Ready(None)
        });
        Ok(data.chain(end).boxed())
    }
    async fn write(&self, l: &Location) -> Result<WriteSink, VfsError> {
        LocalBackend::new().write(l).await
    }
    async fn write_with(&self, l: &Location, options: WriteOptions) -> Result<WriteSink, VfsError> {
        LocalBackend::new().write_with(l, options).await
    }
    async fn same_file(&self, a: &Location, b: &Location) -> Result<bool, VfsError> {
        LocalBackend::new().same_file(a, b).await
    }
    async fn is_inside(&self, l: &Location, folder: &Location) -> Result<bool, VfsError> {
        LocalBackend::new().is_inside(l, folder).await
    }
    async fn mkdir(&self, l: &Location) -> Result<(), VfsError> {
        let done = LocalBackend::new().mkdir(l).await;
        (self.hook)("mkdir", &l.path);
        done
    }
    async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        let done = LocalBackend::new().rename(from, to).await;
        if done.is_ok() {
            (self.hook)("renamed", &from.path);
        }
        done
    }
    async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        let done = LocalBackend::new().rename_noreplace(from, to).await;
        if done.is_ok() {
            (self.hook)("renamed", &from.path);
        }
        done
    }
    async fn remove(&self, l: &Location) -> Result<(), VfsError> {
        let done = LocalBackend::new().remove(l).await;
        (self.hook)("removed", &l.path);
        done
    }
    async fn set_times(
        &self,
        l: &Location,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> Result<(), VfsError> {
        LocalBackend::new().set_times(l, accessed, modified).await
    }
    async fn set_permissions(&self, l: &Location, mode: u32) -> Result<(), VfsError> {
        LocalBackend::new().set_permissions(l, mode).await
    }
    fn watch(&self, _: &Location) -> Option<BoxStream<'static, DirEvent>> {
        None
    }
}

/// An operation to run: `names` in `dir/src`, into `dir/out`.
fn request(dir: &DeepDir, kind: OpKind, names: &[&str]) -> OpRequest {
    let id = OpIdSource::default().alloc();
    let sources = names
        .iter()
        .map(|name| Location::local(dir.at("src").join(name)))
        .collect();
    match kind {
        OpKind::Copy | OpKind::Move => {
            OpRequest::new(id, kind, sources, Location::local(dir.at("out")))
        }
        OpKind::Trash | OpKind::Delete => {
            OpRequest::removal(id, kind, sources).with_trash_root(dir.at("Trash"))
        }
    }
}

/// `src` and an empty `out`, with `files` in `src`, each holding "new".
fn fixture(files: &[&str]) -> DeepDir {
    let dir = DeepDir::new();
    dir.dir("src");
    dir.dir("out");
    for file in files {
        put(&dir, &format!("src/{file}"), "new");
    }
    dir
}

fn put(dir: &DeepDir, path: &str, contents: &str) {
    let path = dir.at(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn read(dir: &DeepDir, path: &str) -> Option<String> {
    std::fs::read_to_string(dir.at(path)).ok()
}

fn exists(dir: &DeepDir, path: &str) -> bool {
    dir.at(path).symlink_metadata().is_ok()
}

/// A disk that cancels `request` right after it did `step` to a path ending
/// in `path` (any path when empty).
fn cancel_after(request: &OpRequest, one_disk: bool, step: &'static str, path: &str) -> Disk {
    let (request, path) = (request.clone(), PathBuf::from(path));
    Disk {
        hook: Arc::new(move |did, at| {
            if did == step && (path.as_os_str().is_empty() || at.ends_with(&path)) {
                request.request_cancel();
            }
        }),
        one_disk,
    }
}

/// Runs `request` on `disk`, answering every conflict with `choice`, and
/// returns every event.
async fn run_on(disk: Disk, request: OpRequest, choice: ConflictChoice) -> Vec<OpEvent> {
    let resolve: Resolve = Arc::new(move |_| Some(Box::new(disk.clone())));
    let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    tokio::spawn(execute(request, tx, resolve));
    let mut events = Vec::new();
    while let Some(event) = rx.next().await {
        if let OpEvent::Conflict { reply, .. } = &event {
            let apply_to_all = false;
            reply
                .clone()
                .try_send(ConflictDecision {
                    choice,
                    apply_to_all,
                })
                .unwrap();
        }
        events.push(event);
    }
    events
}

fn assert_finished(events: &[OpEvent], what: &str) {
    match events.last() {
        Some(OpEvent::Finished { errors, omitted: 0 }) if errors.is_empty() => {}
        other => panic!("{what}: expected Finished without errors, got {other:?}"),
    }
}

fn assert_cancelled(events: &[OpEvent], what: &str) {
    let last = events.last();
    assert!(matches!(last, Some(OpEvent::Cancelled)), "{what}: {last:?}");
}

const ANY: ConflictChoice = ConflictChoice::Overwrite;

#[tokio::test]
async fn a_cancel_after_the_last_file_was_copied_or_moved_reports_finished() {
    for (kind, one_disk, step) in [
        (OpKind::Copy, false, "read"),
        (OpKind::Move, false, "read"),
        (OpKind::Move, false, "removed"),
        (OpKind::Move, true, "renamed"),
    ] {
        for names in [&["b"][..], &["a", "b"]] {
            let what = format!("{kind:?} {names:?} one_disk={one_disk} at {step}");
            let dir = fixture(names);
            let request = request(&dir, kind, names);
            let disk = cancel_after(&request, one_disk, step, "src/b");
            assert_finished(&run_on(disk, request, ANY).await, &what);
            for name in names {
                assert_eq!(read(&dir, &format!("out/{name}")).as_deref(), Some("new"));
                assert_eq!(
                    exists(&dir, &format!("src/{name}")),
                    kind == OpKind::Copy,
                    "{what}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_cancel_after_the_last_file_of_a_folder_reports_finished() {
    for (kind, step) in [(OpKind::Copy, "read"), (OpKind::Move, "read")] {
        let dir = fixture(&["t/a", "t/sub/b"]);
        let request = request(&dir, kind, &["t"]);
        // By name, `sub/b` is the last thing to copy; two folders are then
        // still to be left.
        let disk = cancel_after(&request, false, step, "sub/b");
        assert_finished(&run_on(disk, request, ANY).await, "folder");
        assert_eq!(read(&dir, "out/t/sub/b").as_deref(), Some("new"));
        assert_eq!(exists(&dir, "src/t"), kind == OpKind::Copy, "{kind:?}");
    }
}

#[tokio::test]
async fn a_cancel_with_files_still_to_go_reports_cancelled_and_a_move_keeps_its_source() {
    for kind in [OpKind::Copy, OpKind::Move] {
        for names in [&["t"][..], &["t", "u"]] {
            let dir = fixture(&["t/a", "t/b", "u"]);
            let request = request(&dir, kind, names);
            let disk = cancel_after(&request, false, "read", "t/a");
            assert_cancelled(&run_on(disk, request, ANY).await, &format!("{kind:?}"));
            assert_eq!(read(&dir, "out/t/a").as_deref(), Some("new"));
            assert!(!exists(&dir, "out/t/b") && !exists(&dir, "out/u"));
            for file in ["src/t/a", "src/t/b", "src/u"] {
                assert_eq!(read(&dir, file).as_deref(), Some("new"), "{kind:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_late_cancel_reports_finished_after_overwrite_and_keep_both_too() {
    for choice in [ConflictChoice::Overwrite, ConflictChoice::RenameCopy] {
        for (kind, one_disk) in [
            (OpKind::Copy, false),
            (OpKind::Move, false),
            (OpKind::Move, true),
        ] {
            let what = format!("{choice:?} {kind:?} one_disk={one_disk}");
            let dir = fixture(&["a"]);
            put(&dir, "out/a", "old");
            let request = request(&dir, kind, &["a"]);
            // On one disk the file is renamed into place, never read.
            let step = if one_disk { "renamed" } else { "read" };
            let disk = cancel_after(&request, one_disk, step, "src/a");
            assert_finished(&run_on(disk, request, choice).await, &what);
            let kept = choice == ConflictChoice::RenameCopy;
            let old_or_new = if kept { "old" } else { "new" };
            assert_eq!(read(&dir, "out/a").as_deref(), Some(old_or_new), "{what}");
            assert_eq!(
                std::fs::read_dir(dir.at("out")).unwrap().count(),
                1 + usize::from(kept)
            );
            assert_eq!(exists(&dir, "src/a"), kind == OpKind::Copy, "{what}");
        }
    }
}

#[tokio::test]
async fn a_cancel_while_the_last_conflict_is_answered_with_skip_reports_finished() {
    for kind in [OpKind::Copy, OpKind::Move] {
        let dir = fixture(&["t/a", "t/b"]);
        put(&dir, "out/t/b", "old");
        let request = request(&dir, kind, &["t"]);
        let cancel = request.clone();
        let resolve: Resolve = Arc::new(move |_| {
            Some(Box::new(Disk {
                hook: Arc::new(|_, _| {}),
                one_disk: false,
            }))
        });
        let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        tokio::spawn(execute(request, tx, resolve));
        let mut last = None;
        while let Some(event) = rx.next().await {
            if let OpEvent::Conflict { mut reply, .. } = event {
                cancel.request_cancel();
                reply
                    .try_send(ConflictDecision {
                        choice: ConflictChoice::Skip,
                        apply_to_all: false,
                    })
                    .unwrap();
            } else {
                last = Some(event);
            }
        }
        // The folder left behind by a Move is reported: it isn't empty.
        let Some(OpEvent::Finished { errors, .. }) = last else {
            panic!("{kind:?}: {last:?}");
        };
        assert_eq!(
            errors.len(),
            usize::from(kind == OpKind::Move),
            "{errors:?}"
        );
        assert_eq!(read(&dir, "out/t/b").as_deref(), Some("old"));
        assert_eq!(read(&dir, "src/t/b").as_deref(), Some("new"));
    }
}

#[tokio::test]
async fn a_cancel_while_the_originals_are_removed_still_removes_all_of_them() {
    let dir = fixture(&["t/a", "t/sub/b", "t/z"]);
    let request = request(&dir, OpKind::Move, &["t"]);
    let disk = cancel_after(&request, false, "removed", "t/a");
    assert_finished(&run_on(disk, request, ANY).await, "one folder");
    assert!(!exists(&dir, "src/t"));
    assert_eq!(read(&dir, "out/t/sub/b").as_deref(), Some("new"));
}

#[tokio::test]
async fn removing_the_originals_is_reported_as_it_goes_and_then_ends() {
    let dir = fixture(&["t/a", "t/b"]);
    let request = request(&dir, OpKind::Move, &["t"]);
    let disk = cancel_after(&request, false, "never", "");
    let events = run_on(disk, request, ANY).await;
    let phase: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OpEvent::Removing { done, total } => Some(Some((*done, *total))),
            OpEvent::Progress { .. } => Some(None),
            _ => None,
        })
        .skip_while(Option::is_none)
        .collect();
    // `a`, `b` and `t` itself, and then back to plain progress.
    assert_eq!(phase, [Some((0, 3)), Some((1, 3)), Some((2, 3)), None]);
}

#[tokio::test]
async fn a_cancel_while_the_originals_are_removed_still_stops_the_next_source() {
    let dir = fixture(&["t/a", "t/b", "u/c"]);
    let request = request(&dir, OpKind::Move, &["t", "u"]);
    let disk = cancel_after(&request, false, "removed", "t/a");
    assert_cancelled(&run_on(disk, request, ANY).await, "two folders");
    assert!(!exists(&dir, "src/t"));
    assert_eq!(read(&dir, "src/u/c").as_deref(), Some("new"));
    assert!(!exists(&dir, "out/u"));
}

#[tokio::test]
async fn what_appears_in_the_source_while_the_originals_are_removed_is_kept() {
    let dir = fixture(&["t/a", "t/sub/b"]);
    let (sub, late) = (dir.at("src/t/sub"), dir.at("src/t/late"));
    // Once the first original is gone: a new file, and a folder that was
    // copied is replaced by a file.
    let disk = Disk {
        hook: Arc::new(move |did, at| {
            if did == "removed" && at.ends_with("sub/b") {
                std::fs::remove_dir(&sub).unwrap();
                std::fs::write(&sub, "appeared").unwrap();
                std::fs::write(&late, "appeared").unwrap();
            }
        }),
        one_disk: false,
    };
    let request = request(&dir, OpKind::Move, &["t"]);
    let events = run_on(disk, request, ANY).await;
    let Some(OpEvent::Finished { errors, .. }) = events.last() else {
        panic!("{events:?}");
    };
    assert!(!errors.is_empty());
    assert_eq!(read(&dir, "src/t/sub").as_deref(), Some("appeared"));
    assert_eq!(read(&dir, "src/t/late").as_deref(), Some("appeared"));
}

#[tokio::test]
async fn a_cancel_after_the_last_item_was_deleted_reports_finished() {
    for names in [&["b"][..], &["a", "b"]] {
        let dir = fixture(names);
        let request = request(&dir, OpKind::Delete, names);
        let disk = cancel_after(&request, false, "removed", "src/b");
        assert_finished(&run_on(disk, request, ANY).await, "files");
    }
    let dir = fixture(&["t/a", "t/sub/b"]);
    let request = request(&dir, OpKind::Delete, &["t"]);
    let disk = cancel_after(&request, false, "removed", "src/t");
    assert_finished(&run_on(disk, request, ANY).await, "folder");
    assert!(!exists(&dir, "src/t"));
}

#[tokio::test]
async fn a_cancel_with_items_still_to_delete_reports_cancelled() {
    // The folder itself is still to go.
    let dir = fixture(&["t/a"]);
    let one = request(&dir, OpKind::Delete, &["t"]);
    let disk = cancel_after(&one, false, "removed", "t/a");
    assert_cancelled(&run_on(disk, one, ANY).await, "folder left");
    assert!(exists(&dir, "src/t"));

    let dir = fixture(&["a", "b"]);
    let two = request(&dir, OpKind::Delete, &["a", "b"]);
    let disk = cancel_after(&two, false, "removed", "src/a");
    assert_cancelled(&run_on(disk, two, ANY).await, "second file left");
    assert!(exists(&dir, "src/b"));
}

#[tokio::test]
async fn a_cancel_during_the_last_trashed_item_reports_finished() {
    let dir = fixture(&["a"]);
    let request = request(&dir, OpKind::Trash, &["a"]);
    // `caps` is asked as the item is about to go into the trash.
    let disk = cancel_after(&request, false, "caps", "");
    let events = run_on(disk, request, ANY).await;
    assert_finished(&events, "trash");
    assert!(events.iter().any(|e| matches!(e, OpEvent::Trashed { .. })));
    assert!(!exists(&dir, "src/a"));
}

/// `src/t` with a file whose own path is too long while every folder's can
/// still be named, and `first` before it. Returns the folder of the long one.
fn long_file_fixture() -> (DeepDir, PathBuf) {
    let dir = fixture(&["t/first"]);
    let mut folder = dir.at("src/t");
    while folder.as_os_str().len() + 202 < 3900 {
        folder.push("p".repeat(200));
        std::fs::create_dir(&folder).unwrap();
    }
    // Made under a short name, then moved where no path to it fits.
    let spare = dir.dir("spare");
    let name = "f".repeat(PATH_MAX - folder.as_os_str().len() + 10);
    assert!(name.len() <= 255);
    std::fs::write(spare.join(&name), "new").unwrap();
    let inner = folder.join("in");
    std::fs::rename(&spare, &inner).unwrap();
    assert!(inner.as_os_str().len() < PATH_MAX);
    (dir, inner)
}

#[tokio::test]
async fn a_permanent_delete_refuses_a_tree_with_a_too_long_file_path_and_keeps_it_whole() {
    let (dir, inner) = long_file_fixture();
    let request = request(&dir, OpKind::Delete, &["t"]);
    let disk = cancel_after(&request, false, "never", "");
    let events = run_on(disk, request, ANY).await;
    let Some(OpEvent::Finished { errors, .. }) = events.last() else {
        panic!("{events:?}");
    };
    assert_eq!(
        errors,
        &[(Location::local(dir.at("src/t")), VfsError::PathTooLong)]
    );
    assert_eq!(read(&dir, "src/t/first").as_deref(), Some("new"));
    assert_eq!(std::fs::read_dir(inner).unwrap().count(), 1);
}
