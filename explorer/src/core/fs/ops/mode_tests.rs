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
use crate::test_dir::TestDir;

/// A [`TestDir`] to put files and folders with chosen modes in.
pub(super) struct Scratch(pub(super) TestDir);

impl Scratch {
    pub(super) fn new() -> Self {
        Scratch(TestDir::new("modes"))
    }

    pub(super) fn at(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    pub(super) fn dir(&self, path: &str, mode: u32) -> PathBuf {
        let dir = self.at(path);
        std::fs::create_dir_all(&dir).unwrap();
        chmod(&dir, mode);
        dir
    }

    pub(super) fn file(&self, path: &str, mode: u32) -> PathBuf {
        let file = self.at(path);
        std::fs::write(&file, path).unwrap();
        chmod(&file, mode);
        file
    }
}

pub(super) fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

pub(super) fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

/// The umask of this process, which tests never change.
pub(super) fn umask() -> u32 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|line| line.strip_prefix("Umask:"));
    u32::from_str_radix(line.unwrap().trim(), 8).unwrap()
}

/// `kind` of `sources` into `dest`, every question answered with `choice`.
pub(super) async fn paste(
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
pub(super) fn two_disks() -> Option<(Scratch, Scratch)> {
    let here = Scratch::new();
    let away = TestDir::on_another_disk(&here.0, "modes-away");
    if away.is_none() {
        eprintln!("skipped: no second filesystem at /dev/shm");
    }
    Some((here, Scratch(away?)))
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
pub(super) struct Dest {
    /// Like FAT: what is made is open to others, and no mode can be set.
    pub(super) no_permissions: bool,
    /// Like a server that refuses to set a mode.
    pub(super) refuses: bool,
    /// Like a server that reports no modes.
    pub(super) hides_modes: bool,
    /// The same for what is under one folder only.
    pub(super) hides_modes_in: Option<PathBuf>,
    /// Cancels the operation as soon as a file was opened for writing.
    pub(super) cancel: Option<Arc<AtomicBool>>,
    /// The name of the one file whose opening cancels; any if `None`.
    pub(super) cancel_at: Option<&'static str>,
    /// Like a server that leaves new folders open to others.
    pub(super) open_folders: bool,
    /// Like a server that ignores the mode a file is to be created with.
    pub(super) open_files: bool,
    /// Changes modes as soon as a file was opened for writing.
    pub(super) meanwhile: Vec<(PathBuf, u32)>,
    /// The name of the one file whose opening does that, and
    /// [`Self::replaces`]; any if `None`.
    pub(super) meanwhile_at: Option<&'static str>,
    /// A folder that is moved aside, and one with this mode put at its name,
    /// as soon as a file was opened for writing.
    pub(super) replaces: Option<(PathBuf, u32)>,
    /// A folder that is moved aside when [`Self::meanwhile`] would act.
    pub(super) takes_away: Option<PathBuf>,
    /// Changes a mode right before the file of this name is removed.
    pub(super) removing: Option<(&'static str, PathBuf, u32)>,
    /// Like a server that says it set a mode and did not.
    pub(super) ignores_modes: bool,
    /// The rename that would put a finished temporary file in place fails.
    pub(super) fails_placing: bool,
    /// Each file opened for writing: its mode and its folder's, then.
    pub(super) seen: Arc<Mutex<Vec<(PathBuf, u32, u32)>>>,
    /// Like a disk or server that refuses to set a time.
    pub(super) no_times: bool,
    /// Writes to a file, and gives it this time, as soon as one was opened
    /// for writing.
    pub(super) grows: Option<(PathBuf, SystemTime)>,
    /// A rename that may replace is done, also into another folder, and its
    /// answer lost.
    pub(super) loses_renames: bool,
    /// Like a server reached under a second name: two paths to one file are
    /// not known to be that.
    pub(super) blind: bool,
    /// The time this file is shown with until one is set on it, as when it is
    /// written again within the same second.
    pub(super) clock: Option<(PathBuf, SystemTime)>,
    /// A time was set on the file of [`Self::clock`].
    pub(super) stamped: Arc<AtomicBool>,
    /// Written to a file, with its time, while a question is open.
    pub(super) asked: Option<(PathBuf, &'static str, SystemTime)>,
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
        match self.refuses || self.ignores_modes {
            true => LocalBackend::new().caps() - Caps::LOCAL_PATH,
            false => LocalBackend::new().caps(),
        }
    }
    async fn list(&self, l: &Location) -> Result<Vec<FileEntry>, VfsError> {
        let mut entries = LocalBackend::new().list(l).await?;
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }
    async fn metadata(&self, l: &Location) -> Result<FileEntry, VfsError> {
        let mut entry = LocalBackend::new().metadata(l).await?;
        let hidden = self.hides_modes_in.as_ref();
        if self.hides_modes || hidden.is_some_and(|folder| l.path.starts_with(folder)) {
            entry.mode = None;
        }
        if let Some((path, time)) = &self.clock
            && !self.stamped.load(Ordering::Relaxed)
            && std::fs::canonicalize(&l.path).is_ok_and(|real| real == *path)
        {
            entry.modified = Some(*time);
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
        options.owner_only &= !(self.no_permissions || self.open_files);
        let sink = LocalBackend::new().write_with(l, options).await?;
        let folder = l.path.parent().map_or(0, mode);
        self.seen
            .lock()
            .unwrap()
            .push((l.path.clone(), mode(&l.path), folder));
        if let Some(cancel) = &self.cancel
            && self
                .cancel_at
                .is_none_or(|name| l.path.file_name() == Some(name.as_ref()))
        {
            cancel.store(true, Ordering::Relaxed);
        }
        if self
            .meanwhile_at
            .is_none_or(|name| l.path.file_name() == Some(name.as_ref()))
        {
            for (path, mode) in &self.meanwhile {
                chmod(path, *mode);
            }
            if let Some(path) = &self.takes_away {
                let _ = std::fs::rename(path, path.with_extension("aside"));
            }
            if let Some((path, mode)) = &self.replaces {
                let aside = path.with_extension("aside");
                if !aside.exists() {
                    std::fs::rename(path, aside).unwrap();
                    std::fs::create_dir(path).unwrap();
                    chmod(path, *mode);
                }
            }
        }
        if let Some((path, time)) = &self.grows {
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            std::io::Write::write_all(&mut file, b" and more").unwrap();
            file.set_modified(*time).unwrap();
        }
        Ok(sink)
    }
    async fn same_file(&self, a: &Location, b: &Location) -> Result<bool, VfsError> {
        match self.blind {
            true => Ok(a == b),
            false => LocalBackend::new().same_file(a, b).await,
        }
    }
    async fn is_inside(&self, l: &Location, folder: &Location) -> Result<bool, VfsError> {
        match self.blind {
            true => Ok(l.path.starts_with(&folder.path)),
            false => LocalBackend::new().is_inside(l, folder).await,
        }
    }
    async fn real_path(&self, l: &Location) -> Result<Location, VfsError> {
        match self.blind {
            true => Err(VfsError::Unsupported {
                operation: String::new(),
            }),
            false => LocalBackend::new().real_path(l).await,
        }
    }
    async fn mkdir(&self, l: &Location) -> Result<(), VfsError> {
        LocalBackend::new().mkdir(l).await
    }
    async fn mkdir_private(&self, l: &Location) -> Result<(), VfsError> {
        match self.no_permissions || self.open_folders {
            true => LocalBackend::new().mkdir(l).await,
            false => LocalBackend::new().mkdir_private(l).await,
        }
    }
    // Within one folder a rename works: that is how a link is replaced.
    async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        let is_temporary = from
            .path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(PARTIAL_PREFIX));
        if self.fails_placing && is_temporary {
            return Err(denied(from));
        }
        if from.path.parent() == to.path.parent() || self.loses_renames {
            LocalBackend::new().rename(from, to).await?;
            return match self.loses_renames {
                true => Err(denied(from)),
                false => Ok(()),
            };
        }
        Err(VfsError::CrossDevice {
            message: from.to_string(),
        })
    }
    async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        if from.path.parent() == to.path.parent() {
            return LocalBackend::new().rename_noreplace(from, to).await;
        }
        Err(VfsError::CrossDevice {
            message: from.to_string(),
        })
    }
    async fn symlink(&self, target: &Path, link: &Location) -> Result<(), VfsError> {
        LocalBackend::new().symlink(target, link).await
    }
    async fn read_link(&self, l: &Location) -> Result<LinkTarget, VfsError> {
        LocalBackend::new().read_link(l).await
    }
    async fn remove(&self, l: &Location) -> Result<(), VfsError> {
        if let Some((name, path, mode)) = &self.removing
            && l.path.file_name() == Some(name.as_ref())
        {
            chmod(path, *mode);
        }
        LocalBackend::new().remove(l).await
    }
    async fn set_times(
        &self,
        l: &Location,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> Result<(), VfsError> {
        match self.no_times {
            true => Err(denied(l)),
            false => {
                if let Some((path, _)) = &self.clock
                    && std::fs::canonicalize(&l.path).is_ok_and(|real| real == *path)
                {
                    self.stamped.store(true, Ordering::Relaxed);
                }
                LocalBackend::new().set_times(l, accessed, modified).await
            }
        }
    }
    async fn set_permissions(&self, l: &Location, mode: u32) -> Result<(), VfsError> {
        if self.ignores_modes {
            return Ok(());
        }
        match self.no_permissions || self.refuses {
            true => Err(denied(l)),
            false => LocalBackend::new().set_permissions(l, mode).await,
        }
    }
    async fn set_permissions_nofollow(&self, l: &Location, mode: u32) -> Result<(), VfsError> {
        if self.ignores_modes {
            return Ok(());
        }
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
pub(super) async fn paste_on(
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
    let asked = disk.asked.clone();
    let resolve = move |_: &Location| Some(Box::new(disk.clone()) as Box<dyn Backend>);
    let (tx, mut rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    tokio::spawn(execute(request, tx, Arc::new(resolve)));
    let mut record = None;
    while let Some(event) = rx.next().await {
        match event {
            OpEvent::LinkConflict { mut reply, .. } => {
                let decision = LinkDecision {
                    choice: LinkChoice::Overwrite,
                    apply_to_all: false,
                };
                reply.try_send(decision).unwrap();
            }
            OpEvent::Conflict { mut reply, .. } => {
                if let Some((path, contents, time)) = &asked {
                    std::fs::write(path, contents).unwrap();
                    let file = std::fs::File::open(path).unwrap();
                    file.set_modified(*time).unwrap();
                }
                let decision = ConflictDecision {
                    choice: ConflictChoice::Overwrite,
                    apply_to_all: false,
                };
                reply.try_send(decision).unwrap();
            }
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

/// The names in `folder`.
pub(super) fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A folder `d` with a read-only folder in it, and a link `d` to replace.
fn read_only_within() -> (Scratch, Scratch) {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d/ro", 0o755);
    src.file("d/ro/f", 0o644);
    chmod(&src.at("d/ro"), 0o555);
    src.file("d/zz", 0o644);
    let target = dst.dir("target", 0o755);
    symlink(&target, dst.at("d")).unwrap();
    (src, dst)
}

#[tokio::test]
async fn a_folder_that_could_not_replace_a_link_is_cleared_away_whole() {
    let (src, dst) = read_only_within();
    chmod(&src.at("d/zz"), 0o000);
    if std::fs::read(src.at("d/zz")).is_ok() {
        return; // root reads it anyway
    }

    let errors = paste(OpKind::Copy, &[&src.at("d")], &dst.0, ConflictChoice::Skip).await;

    assert_eq!(names(&dst.0), ["d", "target"], "{errors:?}");
}

#[tokio::test]
async fn a_cancelled_replacement_of_a_link_is_cleared_away_whole() {
    for cancel_at in ["f", "zz"] {
        let (src, dst) = read_only_within();
        let disk = Dest {
            cancel: Some(Arc::default()),
            cancel_at: Some(cancel_at),
            ..Dest::default()
        };

        let (errors, _) = paste_on(disk, OpKind::Copy, &[&src.at("d")], &dst.0).await;

        assert_eq!(names(&dst.0), ["d", "target"], "{cancel_at}: {errors:?}");
    }
}

#[tokio::test]
async fn folders_that_replaced_a_link_get_their_modes_in_its_place() {
    let (src, dst) = read_only_within();

    let errors = paste(OpKind::Copy, &[&src.at("d")], &dst.0, ConflictChoice::Skip).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("d")), 0o755 & !umask());
    assert_eq!(mode(&dst.at("d/ro")), 0o555 & !umask());
}

pub(super) fn said(errors: &[(Location, VfsError)]) -> String {
    let said: Vec<_> = errors.iter().map(|(_, err)| err.to_string()).collect();
    said.join("; ")
}

#[tokio::test]
async fn a_private_folder_that_stays_open_keeps_its_original() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("private", 0o700);
    src.file("private/readable", 0o644);
    src.file("private/secret", 0o600);
    src.file("open", 0o755);
    let disk = Dest {
        refuses: true,
        open_folders: true,
        ..Dest::default()
    };

    let sources = [src.at("private"), src.at("open")];
    let sources: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
    let (errors, _) = paste_on(disk, OpKind::Move, &sources, &dst.0).await;

    assert_eq!(names(&src.at("private")), ["readable", "secret"]);
    let said = said(&errors);
    assert!(said.contains("original was kept"), "{said}");
    assert!(!said.contains("to you only"), "{said}");
    assert!(!src.at("open").exists(), "nothing more open than it was");
}

#[tokio::test]
async fn a_private_file_that_stays_open_keeps_its_original() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.file("secret", 0o600);
    dst.file("secret", 0o644);
    src.file("other", 0o600);
    let disk = Dest {
        refuses: true,
        open_files: true,
        ..Dest::default()
    };

    let sources = [src.at("secret"), src.at("other")];
    let sources: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
    let (errors, record) = paste_on(disk, OpKind::Move, &sources, &dst.0).await;

    assert!(src.at("other").exists());
    assert!(record.is_none(), "nothing was taken away: {record:?}");
    let said = said(&errors);
    assert!(said.contains("originals were kept"), "{said}");
}

#[tokio::test]
async fn a_copy_that_stays_open_is_said_to_be() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.file("secret", 0o600);
    let disk = Dest {
        refuses: true,
        open_files: true,
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Copy, &[&src.at("secret")], &dst.0).await;

    let said = said(&errors);
    assert!(said.contains("others may be able to open it"), "{said}");
}

#[tokio::test]
async fn a_folder_made_in_a_shared_folder_keeps_its_group_bit() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d/inner", 0o755);
    let shared = dst.dir("shared", 0o2775);

    let errors = paste(OpKind::Copy, &[&src.at("d")], &shared, ConflictChoice::Skip).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&shared.join("d")) & 0o2000, 0o2000);
    assert_eq!(mode(&shared.join("d/inner")) & 0o2000, 0o2000);
}

