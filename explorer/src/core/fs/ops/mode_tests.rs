//! Permissions of what is copied or moved.

use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;

use super::*;
use crate::core::fs::entry::FileEntry;
use crate::core::fs::undo::{UndoEntry, UndoStack, apply_step, identify};
use crate::core::vfs::{DirEvent, ReadStream, WriteSink};
use crate::modules::local::LocalBackend;

/// A fresh folder, removed with everything in it, whatever its modes.
struct Scratch(PathBuf);

impl Scratch {
    fn under(base: &Path) -> Option<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("skidbladnir-modes-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir).ok()?;
        Some(Scratch(dir))
    }

    fn new() -> Self {
        Scratch::under(&std::env::temp_dir()).expect("a scratch folder")
    }

    fn at(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    fn dir(&self, path: &str, mode: u32) -> PathBuf {
        let dir = self.at(path);
        std::fs::create_dir_all(&dir).unwrap();
        chmod(&dir, mode);
        dir
    }

    fn file(&self, path: &str, mode: u32) -> PathBuf {
        let file = self.at(path);
        std::fs::write(&file, path).unwrap();
        chmod(&file, mode);
        file
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let mut folders = vec![self.0.clone()];
        while let Some(folder) = folders.pop() {
            let open = std::fs::Permissions::from_mode(0o700);
            let _ = std::fs::set_permissions(&folder, open);
            for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    folders.push(entry.path());
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

/// The umask of this process, which tests never change.
fn umask() -> u32 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|line| line.strip_prefix("Umask:"));
    u32::from_str_radix(line.unwrap().trim(), 8).unwrap()
}

/// `kind` of `sources` into `dest`, every question answered with `choice`.
async fn paste(
    kind: OpKind,
    sources: &[&Path],
    dest: &Path,
    choice: ConflictChoice,
) -> Vec<(Location, VfsError)> {
    let request = OpRequest::new(
        OpIdSource::default().alloc(),
        kind,
        sources.iter().map(|path| Location::local(*path)).collect(),
        Location::local(dest),
    );
    finish(run(&request), choice).await
}

async fn finish(
    mut events: BoxStream<'static, OpEvent>,
    choice: ConflictChoice,
) -> Vec<(Location, VfsError)> {
    while let Some(event) = events.next().await {
        match event {
            OpEvent::Conflict { mut reply, .. } => {
                let decision = ConflictDecision {
                    choice,
                    apply_to_all: false,
                };
                reply.try_send(decision).unwrap();
            }
            OpEvent::LinkConflict { mut reply, .. } => {
                let decision = LinkDecision {
                    choice: LinkChoice::Overwrite,
                    apply_to_all: false,
                };
                reply.try_send(decision).unwrap();
            }
            OpEvent::Finished { errors, .. } => return errors,
            OpEvent::Cancelled => return Vec::new(),
            _ => {}
        }
    }
    panic!("the op never finished");
}

/// A source folder in the temporary folder and a destination on another
/// filesystem. `None` where the machine has no second one.
fn two_disks() -> Option<(Scratch, Scratch)> {
    let here = Scratch::new();
    let away = Scratch::under(Path::new("/dev/shm"));
    let device = |dir: &Path| std::fs::metadata(dir).unwrap().dev();
    match away {
        Some(away) if device(&away.0) != device(&here.0) => Some((here, away)),
        _ => {
            eprintln!("skipped: no second filesystem at /dev/shm");
            None
        }
    }
}

#[tokio::test]
async fn a_move_to_another_disk_keeps_the_modes_of_files_and_folders() {
    let Some((src, dst)) = two_disks() else {
        return;
    };
    src.dir("tree", 0o700);
    src.dir("tree/shared", 0o775);
    src.file("tree/private", 0o600);
    src.file("tree/script", 0o750);
    src.file("tree/readonly", 0o444);
    src.file("tree/shared/open", 0o666);
    src.file("setid", 0o6755);
    let sources = [src.at("tree"), src.at("setid")];
    let sources: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();

    let errors = paste(OpKind::Move, &sources, &dst.0, ConflictChoice::Skip).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("tree")), 0o700);
    assert_eq!(mode(&dst.at("tree/shared")), 0o775);
    assert_eq!(mode(&dst.at("tree/private")), 0o600);
    assert_eq!(mode(&dst.at("tree/script")), 0o750);
    assert_eq!(mode(&dst.at("tree/readonly")), 0o444);
    assert_eq!(mode(&dst.at("tree/shared/open")), 0o666);
    assert_eq!(mode(&dst.at("setid")), 0o755, "set-id bits are not kept");
    assert!(!src.at("tree").exists());
}

