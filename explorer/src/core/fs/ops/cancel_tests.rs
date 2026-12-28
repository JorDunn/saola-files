//! What an operation reports when a Cancel arrives late, and a permanent
//! delete of a tree with a path that is too long (issue #198).
//!
//! Every Cancel here is sent from inside a backend call, so it lands at an
//! exact point of the operation and no test waits for time to pass.

use super::depth_tests::DeepDir;
use super::*;
use crate::core::vfs::{DirEvent, LinkTarget, ReadStream, WriteSink};
use crate::modules::local::LocalBackend;
use std::sync::Mutex;
use std::time::SystemTime;

/// Called with what the backend is about to do ("open", "list", "remove") or just did
/// ("read", "renamed", "removed", "mkdir", "caps"), and to which path.
pub(super) type Hook = Arc<dyn Fn(&str, &Path) + Send + Sync>;

/// The local backend, telling a hook about each step.
#[derive(Clone)]
pub(super) struct Disk {
    pub(super) hook: Hook,
    /// Whether it can rename, so a Move is on one disk; without it a Move
    /// has to copy, as onto another disk.
    pub(super) one_disk: bool,
    /// Steps that fail: "read" or "remove", and the end of the path. "cross"
    /// fails a rename from a path that holds the text, as between two disks.
    pub(super) broken: Vec<(&'static str, String)>,
}

impl Disk {
    fn check(&self, step: &str, at: &Path) -> Result<(), VfsError> {
        let broken = |(did, path): &(&str, String)| *did == step && at.ends_with(path);
        if self.broken.iter().any(broken) {
            return Err(VfsError::PermissionDenied {
                location: at.display().to_string(),
            });
        }
        Ok(())
    }