#[tokio::test]
async fn a_file_made_private_during_the_move_keeps_its_original() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    let file = src.file("f", 0o644);
    let disk = Dest {
        meanwhile: vec![(file.clone(), 0o600)],
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&file], &dst.0).await;

    assert!(file.exists());
    let said = said(&errors);
    assert!(said.contains("more private"), "{said}");
}

#[tokio::test]
async fn a_folder_made_private_during_the_move_arrives_private() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    let folder = src.dir("d", 0o755);
    src.file("d/f", 0o644);
    let disk = Dest {
        meanwhile: vec![(folder.clone(), 0o700)],
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&folder], &dst.0).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("d")), 0o700);
}

/// A Move of the empty folders `a/b` whose `a` then lost its write bit, and
/// the undo of it, not yet run.
async fn moved_into_a_read_only_folder() -> (Scratch, Scratch, UndoStack) {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("a/b", 0o755);
    let (errors, record) = paste_on(Dest::default(), OpKind::Move, &[&src.at("a")], &dst.0).await;
    assert!(errors.is_empty(), "{errors:?}");
    chmod(&dst.at("a"), 0o555);
    let entry = UndoEntry::Move(record.expect("a record"));
    let mut stack = UndoStack::new();
    let id = stack.push(entry.clone());
    stack.record(id, identify(entry).await);
    (src, dst, stack)
}