#[tokio::test]
async fn a_copy_keeps_the_modes_cut_by_the_umask_and_without_set_id_bits() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("tree", 0o700);
    src.dir("tree/sticky", 0o1777);
    src.file("tree/script", 0o755);
    src.file("tree/private", 0o600);
    src.file("tree/setid", 0o6777);

    let errors = paste(
        OpKind::Copy,
        &[&src.at("tree")],
        &dst.0,
        ConflictChoice::Skip,
    )
    .await;

    assert!(errors.is_empty(), "{errors:?}");
    let cut = !umask();
    assert_eq!(mode(&dst.at("tree")), 0o700 & cut);
    assert_eq!(mode(&dst.at("tree/sticky")), 0o777 & cut);
    assert_eq!(mode(&dst.at("tree/script")), 0o755 & cut);
    assert_eq!(mode(&dst.at("tree/private")), 0o600 & cut);
    assert_eq!(mode(&dst.at("tree/setid")), 0o777 & cut);
}

#[tokio::test]
async fn a_folder_without_write_permission_is_filled_and_then_gets_its_mode() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("ro", 0o755);
    src.dir("ro/inner", 0o755);
    src.file("ro/inner/f", 0o644);
    chmod(&src.at("ro/inner"), 0o555);
    chmod(&src.at("ro"), 0o555);

    let errors = paste(OpKind::Copy, &[&src.at("ro")], &dst.0, ConflictChoice::Skip).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("ro")), 0o555 & !umask());
    assert_eq!(mode(&dst.at("ro/inner")), 0o555 & !umask());
    assert!(dst.at("ro/inner/f").exists());
}

#[tokio::test]
async fn a_folder_that_cannot_be_read_leaves_a_closed_folder_behind() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("blind", 0o300);
    if std::fs::read_dir(src.at("blind")).is_ok() {
        return; // root reads it anyway
    }

    let errors = paste(
        OpKind::Copy,
        &[&src.at("blind")],
        &dst.0,
        ConflictChoice::Skip,
    )
    .await;

    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(mode(&dst.at("blind")) & 0o077, 0);
}

#[tokio::test]
async fn a_copy_that_replaces_a_link_gets_the_mode_of_any_other_copy() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.file("f", 0o755);
    let target = dst.file("target", 0o640);
    symlink(&target, dst.at("f")).unwrap();

    let errors = paste(
        OpKind::Copy,
        &[&src.at("f")],
        &dst.0,
        ConflictChoice::Overwrite,
    )
    .await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("f")), 0o755 & !umask());
    assert_eq!(mode(&target), 0o640, "what the link led to is untouched");
}

#[tokio::test]
async fn a_folder_that_replaces_a_link_gets_the_mode_of_the_folder() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d", 0o700);
    src.file("d/f", 0o600);
    let target = dst.dir("target", 0o755);
    symlink(&target, dst.at("d")).unwrap();

    let errors = paste(OpKind::Copy, &[&src.at("d")], &dst.0, ConflictChoice::Skip).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("d")), 0o700 & !umask());
    assert_eq!(mode(&target), 0o755);
}

#[tokio::test]
async fn an_overwriting_copy_keeps_the_destinations_mode() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.file("f", 0o755);
    dst.file("f", 0o640);

    let errors = paste(
        OpKind::Copy,
        &[&src.at("f")],
        &dst.0,
        ConflictChoice::Overwrite,
    )
    .await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("f")), 0o640);
}

#[tokio::test]
async fn an_overwriting_move_to_another_disk_keeps_the_moved_files_mode() {
    let Some((src, dst)) = two_disks() else {
        return;
    };
    src.file("f", 0o600);
    dst.file("f", 0o644);

    let errors = paste(
        OpKind::Move,
        &[&src.at("f")],
        &dst.0,
        ConflictChoice::Overwrite,
    )
    .await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("f")), 0o600);
}

#[tokio::test]
async fn a_folder_that_is_merged_into_keeps_its_own_mode() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d", 0o700);
    src.file("d/f", 0o600);
    dst.dir("d", 0o755);

    let errors = paste(OpKind::Copy, &[&src.at("d")], &dst.0, ConflictChoice::Skip).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("d")), 0o755);
    assert_eq!(mode(&dst.at("d/f")), 0o600);
}

#[tokio::test]
async fn a_link_copied_as_its_file_gets_the_mode_of_that_file() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    let target = src.file("target", 0o600);
    symlink(&target, src.at("link")).unwrap();

    let errors = paste(
        OpKind::Copy,
        &[&src.at("link")],
        &dst.0,
        ConflictChoice::Skip,
    )
    .await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("link")), 0o600 & !umask());
}

