//! Folders that hold items that could not be read: a copy, move or delete
//! says so, and removes nothing from them (issue #225).

use super::*;
use crate::core::vfs::FileId;
use crate::tr;

/// A folder of the test's own, gone when the test ends. Folders that a test
/// made unreadable are opened again first, also when the test fails.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        Scratch(tempdir())
    }

    /// One on another disk, or `None` where `/dev/shm` isn't one.
    fn on_another_disk(than: &Scratch) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let shm = Path::new("/dev/shm");
        let here = std::fs::metadata(&than.0).ok()?.dev();
        if std::fs::metadata(shm).ok()?.dev() == here {
            return None;
        }
        let away = shm.join(than.0.file_name()?);
        std::fs::create_dir(&away).ok()?;
        Some(Scratch(away))
    }

    fn file(&self, path: &str) -> PathBuf {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"contents").unwrap();
        path
    }

    fn folder(&self, path: &str) -> PathBuf {
        let path = self.0.join(path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// Makes `path` listable but not enterable.
    fn shut(&self, path: &str) {
        set_mode(&self.0.join(path), 0o444);
    }

    /// Every file and folder below, relative, in order.
    fn holds(&self) -> Vec<String> {
        open_up(&self.0);
        let mut found = Vec::new();
        walk(&self.0, &self.0, &mut found);
        found.sort();
        found
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        open_up(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// Makes every folder below `path` writable again.
fn open_up(path: &Path) {
    if !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    for entry in std::fs::read_dir(path).into_iter().flatten().flatten() {
        open_up(&entry.path());
    }
}

fn walk(root: &Path, at: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(at).unwrap() {
        let path = entry.unwrap().path();
        let name = path.strip_prefix(root).unwrap().display().to_string();
        if std::fs::symlink_metadata(&path).unwrap().is_dir() {
            found.push(format!("{name}/"));
            walk(root, &path, found);
        } else {
            found.push(name);
        }
    }
}

/// The local backend, but listings leave out what is named `hidden`, as for
/// an item that can't be read among others that can. With `one_disk` unset
/// no rename leaves its folder, as between two disks.
#[derive(Clone, Copy)]
struct Gappy {
    one_disk: bool,
    /// Another program writes into `a.txt` while it is read.
    grows: bool,
}

#[async_trait]
impl Backend for Gappy {
    fn scheme(&self) -> &'static str {
        "file"
    }
    fn caps(&self) -> Caps {
        LocalBackend::new().caps()
    }
    async fn list(&self, l: &Location) -> Result<Vec<FileEntry>, VfsError> {
        Ok(self.list_reporting_gaps(l).await?.0)
    }
    async fn list_reporting_gaps(&self, l: &Location) -> Result<(Vec<FileEntry>, bool), VfsError> {
        let (mut entries, left_out) = LocalBackend::new().list_reporting_gaps(l).await?;
        let all = entries.len();
        entries.retain(|entry| entry.name != "hidden");
        let left_out = left_out || entries.len() < all;
        Ok((entries, left_out))
    }
    async fn metadata(&self, l: &Location) -> Result<FileEntry, VfsError> {
        LocalBackend::new().metadata(l).await
    }
    async fn read(&self, l: &Location) -> Result<ReadStream, VfsError> {
        let data = LocalBackend::new().read(l).await?;
        if self.grows && l.path.ends_with("a.txt") {
            std::fs::write(&l.path, b"contents, and more").unwrap();
        }
        Ok(data)
    }
    async fn write(&self, l: &Location) -> Result<WriteSink, VfsError> {
        LocalBackend::new().write(l).await
    }
    async fn write_with(&self, l: &Location, o: WriteOptions) -> Result<WriteSink, VfsError> {
        LocalBackend::new().write_with(l, o).await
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
    async fn identity(&self, l: &Location) -> Result<Option<FileId>, VfsError> {
        LocalBackend::new().identity(l).await
    }
    async fn mkdir(&self, l: &Location) -> Result<(), VfsError> {
        LocalBackend::new().mkdir(l).await
    }
    async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        if !self.one_disk && from.path.parent() != to.path.parent() {
            return Err(VfsError::CrossDevice {
                message: "Invalid cross-device link".to_owned(),
            });
        }
        LocalBackend::new().rename(from, to).await
    }
    async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        if !self.one_disk && from.path.parent() != to.path.parent() {
            return Err(VfsError::CrossDevice {
                message: "Invalid cross-device link".to_owned(),
            });
        }
        LocalBackend::new().rename_noreplace(from, to).await
    }
    async fn remove(&self, l: &Location) -> Result<(), VfsError> {
        LocalBackend::new().remove(l).await
    }
    async fn set_times(
        &self,
        l: &Location,
        a: Option<SystemTime>,
        m: Option<SystemTime>,
    ) -> Result<(), VfsError> {
        LocalBackend::new().set_times(l, a, m).await
    }
    async fn symlink(&self, target: &Path, link: &Location) -> Result<(), VfsError> {
        LocalBackend::new().symlink(target, link).await
    }
    async fn read_link(&self, l: &Location) -> Result<crate::core::vfs::LinkTarget, VfsError> {
        LocalBackend::new().read_link(l).await
    }
    async fn set_permissions(&self, l: &Location, mode: u32) -> Result<(), VfsError> {
        LocalBackend::new().set_permissions(l, mode).await
    }
    fn watch(&self, _: &Location) -> Option<futures::stream::BoxStream<'static, DirEvent>> {
        None
    }
}

/// Runs an operation and returns what it couldn't do. A link that a folder
/// meets is answered with `on_link`.
async fn run_on(
    backend: Gappy,
    kind: OpKind,
    sources: &[PathBuf],
    into: &Path,
    on_link: LinkChoice,
) -> Vec<(Location, VfsError)> {
    let id = OpIdSource::default().alloc();
    let sources = sources.iter().map(Location::local).collect();
    let request = if kind == OpKind::Delete {
        OpRequest::removal(id, kind, sources)
    } else {
        OpRequest::new(id, kind, sources, Location::local(into))
    };
    let (tx, mut events) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let resolve = Arc::new(move |_: &Location| Some(Box::new(backend) as Box<dyn Backend>));
    tokio::spawn(execute(request, tx, resolve));
    while let Some(event) = events.next().await {
        match event {
            OpEvent::Finished { errors, .. } => return errors,
            OpEvent::LinkConflict { mut reply, .. } => {
                let answer = LinkDecision {
                    choice: on_link,
                    apply_to_all: true,
                };
                reply.try_send(answer).unwrap();
            }
            OpEvent::Conflict { .. } => panic!("nothing here has a taken name"),
            OpEvent::Cancelled => panic!("nothing was cancelled"),
            _ => {}
        }
    }
    panic!("the operation never finished");
}

async fn run_op(
    one_disk: bool,
    kind: OpKind,
    sources: &[PathBuf],
    into: &Path,
) -> Vec<(Location, VfsError)> {
    let backend = Gappy {
        one_disk,
        grows: false,
    };
    run_on(backend, kind, sources, into, LinkChoice::Cancel).await
}

fn left_out(path: &Path, kind: OpKind) -> (Location, VfsError) {
    let message = match kind {
        OpKind::Copy => tr!("items-left-out-copy"),
        OpKind::Move => tr!("items-left-out-move"),
        _ => tr!("items-left-out-delete"),
    };
    (Location::local(path), VfsError::Other { message })
}

#[tokio::test]
async fn a_copy_of_a_folder_that_cannot_be_entered_says_items_were_left_out() {
    if running_as_root() {
        return; // root ignores the folder's mode bits
    }
    let here = Scratch::new();
    here.file("shut/a.txt");
    here.folder("into");
    let shut = here.0.join("shut");
    here.shut("shut");

    let errors = run_op(
        true,
        OpKind::Copy,
        std::slice::from_ref(&shut),
        &here.0.join("into"),
    )
    .await;

    assert_eq!(errors, [left_out(&shut, OpKind::Copy)]);
    assert_eq!(here.holds(), ["into/", "into/shut/", "shut/", "shut/a.txt"]);
}

#[tokio::test]
async fn a_copy_names_each_folder_further_down_and_takes_the_rest() {
    if running_as_root() {
        return;
    }
    let here = Scratch::new();
    here.file("src/a.txt");
    here.file("src/sub/shut/x");
    here.file("src/sub/z.txt");
    here.folder("into");
    let src = here.0.join("src");
    here.shut("src/sub/shut");

    let errors = run_op(
        true,
        OpKind::Copy,
        std::slice::from_ref(&src),
        &here.0.join("into"),
    )
    .await;

    assert_eq!(errors, [left_out(&src.join("sub/shut"), OpKind::Copy)]);
    assert_eq!(
        here.holds(),
        [
            "into/",
            "into/src/",
            "into/src/a.txt",
            "into/src/sub/",
            "into/src/sub/shut/",
            "into/src/sub/z.txt",
            "src/",
            "src/a.txt",
            "src/sub/",
            "src/sub/shut/",
            "src/sub/shut/x",
            "src/sub/z.txt",
        ]
    );
}

#[tokio::test]
async fn a_move_to_another_disk_keeps_what_was_not_read_and_gives_the_reason() {
    if running_as_root() {
        return;
    }
    let here = Scratch::new();
    let Some(away) = Scratch::on_another_disk(&here) else {
        eprintln!("skipped: no second filesystem at /dev/shm");
        return;
    };
    here.file("src/a.txt");
    here.file("src/sub/shut/x");
    here.file("top/x");
    let (src, top) = (here.0.join("src"), here.0.join("top"));
    here.shut("src/sub/shut");
    here.shut("top");

    let errors = run_op(true, OpKind::Move, &[src.clone(), top.clone()], &away.0).await;

    assert_eq!(
        errors,
        [
            left_out(&src.join("sub/shut"), OpKind::Move),
            left_out(&top, OpKind::Move),
        ]
    );
    assert_eq!(
        here.holds(),
        [
            "src/",
            "src/sub/",
            "src/sub/shut/",
            "src/sub/shut/x",
            "top/",
            "top/x",
        ]
    );
    assert_eq!(
        away.holds(),
        ["src/", "src/a.txt", "src/sub/", "src/sub/shut/", "top/"]
    );
}

#[tokio::test]
async fn a_delete_of_a_folder_that_cannot_be_entered_gives_the_reason() {
    if running_as_root() {
        return;
    }
    let here = Scratch::new();
    here.file("src/a.txt");
    here.file("src/sub/shut/x");
    here.file("top/x");
    let (src, top) = (here.0.join("src"), here.0.join("top"));
    here.shut("src/sub/shut");
    here.shut("top");

    let errors = run_op(true, OpKind::Delete, &[src.clone(), top.clone()], &here.0).await;

    assert_eq!(
        errors,
        [
            left_out(&src.join("sub/shut"), OpKind::Delete),
            left_out(&top, OpKind::Delete),
        ]
    );
    assert_eq!(
        here.holds(),
        [
            "src/",
            "src/sub/",
            "src/sub/shut/",
            "src/sub/shut/x",
            "top/",
            "top/x",
        ]
    );
}

/// `src` with a folder in the middle of it that holds one item that is not
/// listed, between items that are, and folders before and after it.
fn partly_read() -> Scratch {
    let here = Scratch::new();
    here.file("src/before/b.txt");
    here.file("src/mid/a.txt");
    here.file("src/mid/hidden");
    here.file("src/mid/sub/deep.txt");
    here.file("src/mid/z.txt");
    here.file("src/z.txt");
    here
}

const KEPT: [&str; 8] = [
    "src/",
    "src/mid/",
    "src/mid/a.txt",
    "src/mid/hidden",
    "src/mid/sub/",
    "src/mid/sub/deep.txt",
    "src/mid/z.txt",
    "other",
];

#[tokio::test]
async fn a_delete_removes_nothing_from_a_folder_that_was_read_in_part() {
    let here = partly_read();
    let src = here.0.join("src");

    let errors = run_op(true, OpKind::Delete, std::slice::from_ref(&src), &here.0).await;

    assert_eq!(errors, [left_out(&src.join("mid"), OpKind::Delete)]);
    assert_eq!(here.holds(), KEPT[..7]);
}

#[tokio::test]
async fn a_move_removes_nothing_from_a_folder_that_was_read_in_part() {
    let here = partly_read();
    let into = here.folder("other");
    let src = here.0.join("src");

    let errors = run_op(false, OpKind::Move, std::slice::from_ref(&src), &into).await;

    assert_eq!(errors, [left_out(&src.join("mid"), OpKind::Move)]);
    let left = here.holds();
    let at_source: Vec<_> = left
        .iter()
        .filter(|path| path.starts_with("src/"))
        .collect();
    assert_eq!(at_source, KEPT[..7].iter().collect::<Vec<_>>());
    let there: Vec<_> = left
        .iter()
        .filter(|path| path.starts_with("other/"))
        .collect();
    assert_eq!(
        there,
        [
            "other/",
            "other/src/",
            "other/src/before/",
            "other/src/before/b.txt",
            "other/src/mid/",
            "other/src/mid/a.txt",
            "other/src/mid/sub/",
            "other/src/mid/sub/deep.txt",
            "other/src/mid/z.txt",
            "other/src/z.txt",
        ]
    );
}

/// On one disk a merge moves item by item with a rename, which takes an item
/// out of its folder just as a removal would.
#[tokio::test]
async fn a_merging_move_renames_nothing_out_of_a_folder_that_was_read_in_part() {
    let here = partly_read();
    here.folder("other/src/mid/sub");
    let into = here.0.join("other");
    let src = here.0.join("src");

    let errors = run_op(true, OpKind::Move, std::slice::from_ref(&src), &into).await;

    assert_eq!(errors, [left_out(&src.join("mid"), OpKind::Move)]);
    let left = here.holds();
    let at_source: Vec<_> = left
        .iter()
        .filter(|path| path.starts_with("src/"))
        .collect();
    assert_eq!(at_source, KEPT[..7].iter().collect::<Vec<_>>());
}

/// A link where the folder would go: neither answer may take anything from a
/// folder that was read in part, and Overwrite keeps the link.
#[tokio::test]
async fn a_folder_read_in_part_that_meets_a_link_stays_whole() {
    for choice in [LinkChoice::Merge, LinkChoice::Overwrite] {
        for kind in [OpKind::Copy, OpKind::Move] {
            let here = partly_read();
            let into = here.folder("other");
            here.folder("elsewhere");
            std::os::unix::fs::symlink(here.0.join("elsewhere"), into.join("mid")).unwrap();
            let mid = here.0.join("src/mid");

            let backend = Gappy {
                one_disk: false,
                grows: false,
            };
            let errors = run_on(backend, kind, std::slice::from_ref(&mid), &into, choice).await;

            assert!(
                errors.contains(&left_out(&mid, kind)),
                "{choice:?} {kind:?}: {errors:?}"
            );
            let left = here.holds();
            let at_source = left.iter().filter(|path| path.starts_with("src/mid/"));
            assert_eq!(at_source.count(), 6, "{choice:?} {kind:?}: {left:?}");
            let link_kept = present(into.join("mid"))
                && std::fs::symlink_metadata(into.join("mid"))
                    .unwrap()
                    .is_symlink();
            assert!(link_kept, "{choice:?} {kind:?}");
        }
    }
}

/// The notice names only the folder, so the sentence says what became of
/// the rest.
#[test]
fn the_reason_says_what_became_of_the_other_items() {
    assert!(tr!("items-left-out-move").contains("both places"));
    assert!(tr!("items-left-out-delete").contains("beside it"));
}

/// The originals stay anyway, but the copy of one that changed is older than
/// it, and whoever deletes the originals by hand has to hear of that.
#[tokio::test]
async fn a_file_that_changes_inside_a_folder_read_in_part_is_reported_too() {
    let here = partly_read();
    let into = here.folder("other");
    let src = here.0.join("src");
    let backend = Gappy {
        one_disk: false,
        grows: true,
    };

    let errors = run_on(
        backend,
        OpKind::Move,
        std::slice::from_ref(&src),
        &into,
        LinkChoice::Cancel,
    )
    .await;

    let changed = VfsError::Other {
        message: tr!("move-file-changed"),
    };
    assert_eq!(
        errors,
        [
            left_out(&src.join("mid"), OpKind::Move),
            (Location::local(src.join("mid/a.txt")), changed),
        ]
    );
    assert_eq!(
        std::fs::read(src.join("mid/a.txt")).unwrap(),
        b"contents, and more"
    );
}