#[tokio::test]
async fn an_undo_leaves_the_mode_of_a_folder_that_took_the_name() {
    let (_src, dst, mut stack) = moved_into_a_read_only_folder().await;
    chmod(&dst.at("a"), 0o755);
    std::fs::rename(dst.at("a"), dst.at("elsewhere")).unwrap();
    dst.dir("a/b", 0o755);
    chmod(&dst.at("a"), 0o555);

    let applied = apply_step(stack.pop_step().unwrap()).await;

    assert!(applied.result.is_err());
    assert_eq!(mode(&dst.at("a")), 0o555);
}

#[tokio::test]
async fn an_undo_that_cannot_remove_a_folder_leaves_the_mode_around_it() {
    let (_src, dst, mut stack) = moved_into_a_read_only_folder().await;
    chmod(&dst.at("a"), 0o755);
    dst.file("a/b/new", 0o644);
    chmod(&dst.at("a"), 0o555);

    let applied = apply_step(stack.pop_step().unwrap()).await;

    assert!(applied.result.is_err());
    assert_eq!(mode(&dst.at("a")), 0o555);
}

#[tokio::test]
async fn an_overwriting_copy_of_an_unknown_mode_keeps_the_destinations() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.file("f", 0o600);
    dst.file("f", 0o640);
    let disk = Dest {
        hides_modes_in: Some(src.0.to_path_buf()),
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Copy, &[&src.at("f")], &dst.0).await;

    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(mode(&dst.at("f")), 0o640);
}

#[tokio::test]
async fn a_folder_around_a_file_that_stays_open_stays_without_a_second_word() {
    let (src, dst) = (Scratch::new(), Scratch::new());
    src.dir("d", 0o755);
    src.file("d/secret", 0o600);
    let disk = Dest {
        refuses: true,
        open_files: true,
        ..Dest::default()
    };

    let (errors, _) = paste_on(disk, OpKind::Move, &[&src.at("d")], &dst.0).await;

    assert!(src.at("d/secret").exists());
    // Only what is said of the modes: nothing about a folder that could not
    // be removed because the file is still in it.
    assert!(
        errors
            .iter()
            .all(|(_, err)| err.to_string().contains("couldn't be set")),
        "{errors:?}"
    );
}