#[tokio::test]
async fn keeping_both_gives_the_new_copy_the_mode_of_the_original() {
    let dir = Scratch::new();
    dir.file("f", 0o750);
    dir.dir("d", 0o700);

    let sources = [dir.at("f"), dir.at("d")];
    let sources: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
    let errors = paste(OpKind::Copy, &sources, &dir.0, ConflictChoice::RenameCopy).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dir.at("f (copy)")), 0o750 & !umask());
    assert_eq!(mode(&dir.at("d (copy)")), 0o700 & !umask());
}

/// The local backend as another disk (nothing can be renamed), with faults.
#[derive(Clone, Default)]
struct Dest {
    /// Like FAT: what is made is open to others, and no mode can be set.
    no_permissions: bool,
    /// Like a server that refuses to set a mode.
    refuses: bool,
    /// Like a server that reports no modes.
    hides_modes: bool,
    /// Cancels the operation as soon as a file was opened for writing.
    cancel: Option<Arc<AtomicBool>>,
    /// Each file opened for writing: its mode and its folder's, then.
    seen: Arc<Mutex<Vec<(PathBuf, u32, u32)>>>,
}

fn denied(at: &Location) -> VfsError {
    VfsError::PermissionDenied {
        location: at.to_string(),
    }
}

#[async_trait]
impl Backend for Dest {
    fn scheme(&self) -> &'static str {
        "file"
    }
    fn caps(&self) -> Caps {
        match self.refuses {
            true => LocalBackend::new().caps() - Caps::LOCAL_PATH,
            false => LocalBackend::new().caps(),
        }
    }
    async fn list(&self, l: &Location) -> Result<Vec<FileEntry>, VfsError> {
        LocalBackend::new().list(l).await
    }
    async fn metadata(&self, l: &Location) -> Result<FileEntry, VfsError> {
        let mut entry = LocalBackend::new().metadata(l).await?;
        if self.hides_modes {
            entry.mode = None;
        }
        Ok(entry)
    }
    async fn read(&self, l: &Location) -> Result<ReadStream, VfsError> {
        LocalBackend::new().read(l).await
    }
    async fn write(&self, l: &Location) -> Result<WriteSink, VfsError> {
        LocalBackend::new().write(l).await
    }
    async fn write_with(
        &self,
        l: &Location,
        mut options: WriteOptions,
    ) -> Result<WriteSink, VfsError> {
        options.owner_only &= !self.no_permissions;
        let sink = LocalBackend::new().write_with(l, options).await?;
        let folder = l.path.parent().map_or(0, mode);
        self.seen
            .lock()
            .unwrap()
            .push((l.path.clone(), mode(&l.path), folder));
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        Ok(sink)
    }
    async fn same_file(&self, a: &Location, b: &Location) -> Result<bool, VfsError> {
        LocalBackend::new().same_file(a, b).await
    }
    async fn is_inside(&self, l: &Location, folder: &Location) -> Result<bool, VfsError> {
        LocalBackend::new().is_inside(l, folder).await
    }
    async fn real_path(&self, l: &Location) -> Result<Location, VfsError> {
        LocalBackend::new().real_path(l).await
    }
    async fn mkdir(&self, l: &Location) -> Result<(), VfsError> {
        LocalBackend::new().mkdir(l).await
    }
    async fn mkdir_private(&self, l: &Location) -> Result<(), VfsError> {
        match self.no_permissions {
            true => LocalBackend::new().mkdir(l).await,
            false => LocalBackend::new().mkdir_private(l).await,
        }
    }
    async fn rename(&self, from: &Location, _: &Location) -> Result<(), VfsError> {
        Err(VfsError::CrossDevice {
            message: from.to_string(),
        })
    }
    async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        self.rename(from, to).await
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
        match self.no_permissions || self.refuses {
            true => Err(denied(l)),
            false => LocalBackend::new().set_permissions(l, mode).await,
        }
    }
    async fn set_permissions_nofollow(&self, l: &Location, mode: u32) -> Result<(), VfsError> {
        match self.no_permissions || self.refuses {
            true => Err(denied(l)),
            false => LocalBackend::new().set_permissions_nofollow(l, mode).await,
        }
    }
    fn watch(&self, _: &Location) -> Option<BoxStream<'static, DirEvent>> {
        None
    }
}

/// [`paste`] onto `disk`, with what the Move wrote down.
async fn paste_on(
    disk: Dest,
    kind: OpKind,
    sources: &[&Path],
    dest: &Path,
) -> (Vec<(Location, VfsError)>, Option<MoveRecord>) {
    let request = OpRequest::new(
        OpIdSource::default().alloc(),
        kind,
        sources.iter().map(|path| Location::local(*path)).collect(),
        Location::local(dest),
    );
    let cancel = disk.cancel.clone();
    let request = OpRequest {
        cancel: cancel.unwrap_or_else(|| request.cancel.clone()),
        ..request
    };
    let resolve = move |_: &Location| Some(Box::new(disk.clone()) as Box<dyn Backend>);
    let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    tokio::spawn(execute(request, tx, Arc::new(resolve)));
    let mut record = None;
    while let Some(event) = rx.next().await {
        match event {
            OpEvent::Moved(moved) => record = Some(moved),
            OpEvent::Finished { errors, .. } => return (errors, record),
            OpEvent::Cancelled => return (Vec::new(), record),
            _ => {}
        }
    }
    panic!("the op never finished");
}

