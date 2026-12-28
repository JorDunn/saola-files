//! Very deep folder trees: what every operation does at the depth limit, and
//! that none of them needs stack for the depth.

use super::*;
use crate::core::vfs::{DirEvent, ReadStream, WriteSink};
use crate::modules::local::LocalBackend;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::SystemTime;

/// Stack of the threads the operations run on here: an eighth of the 2 MiB a
/// tokio worker, the thread that runs them in the app, really has.
pub(in crate::core::fs) const STACK: usize = 256 * 1024;

/// A folder for one test, removed again also when the test fails.
pub(in crate::core::fs) struct DeepDir(PathBuf);

impl DeepDir {
    pub(in crate::core::fs) fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("skid-deep-{}-{nanos:x}-{n}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        DeepDir(dir)
    }

    pub(in crate::core::fs) fn at(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    pub(in crate::core::fs) fn dir(&self, path: &str) -> PathBuf {
        let dir = self.at(path);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file(&self, path: &str, contents: &str) {
        std::fs::write(self.at(path), contents).unwrap();
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.at(path)).ok()
    }

    /// `levels` new folders inside one another, the first at `path`, and a
    /// file `end` in the last. Returns the last folder.
    pub(in crate::core::fs) fn chain(&self, path: &str, name: &str, levels: usize) -> PathBuf {
        let mut folder = self.at(path);
        std::fs::create_dir(&folder).unwrap();
        for _ in 1..levels {
            folder.push(name);
            std::fs::create_dir(&folder).unwrap();
        }
        std::fs::write(folder.join("end"), "end").unwrap();
        folder
    }
}

impl Drop for DeepDir {
    /// `remove_dir_all` keeps every folder on the way down open, and tests
    /// running side by side could run out of open files. So the folders go
    /// one at a time, and it only does the rest: paths too long to name.
    fn drop(&mut self) {
        let mut folders = vec![self.0.clone()];
        let mut next = 0;
        while let Some(folder) = folders.get(next).cloned() {
            next += 1;
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    folders.push(entry.path());
                } else {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
        for folder in folders.iter().rev() {
            let _ = std::fs::remove_dir(folder);
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Called with a folder and how many times it was listed before.
type OnList = Arc<dyn Fn(&Path, usize) + Send + Sync>;

/// The local backend as another disk: nothing can be renamed, so a Move has
/// to copy. Lists in name order.
#[derive(Clone)]
struct OtherDisk {
    on_list: OnList,
    listed: Arc<Mutex<HashMap<PathBuf, usize>>>,
    /// A hostile server: every folder below this one holds two more.
    endless: Option<PathBuf>,
}

impl OtherDisk {
    fn new(on_list: impl Fn(&Path, usize) + Send + Sync + 'static) -> Self {
        OtherDisk {
            on_list: Arc::new(on_list),
            listed: Arc::default(),
            endless: None,
        }
    }

    fn plain() -> Self {
        OtherDisk::new(|_, _| {})
    }

    fn is_endless(&self, l: &Location) -> bool {
        self.endless
            .as_ref()
            .is_some_and(|top| l.path.starts_with(top))
    }

    fn lists(&self) -> usize {
        self.listed.lock().unwrap().values().sum()
    }
}

fn folder_entry(name: &str) -> FileEntry {
    FileEntry {
        name: name.into(),
        kind: EntryKind::Directory,
        size: 0,
        modified: None,
        is_symlink: false,
        mode: None,
    }
}

#[async_trait::async_trait]
impl Backend for OtherDisk {
    fn scheme(&self) -> &'static str {
        "file"
    }
    fn caps(&self) -> Caps {
        LocalBackend::new().caps() - Caps::RENAME_IN_PLACE
    }
    async fn list(&self, l: &Location) -> Result<Vec<FileEntry>, VfsError> {
        let before = {
            let mut listed = self.listed.lock().unwrap();
            let times = listed.entry(l.path.clone()).or_default();
            *times += 1;
            *times - 1
        };
        (self.on_list)(&l.path, before);
        if self.is_endless(l) {
            return Ok(vec![folder_entry("a"), folder_entry("b")]);
        }
        let mut entries = LocalBackend::new().list(l).await?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }
    async fn metadata(&self, l: &Location) -> Result<FileEntry, VfsError> {
        if self.is_endless(l) {
            return Ok(folder_entry("a"));
        }
        LocalBackend::new().metadata(l).await
    }
    async fn read(&self, l: &Location) -> Result<ReadStream, VfsError> {
        LocalBackend::new().read(l).await
    }
    async fn write(&self, l: &Location) -> Result<WriteSink, VfsError> {
        LocalBackend::new().write(l).await
    }
    async fn same_file(&self, a: &Location, b: &Location) -> Result<bool, VfsError> {
        LocalBackend::new().same_file(a, b).await
    }
    async fn is_inside(&self, l: &Location, folder: &Location) -> Result<bool, VfsError> {
        LocalBackend::new().is_inside(l, folder).await
    }
    async fn mkdir(&self, l: &Location) -> Result<(), VfsError> {
        LocalBackend::new().mkdir(l).await
    }
    async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        LocalBackend::new().rename(from, to).await
    }
    async fn remove(&self, l: &Location) -> Result<(), VfsError> {
        LocalBackend::new().remove(l).await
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

fn request(kind: OpKind, source: &Path, dest_dir: &Path) -> OpRequest {
    let sources = vec![Location::local(source)];
    OpRequest::new(
        OpIdSource::default().alloc(),
        kind,
        sources,
        Location::local(dest_dir),
    )
}

/// Runs `request` against `disk` as the app does, on a tokio worker, with
/// [`STACK`]. Every conflict is answered Overwrite. Returns the last event.
fn run_on(disk: &OtherDisk, request: OpRequest) -> OpEvent {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_stack_size(STACK)
        .enable_all()
        .build()
        .unwrap();
    let disk = disk.clone();
    let resolve: Resolve = Arc::new(move |_| Some(Box::new(disk.clone())));
    let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    runtime.spawn(execute(request, tx, resolve));
    runtime.block_on(async {
        while let Some(event) = rx.next().await {
            match event {
                OpEvent::Conflict { mut reply, .. } => {
                    let choice = ConflictChoice::Overwrite;
                    let apply_to_all = true;
                    reply
                        .try_send(ConflictDecision {
                            choice,
                            apply_to_all,
                        })
                        .unwrap();
                }
                OpEvent::Finished { .. } | OpEvent::Cancelled => return event,
                _ => {}
            }
        }
        panic!("the operation ended without a last event");
    })
}

fn errors(last: OpEvent) -> Vec<(Location, VfsError)> {
    match last {
        OpEvent::Finished { errors, omitted: 0 } => errors,
        other => panic!("expected Finished, got {other:?}"),
    }
}

/// `source` was given up as a whole, for `reason`.
fn assert_given_up(last: OpEvent, source: &Path, reason: VfsError) {
    assert_eq!(errors(last), [(Location::local(source), reason)]);
}

#[test]
fn a_tree_as_deep_as_the_limit_is_copied_moved_and_deleted() {
    let dir = DeepDir::new();
    let (t, out) = (dir.at("t"), dir.dir("out"));
    let end = dir.chain("t", "d", MAX_WALK_DEPTH).join("end");
    let copied_end = out.join(end.strip_prefix(&dir.0).unwrap());
    let disk = OtherDisk::plain();

    let copied = run_on(&disk, request(OpKind::Copy, &t, &out));
    assert_eq!(errors(copied), []);
    assert_eq!(std::fs::read(&copied_end).unwrap(), b"end");
    assert_eq!(std::fs::read(&end).unwrap(), b"end");

    let source = vec![Location::local(out.join("t"))];
    let delete = OpRequest::removal(OpIdSource::default().alloc(), OpKind::Delete, source);
    assert_eq!(errors(run_on(&disk, delete)), []);
    assert!(!out.join("t").exists());

    let moved = run_on(&disk, request(OpKind::Move, &t, &out));
    assert_eq!(errors(moved), []);
    assert_eq!(std::fs::read(&copied_end).unwrap(), b"end");
    assert!(!t.exists());
}

#[test]
fn a_tree_one_level_deeper_is_refused_before_anything_changes() {
    let dir = DeepDir::new();
    let t = dir.at("t");
    let end = dir.chain("t", "d", MAX_WALK_DEPTH + 1).join("end");
    dir.file("t/f", "new");
    dir.dir("out/t");
    dir.file("out/t/f", "old");
    for kind in [OpKind::Copy, OpKind::Move, OpKind::Delete] {
        let last = run_on(&OtherDisk::plain(), request(kind, &t, &dir.at("out")));
        assert_given_up(last, &t, VfsError::TooDeep);
        assert_eq!(dir.read("t/f").as_deref(), Some("new"), "{kind:?}");
        assert!(end.exists(), "{kind:?}");
        assert_eq!(dir.read("out/t/f").as_deref(), Some("old"), "{kind:?}");
        assert!(!dir.at("out/t/d").exists(), "{kind:?}");
    }
}

#[test]
fn a_move_on_one_disk_takes_a_tree_of_any_depth_in_one_step() {
    let dir = DeepDir::new();
    let end = dir.chain("t", "d", MAX_WALK_DEPTH + 1).join("end");
    let out = dir.dir("out");
    let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let request = request(OpKind::Move, &dir.at("t"), &out);
    let resolve: Resolve = Arc::new(crate::modules::resolve);
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(execute(request, tx, resolve));
    assert!(matches!(rx.try_recv(), Ok(OpEvent::Moved(_))));
    assert_eq!(errors(rx.try_recv().unwrap()), []);
    assert!(out.join(end.strip_prefix(&dir.0).unwrap()).exists());
    assert!(!dir.at("t").exists());
}

#[test]
fn a_server_whose_folders_never_end_is_refused_by_the_scan() {
    let dir = DeepDir::new();
    let (t, out) = (dir.dir("t"), dir.dir("out"));
    for kind in [OpKind::Copy, OpKind::Move, OpKind::Delete] {
        let mut server = OtherDisk::plain();
        server.endless = Some(t.clone());
        let last = run_on(&server, request(kind, &t, &out));
        assert_given_up(last, &t, VfsError::TooDeep);
        assert!(server.lists() <= MAX_WALK_DEPTH, "{kind:?}: bounded work");
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "{kind:?}");
    }
}

/// A source `t` with the files `a` and `z` around the folder `m`, and an
/// `out/t` that has both names already.
fn growing_fixture() -> DeepDir {
    let dir = DeepDir::new();
    dir.dir("t/m");
    dir.dir("out/t");
    for name in ["a", "z"] {
        dir.file(&format!("t/{name}"), "new");
        dir.file(&format!("out/t/{name}"), "old");
    }
    dir
}

/// Calls `action` when `folder` is listed for the second time: the scan has
/// gone past it and the operation itself has reached it.
fn after_the_scan(folder: PathBuf, action: impl Fn() + Send + Sync + 'static) -> OtherDisk {
    OtherDisk::new(move |listed, before| {
        if listed == folder && before == 1 {
            action();
        }
    })
}

#[test]
fn a_tree_that_grows_after_the_scan_ends_the_operation_and_a_move_keeps_its_source() {
    for kind in [OpKind::Copy, OpKind::Move] {
        let dir = growing_fixture();
        dir.chain("spare", "d", MAX_WALK_DEPTH);
        let (spare, grown) = (dir.at("spare"), dir.at("t/m/d"));
        let disk = after_the_scan(dir.at("t/m"), move || {
            std::fs::rename(&spare, &grown).unwrap();
        });
        let last = run_on(&disk, request(kind, &dir.at("t"), &dir.at("out")));
        assert_given_up(last, &dir.at("t"), VfsError::TooDeep);
        for name in ["t/a", "t/z"] {
            assert_eq!(dir.read(name).as_deref(), Some("new"), "{kind:?} {name}");
        }
        assert!(dir.at("t/m/d/d").exists());
        // Answered with Overwrite before the limit, and never reached.
        assert_eq!(dir.read("out/t/a").as_deref(), Some("new"));
        assert_eq!(dir.read("out/t/z").as_deref(), Some("old"));
    }
}

#[test]
fn a_delete_stops_where_the_tree_has_grown_too_deep() {
    let dir = growing_fixture();
    dir.chain("spare", "d", MAX_WALK_DEPTH);
    let (spare, grown) = (dir.at("spare"), dir.at("t/m/d"));
    let disk = after_the_scan(dir.at("t/m"), move || {
        std::fs::rename(&spare, &grown).unwrap();
    });
    let last = run_on(&disk, request(OpKind::Delete, &dir.at("t"), &dir.at("t")));
    assert_given_up(last, &dir.at("t"), VfsError::TooDeep);
    assert!(dir.at("t/m/d/d").exists());
    assert!(dir.at("t/z").exists());
}

#[test]
fn a_file_changed_while_its_folder_is_moved_is_kept() {
    let dir = growing_fixture();
    let changed = dir.at("t/a");
    let disk = after_the_scan(dir.at("t/m"), move || {
        std::fs::write(&changed, "newer still").unwrap();
    });
    let last = run_on(&disk, request(OpKind::Move, &dir.at("t"), &dir.at("out")));
    let errors = errors(last);
    assert_eq!(errors[0].0, Location::local(dir.at("t/a")));
    assert!(errors[0].1.to_string().contains("changed"), "{errors:?}");
    assert_eq!(dir.read("t/a").as_deref(), Some("newer still"));
    assert!(!dir.at("t/z").exists() && !dir.at("t/m").exists());
    assert_eq!(dir.read("out/t/z").as_deref(), Some("new"));
}

#[test]
fn a_folder_move_cancelled_part_way_keeps_its_source() {
    let dir = growing_fixture();
    let request = request(OpKind::Move, &dir.at("t"), &dir.at("out"));
    let cancel = request.cancel.clone();
    let disk = after_the_scan(dir.at("t/m"), move || cancel.store(true, Ordering::Relaxed));
    assert!(matches!(run_on(&disk, request), OpEvent::Cancelled));
    assert_eq!(dir.read("t/a").as_deref(), Some("new"));
    assert_eq!(dir.read("t/z").as_deref(), Some("new"));
}

#[test]
fn a_tree_whose_paths_are_too_long_is_refused_before_anything_changes() {
    let long = "n".repeat(200);
    // The source's own paths are too long; it takes a rename to make one.
    let own = DeepDir::new();
    let inner = own.chain("t", &long, 15);
    own.chain("spare", &long, 10);
    std::fs::rename(own.at("spare"), inner.join(&long)).unwrap();
    own.dir("out");
    // The source is fine, but its paths would be too long at the destination.
    let there = DeepDir::new();
    there.chain("t", &long, 15);
    there.dir(&format!(
        "out/{long}/{long}/{long}/{long}/{long}/{long}/{long}"
    ));
    let deep_out = there.at(&format!(
        "out/{long}/{long}/{long}/{long}/{long}/{long}/{long}"
    ));

    for (dir, out) in [(&own, own.at("out")), (&there, deep_out)] {
        let t = dir.at("t");
        let mut kinds = vec![OpKind::Copy, OpKind::Move];
        if out == own.at("out") {
            kinds.push(OpKind::Delete);
        }
        for kind in kinds {
            let last = run_on(&OtherDisk::plain(), request(kind, &t, &out));
            assert_given_up(last, &t, VfsError::PathTooLong);
            assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "{kind:?}");
            assert!(t.join(&long).exists(), "{kind:?}");
        }
    }
}