    fn check_same_disk(&self, from: &Path) -> Result<(), VfsError> {
        let from = from.to_string_lossy();
        let across = |(did, path): &(&str, String)| *did == "cross" && from.contains(path.as_str());
        if self.broken.iter().any(across) {
            return Err(VfsError::CrossDevice {
                message: "Invalid cross-device link".to_owned(),
            });
        }
        Ok(())
    }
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
        Ok(self.list_reporting_gaps(l).await?.0)
    }
    async fn list_reporting_gaps(&self, l: &Location) -> Result<(Vec<FileEntry>, bool), VfsError> {
        (self.hook)("list", &l.path);
        let (mut entries, left_out) = LocalBackend::new().list_reporting_gaps(l).await?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok((entries, left_out))
    }
    async fn metadata(&self, l: &Location) -> Result<FileEntry, VfsError> {
        LocalBackend::new().metadata(l).await
    }
    async fn read(&self, l: &Location) -> Result<ReadStream, VfsError> {
        (self.hook)("open", &l.path);
        self.check("read", &l.path)?;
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
    /// A `broken` "identity" step stands for a server, which has none.
    async fn identity(&self, l: &Location) -> Result<Option<FileId>, VfsError> {
        self.check("identity", &l.path)?;
        LocalBackend::new().identity(l).await
    }
    async fn real_path(&self, l: &Location) -> Result<Location, VfsError> {
        LocalBackend::new().real_path(l).await
    }
    async fn read_link(&self, l: &Location) -> Result<LinkTarget, VfsError> {
        LocalBackend::new().read_link(l).await
    }
    async fn symlink(&self, target: &Path, link: &Location) -> Result<(), VfsError> {
        LocalBackend::new().symlink(target, link).await
    }
    async fn mkdir(&self, l: &Location) -> Result<(), VfsError> {
        let done = LocalBackend::new().mkdir(l).await;
        (self.hook)("mkdir", &l.path);
        done
    }
    async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        self.check_same_disk(&from.path)?;
        let done = LocalBackend::new().rename(from, to).await;
        if done.is_ok() {
            (self.hook)("renamed", &from.path);
        }
        done
    }
    async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        self.check_same_disk(&from.path)?;
        let done = LocalBackend::new().rename_noreplace(from, to).await;
        if done.is_ok() {
            (self.hook)("renamed", &from.path);
        }
        done
    }
    async fn remove(&self, l: &Location) -> Result<(), VfsError> {
        (self.hook)("remove", &l.path);
        self.check("remove", &l.path)?;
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
pub(super) fn request(dir: &DeepDir, kind: OpKind, names: &[&str]) -> OpRequest {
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
pub(super) fn fixture(files: &[&str]) -> DeepDir {
    let dir = DeepDir::new();
    dir.dir("src");
    dir.dir("out");
    for file in files {
        put(&dir, &format!("src/{file}"), "new");
    }
    dir
}

pub(super) fn put(dir: &DeepDir, path: &str, contents: &str) {
    let path = dir.at(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

pub(super) fn read(dir: &DeepDir, path: &str) -> Option<String> {
    std::fs::read_to_string(dir.at(path)).ok()
}

pub(super) fn exists(dir: &DeepDir, path: &str) -> bool {
    dir.at(path).symlink_metadata().is_ok()
}

/// A disk that cancels `request` right after it did `step` to a path ending
/// in `path` (any path when empty).
pub(super) fn cancel_after(
    request: &OpRequest,
    one_disk: bool,
    step: &'static str,
    path: &str,
) -> Disk {
    let (request, path) = (request.clone(), PathBuf::from(path));
    Disk {
        hook: Arc::new(move |did, at| {
            if did == step && (path.as_os_str().is_empty() || at.ends_with(&path)) {
                request.request_cancel();
            }
        }),
        one_disk,
        broken: Vec::new(),
    }
}

/// Runs `request` on `disk`, answering every conflict with `choice`, and
/// returns every event.
pub(super) async fn run_on(disk: Disk, request: OpRequest, choice: ConflictChoice) -> Vec<OpEvent> {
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
                broken: Vec::new(),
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
        let Some(OpEvent::Finished { errors, .. }) = last else {
            panic!("{kind:?}: {last:?}");
        };
        assert_eq!(errors, [], "{kind:?}: the skip is no error");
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
            OpEvent::Removing { done, total, .. } => Some(Some((*done, *total))),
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
        broken: Vec::new(),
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

/// The one `Finished`'s errors, by the end of each path.
fn failed(events: &[OpEvent]) -> Vec<String> {
    let Some(OpEvent::Finished { errors, .. }) = events.last() else {
        panic!("expected Finished, got {:?}", events.last());
    };
    errors
        .iter()
        .map(|(location, _)| {
            let folder = location.path.parent().and_then(Path::file_name);
            let name = location.path.file_name().unwrap_or_default();
            Path::new(folder.unwrap_or_default())
                .join(name)
                .display()
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn errors_of_a_removal_that_ran_on_are_reported_when_the_cancel_stops_a_later_source() {
    let dir = fixture(&["t/a", "t/b", "u/c"]);
    let request = request(&dir, OpKind::Move, &["t", "u"]);
    let (cancel, b) = (request.clone(), dir.at("src/t/b"));
    let disk = Disk {
        hook: Arc::new(move |did, at| {
            if did == "removed" && at.ends_with("t/a") {
                cancel.request_cancel();
                std::fs::write(&b, "changed").unwrap();
            }
        }),
        one_disk: false,
        broken: Vec::new(),
    };
    let events = run_on(disk, request, ANY).await;
    // The changed file, and the folder that therefore couldn't go.
    assert_eq!(failed(&events), ["t/b", "src/t"]);
    assert!(said_cancelled(&events));
    assert_eq!(read(&dir, "src/t/b").as_deref(), Some("changed"));
    assert_eq!(read(&dir, "out/t/b").as_deref(), Some("new"));
    assert!(!exists(&dir, "out/u"));
}

#[tokio::test]
async fn an_error_before_a_cancel_is_reported_whichever_source_it_is_in() {
    for kind in [OpKind::Copy, OpKind::Move, OpKind::Delete] {
        for count in [2, 3] {
            for bad in 0..count {
                let what = format!("{kind:?}, source {bad} of {count}");
                let names = ["s0", "s1", "s2"].get(..count).unwrap();
                let files: Vec<String> = names
                    .iter()
                    .flat_map(|name| [format!("{name}/a"), format!("{name}/b")])
                    .collect();
                let dir = fixture(&files.iter().map(String::as_str).collect::<Vec<_>>());
                let request = request(&dir, kind, names);
                let failing = format!("s{bad}/a");
                // The cancel lands as the file fails, so `b` is never begun.
                let (hooked, step) = if kind == OpKind::Delete {
                    ("remove", "remove")
                } else {
                    ("open", "read")
                };
                let mut disk = cancel_after(&request, false, hooked, &failing);
                disk.broken = vec![(step, failing.clone())];
                let events = run_on(disk, request, ANY).await;
                assert_eq!(failed(&events), [failing], "{what}");
                for (index, name) in names.iter().enumerate() {
                    let done = index < bad;
                    let second = format!("{name}/b");
                    if kind == OpKind::Delete {
                        assert_eq!(exists(&dir, &format!("src/{second}")), !done, "{what}");
                    } else {
                        assert_eq!(exists(&dir, &format!("out/{second}")), done, "{what}");
                        let kept = kind == OpKind::Copy || !done;
                        assert_eq!(exists(&dir, &format!("src/{second}")), kept, "{what}");
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn a_partial_copy_that_cannot_be_removed_after_a_cancel_is_reported() {
    for names in [&["a"][..], &["a", "b"]] {
        let dir = fixture(names);
        let request = request(&dir, OpKind::Copy, names);
        let mut disk = cancel_after(&request, false, "open", "src/a");
        disk.broken = vec![("remove", "out/a".to_owned())];
        let events = run_on(disk, request, ANY).await;
        assert_eq!(failed(&events), ["src/a"], "{names:?}");
        assert!(exists(&dir, "out/a") && !exists(&dir, "out/b"));
    }
}

fn said_cancelled(events: &[OpEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event, OpEvent::CancelledWithErrors))
}

#[tokio::test]
async fn a_cancel_is_said_beside_errors_only_when_it_left_something_undone() {
    for kind in [OpKind::Copy, OpKind::Move, OpKind::Delete] {
        for (cancel_at, undone) in [("s0", true), ("s1", false)] {
            let dir = fixture(&["s0", "s1"]);
            let request = request(&dir, kind, &["s0", "s1"]);
            // The first source fails. The cancel lands as it does, before
            // the second is begun, or after all of the second was done.
            let (hooked, step) = match (kind, undone) {
                (OpKind::Delete, true) => ("remove", "remove"),
                (OpKind::Delete, false) => ("removed", "remove"),
                (_, true) => ("open", "read"),
                (_, false) => ("read", "read"),
            };
            let mut disk = cancel_after(&request, false, hooked, cancel_at);
            disk.broken = vec![(step, "s0".to_owned())];
            let events = run_on(disk, request, ANY).await;
            assert_eq!(failed(&events), ["src/s0"], "{kind:?} {cancel_at}");
            assert_eq!(said_cancelled(&events), undone, "{kind:?} {cancel_at}");
        }
    }
}

#[tokio::test]
async fn trashing_reports_a_failure_and_a_cancel_whichever_item_it_is_in() {
    for count in [2, 3] {
        for bad in 0..count {
            let what = format!("item {bad} of {count}");
            let names = ["s0", "s1", "s2"].get(..count).unwrap();
            let present: Vec<&str> = names
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != bad)
                .map(|(_, name)| *name)
                .collect();
            let dir = fixture(&present);
            let request = request(&dir, OpKind::Trash, names);
            // `caps` is asked once for each item, as its turn comes.
            let (cancel, asked) = (request.clone(), Mutex::new(0));
            let disk = Disk {
                hook: Arc::new(move |did, _| {
                    let mut asked = asked.lock().unwrap();
                    if did == "caps" {
                        if *asked == bad {
                            cancel.request_cancel();
                        }
                        *asked += 1;
                    }
                }),
                one_disk: false,
                broken: Vec::new(),
            };
            let events = run_on(disk, request, ANY).await;
            assert_eq!(failed(&events), [format!("src/s{bad}")], "{what}");
            assert_eq!(said_cancelled(&events), bad + 1 < count, "{what}");
            for (index, name) in names.iter().enumerate() {
                let kept = index > bad;
                assert_eq!(exists(&dir, &format!("src/{name}")), kept, "{what}");
            }
        }
    }
}

#[tokio::test]
async fn removing_the_originals_says_whether_anything_waits_behind() {
    let dir = fixture(&["t/a", "u/b"]);
    let request = request(&dir, OpKind::Move, &["t", "u"]);
    let disk = cancel_after(&request, false, "never", "");
    let more: Vec<bool> = run_on(disk, request, ANY)
        .await
        .iter()
        .filter_map(|event| match event {
            OpEvent::Removing { more, .. } => Some(*more),
            _ => None,
        })
        .collect();
    assert_eq!(more, [true, true, false, false]);
}

#[tokio::test]
async fn a_cancel_while_the_delete_is_counted_sends_no_second_total() {
    let dir = fixture(&["t/a", "t/b"]);
    let request = request(&dir, OpKind::Delete, &["t"]);
    let disk = cancel_after(&request, false, "list", "src/t");
    let events = run_on(disk, request, ANY).await;
    let totals = events
        .iter()
        .filter(|event| matches!(event, OpEvent::Started { .. }))
        .count();
    assert_eq!(totals, 1, "{events:?}");
    assert_cancelled(&events, "scan");
    assert_eq!(read(&dir, "src/t/a").as_deref(), Some("new"));
}