/// A folder `tree` with a private file and a script, and a folder to put it in.
fn tree() -> (Scratch, Scratch) {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("tree", 0o755);
    src.file("tree/private", 0o600);
    src.file("tree/script", 0o755);
    (src, dst)
}

#[tokio::test]
async fn what_is_being_written_is_closed_to_others() {
    let (src, dst) = tree();
    let disk = Dest::default();
    let seen = disk.seen.clone();

    let (errors, _) = paste_on(disk, OpKind::Copy, &[&src.at("tree")], &dst.0).await;

    assert!(errors.is_empty(), "{errors:?}");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for (path, file, folder) in seen.iter() {
        assert_eq!((file & 0o077, folder & 0o077), (0, 0), "{path:?}");
    }
    assert_eq!(mode(&dst.at("tree/script")), 0o755 & !umask());
}

#[tokio::test]
async fn a_cancelled_copy_leaves_only_closed_folders() {
    let (src, dst) = tree();
    let disk = Dest {
        cancel: Some(Arc::default()),
        ..Dest::default()
    };

    paste_on(disk, OpKind::Copy, &[&src.at("tree")], &dst.0).await;

    assert_eq!(mode(&dst.at("tree")) & 0o077, 0);
    assert_eq!(std::fs::read_dir(dst.at("tree")).unwrap().count(), 0);
}

#[tokio::test]
async fn a_disk_without_permissions_is_no_error() {
    let (src, dst) = tree();
    let disk = Dest {
        no_permissions: true,
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&src.at("tree")], &dst.0).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert!(dst.at("tree/private").exists());
    assert!(!src.at("tree").exists());
}

#[tokio::test]
async fn a_refused_mode_is_told_once_and_leaves_the_copy_closed() {
    let (src, dst) = tree();
    let disk = Dest {
        refuses: true,
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&src.at("tree")], &dst.0).await;

    let [(_, error)] = errors.as_slice() else {
        panic!("one notice for the operation: {errors:?}");
    };
    assert!(error.to_string().contains("2 items"), "{error}");
    assert_eq!(mode(&dst.at("tree/private")) & 0o077, 0);
    assert_eq!(mode(&dst.at("tree/script")) & 0o077, 0);
    assert_eq!(mode(&dst.at("tree")) & 0o077, 0);
    assert!(!src.at("tree").exists(), "what it holds has arrived");
}

#[tokio::test]
async fn an_original_without_a_known_mode_is_copied_closed() {
    let (src, dst) = tree();
    let disk = Dest {
        hides_modes: true,
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Copy, &[&src.at("tree")], &dst.0).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("tree")) & 0o077, 0);
    assert_eq!(mode(&dst.at("tree/script")) & 0o077, 0);
}

#[tokio::test]
async fn a_mode_is_never_set_through_a_link() {
    let dir = Scratch::new();
    let target = dir.file("target", 0o644);
    symlink(&target, dir.at("link")).unwrap();
    let link = Location::local(dir.at("link"));

    let set = LocalBackend::new()
        .set_permissions_nofollow(&link, 0o600)
        .await;

    assert!(matches!(set, Err(VfsError::Other { .. })), "{set:?}");
    assert_eq!(mode(&target), 0o644);
}

#[tokio::test]
async fn undoing_a_move_of_folders_to_another_disk_gives_them_their_modes_again() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    // The originals can only be removed from folders that can be written to.
    src.dir("a/b", 0o700);
    chmod(&src.at("a"), 0o755);
    let (errors, record) = paste_on(Dest::default(), OpKind::Move, &[&src.at("a")], &dst.0).await;
    assert!(errors.is_empty(), "{errors:?}");
    // As the Move of an empty read-only folder leaves it.
    chmod(&dst.at("a"), 0o555);

    let entry = UndoEntry::Move(record.expect("a record"));
    let mut stack = UndoStack::new();
    let id = stack.push(entry.clone());
    stack.record(id, identify(entry).await);
    let applied = apply_step(stack.pop_step().unwrap()).await;

    assert!(applied.result.is_ok(), "{:?}", applied.result);
    assert_eq!(mode(&src.at("a")), 0o755);
    assert_eq!(mode(&src.at("a/b")), 0o700);
    assert!(!dst.at("a").exists());
}
