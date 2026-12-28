//! Another program swaps a folder for a link, or moves one, while something
//! is being removed (issue #206). Everything is below folders of the test's
//! own, what is behind a link too.

use std::ffi::OsStr;
use std::os::unix::fs::{MetadataExt as _, symlink};
use std::sync::atomic::AtomicUsize;

use super::*;
use crate::core::vfs::{FileId, Folder};
use crate::tr;

/// A folder of the test's own, gone when the test ends, failed or not.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        Scratch(tempdir())
    }

    /// One on another disk, or `None` where `/dev/shm` isn't one.
    fn on_another_disk(than: &Scratch) -> Option<Self> {
        let shm = Path::new("/dev/shm");
        if std::fs::metadata(shm).ok()?.dev() == std::fs::metadata(&than.0).ok()?.dev() {
            eprintln!("skipped: no second filesystem at /dev/shm");
            return None;
        }
        let away = shm.join(than.0.file_name()?);
        std::fs::create_dir(&away).ok()?;
        Some(Scratch(away))
    }

    fn path(&self, path: &str) -> PathBuf {
        self.0.join(path)
    }

    /// Makes each file (with its folders); a name ending in `/` is a folder.
    fn make(&self, names: &[&str]) {
        for name in names {
            let path = self.path(name);
            if name.ends_with('/') {
                std::fs::create_dir_all(&path).unwrap();
            } else {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, b"contents").unwrap();
            }
        }
    }

    /// Everything below `path`, relative, in order. Links are not followed.
    fn holds(&self, path: &str) -> Vec<String> {
        let root = self.path(path);
        let mut found = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(folder) = pending.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                let name = entry.path().strip_prefix(&root).unwrap().to_owned();
                let mut name = name.to_string_lossy().into_owned();
                if entry.file_type().unwrap().is_dir() {
                    name.push('/');
                    pending.push(entry.path());
                }
                found.push(name);
            }
        }
        found.sort();
        found
    }

    /// Renames `folder` out of the way and puts a link to `to` in its place.
    fn swapper(&self, folder: &str, to: &str) -> impl FnOnce() + Send + 'static {
        let (folder, to) = (self.path(folder), self.path(to));
        let aside = self.path("aside");
        move || {
            std::fs::rename(&folder, aside).unwrap();
            symlink(to, folder).unwrap();
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// When the other program strikes.
#[derive(Clone, Copy, PartialEq)]
enum At {
    /// Just before the first removal of an entry whose name starts so.
    Removing(&'static str),
    /// Just before the first folder of the copy is made: the source has been
    /// picked, and nothing in it has been looked at.
    Copying,
    /// Just before the first file is read, after it has been looked at.
    Reading,
}

type Act = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
struct Meddler {
    act: Arc<Mutex<Option<(At, Act)>>>,
    /// Folders held open now, and the most there ever were.
    open: Arc<AtomicUsize>,
    most: Arc<AtomicUsize>,
}

impl Meddler {
    fn new(at: At, act: impl FnOnce() + Send + 'static) -> Self {
        Meddler {
            act: Arc::new(Mutex::new(Some((at, Box::new(act))))),
            open: Arc::default(),
            most: Arc::default(),
        }
    }

    fn removing(&self, name: Option<&OsStr>) {
        let name = name.unwrap_or_default().to_string_lossy().into_owned();
        self.strike(|at| matches!(at, At::Removing(start) if name.starts_with(start)));
    }

    fn strike(&self, is_due: impl Fn(At) -> bool) {
        let mut act = self.act.lock().unwrap();
        if act.as_ref().is_some_and(|(at, _)| is_due(*at)) {
            act.take().unwrap().1();
        }
    }

    fn struck(&self) -> bool {
        self.act.lock().unwrap().is_none()
    }

    fn holding(&self, folder: Box<dyn Folder>) -> Box<dyn Folder> {
        let now = self.open.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        Box::new(Watched {
            folder,
            meddler: self.clone(),
        })
    }
}

/// An open folder of the local backend, watched.
struct Watched {
    folder: Box<dyn Folder>,
    meddler: Meddler,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.meddler.open.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl Folder for Watched {
    async fn list(&self) -> Result<(Vec<FileEntry>, bool), VfsError> {
        self.folder.list().await
    }
    async fn metadata(&self, name: &OsStr) -> Result<FileEntry, VfsError> {
        self.folder.metadata(name).await
    }
    async fn identity(&self, name: &OsStr) -> Result<FileId, VfsError> {
        self.folder.identity(name).await
    }
    async fn id(&self) -> Result<FileId, VfsError> {
        self.folder.id().await
    }
    async fn enter(&self, name: &OsStr) -> Result<Box<dyn Folder>, VfsError> {
        Ok(self.meddler.holding(self.folder.enter(name).await?))
    }
    async fn parent(&self) -> Result<Box<dyn Folder>, VfsError> {
        Ok(self.meddler.holding(self.folder.parent().await?))
    }
    async fn remove(&self, name: &OsStr) -> Result<(), VfsError> {
        self.meddler.removing(Some(name));
        self.folder.remove(name).await
    }
}

#[async_trait]
impl Backend for Meddler {
    fn scheme(&self) -> &'static str {
        LocalBackend::SCHEME
    }
    fn caps(&self) -> Caps {
        LocalBackend::new().caps()
    }
    async fn list(&self, l: &Location) -> Result<Vec<FileEntry>, VfsError> {
        LocalBackend::new().list(l).await
    }
    async fn metadata(&self, l: &Location) -> Result<FileEntry, VfsError> {
        LocalBackend::new().metadata(l).await
    }
    async fn read(&self, l: &Location) -> Result<ReadStream, VfsError> {
        self.strike(|at| at == At::Reading);
        LocalBackend::new().read(l).await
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
        self.strike(|at| at == At::Copying);
        LocalBackend::new().mkdir(l).await
    }
    async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        LocalBackend::new().rename(from, to).await
    }
    async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        LocalBackend::new().rename_noreplace(from, to).await
    }
    async fn remove(&self, l: &Location) -> Result<(), VfsError> {
        self.removing(l.path.file_name());
        LocalBackend::new().remove(l).await
    }
    async fn open_folder(&self, l: &Location) -> Result<Option<Box<dyn Folder>>, VfsError> {
        let folder = LocalBackend::new().open_folder(l).await?;
        Ok(folder.map(|folder| self.holding(folder)))
    }
    async fn set_times(
        &self,
        l: &Location,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> Result<(), VfsError> {
        LocalBackend::new().set_times(l, accessed, modified).await
    }
    fn watch(&self, _: &Location) -> Option<futures::stream::BoxStream<'static, DirEvent>> {
        None
    }
}

/// Deletes `sources`, or with `into` moves them there, and returns what
/// couldn't be done.
async fn run_meddled(
    meddler: &Meddler,
    sources: &[PathBuf],
    into: Option<&Path>,
) -> Vec<(Location, VfsError)> {
    let id = OpIdSource::default().alloc();
    let sources = sources.iter().map(Location::local).collect();
    let request = match into {
        Some(into) => OpRequest::new(id, OpKind::Move, sources, Location::local(into)),
        None => OpRequest::removal(id, OpKind::Delete, sources),
    };
    let backend = meddler.clone();
    let mut events = run_with(&request, move |_| {
        Some(Box::new(backend.clone()) as Box<dyn Backend>)
    });
    while let Some(event) = events.next().await {
        if let OpEvent::Finished { errors, .. } = event {
            assert!(meddler.struck(), "the other program never got its turn");
            return errors;
        }
    }
    panic!("the operation never finished");
}

const TREE: [&str; 4] = ["tree/a", "tree/b", "tree/empty/", "tree/sub/c"];
const TREE_HOLDS: [&str; 6] = [
    "tree/",
    "tree/a",
    "tree/b",
    "tree/empty/",
    "tree/sub/",
    "tree/sub/c",
];

/// `p/tree` to work on, and behind the link a tree with the same names.
fn twins() -> Scratch {
    let here = Scratch::new();
    for name in TREE {
        here.make(&[&format!("p/{name}"), &format!("outside/{name}")]);
    }
    here.make(&["p/loose", "outside/loose"]);
    here
}

#[tokio::test]
async fn a_delete_stays_in_its_folder_when_a_parent_is_swapped_for_a_link() {
    let here = twins();
    let before = here.holds("outside");
    let meddler = Meddler::new(At::Removing(""), here.swapper("p", "outside"));
    let picked = [here.path("p/tree"), here.path("p/loose")];

    let errors = run_meddled(&meddler, &picked, None).await;

    assert_eq!(errors, []);
    assert_eq!(here.holds("outside"), before);
    assert_eq!(here.holds("aside"), [""; 0]);
}

#[tokio::test]
async fn a_delete_stays_in_its_folder_when_a_folder_inside_is_swapped_for_a_link() {
    let here = Scratch::new();
    here.make(&["tree/sub/deeper/x", "tree/sub/deeper/y", "tree/sub/z"]);
    here.make(&["outside/deeper/x", "outside/deeper/y", "outside/z"]);
    let before = here.holds("outside");
    let meddler = Meddler::new(At::Removing("x"), here.swapper("tree/sub", "outside"));

    let errors = run_meddled(&meddler, &[here.path("tree")], None).await;

    assert_eq!(here.holds("outside"), before);
    // The walk was below the folder that was moved, so on the way up it finds
    // itself somewhere else and stops. The link stays.
    let message = tr!("error-folder-moved");
    let moved = Location::local(here.path("tree/sub"));
    assert_eq!(errors, [(moved, VfsError::Other { message })]);
    assert!(here.path("tree/sub").is_symlink());
    assert_eq!(here.holds("aside"), [""; 0]);
}

#[tokio::test]
async fn a_delete_stops_when_the_folder_it_is_in_has_been_moved_away() {
    let here = Scratch::new();
    here.make(&["tree/a/b/c/x", "elsewhere/kept"]);
    let (from, to) = (here.path("tree/a/b"), here.path("elsewhere/b"));
    let meddler = Meddler::new(At::Removing("x"), move || {
        std::fs::rename(from, to).unwrap();
    });
    let tree = here.path("tree");

    let errors = run_meddled(&meddler, std::slice::from_ref(&tree), None).await;

    let message = tr!("error-folder-moved");
    let moved = Location::local(tree.join("a/b"));
    assert_eq!(errors, [(moved, VfsError::Other { message })]);
    // The folder that was picked is emptied; where it went, nothing else is.
    assert_eq!(here.holds("elsewhere"), ["b/", "kept"]);
    assert_eq!(here.holds("tree"), ["a/"]);
}

#[tokio::test]
async fn a_move_removes_nothing_behind_a_link_swapped_in_during_the_removal() {
    let here = twins();
    let Some(away) = Scratch::on_another_disk(&here) else {
        return;
    };
    let before = here.holds("outside");
    let meddler = Meddler::new(At::Removing(""), here.swapper("p", "outside"));

    let errors = run_meddled(&meddler, &[here.path("p/tree")], Some(&away.0)).await;

    assert_eq!(here.holds("outside"), before);
    assert_eq!(errors, []);
    assert_eq!(here.holds("aside"), ["loose"]);
    assert_eq!(away.holds(""), TREE_HOLDS);
}

#[tokio::test]
async fn a_move_removes_nothing_behind_a_link_swapped_in_during_the_copy() {
    let here = twins();
    let Some(away) = Scratch::on_another_disk(&here) else {
        return;
    };
    let before = here.holds("outside");
    let meddler = Meddler::new(At::Copying, here.swapper("p", "outside"));

    let errors = run_meddled(&meddler, &[here.path("p/tree")], Some(&away.0)).await;

    // What was read through the link is not what is in the folder held since
    // before the copy, so no file is taken from either.
    assert_eq!(here.holds("outside"), before);
    assert!(!errors.is_empty());
    for name in ["aside/tree/a", "aside/tree/b", "aside/tree/sub/c"] {
        assert!(here.path(name).exists(), "{name}");
    }
}

#[tokio::test]
async fn a_move_keeps_an_original_when_another_file_was_read_in_its_place() {
    let here = twins();
    let Some(away) = Scratch::on_another_disk(&here) else {
        return;
    };
    let before = here.holds("outside");
    let meddler = Meddler::new(At::Reading, here.swapper("p", "outside"));

    let errors = run_meddled(&meddler, &[here.path("p/tree")], Some(&away.0)).await;

    // The copy of the first file may be of the one behind the link, so the
    // original that was looked at stays, like all the others.
    assert_eq!(here.holds("outside"), before);
    assert!(!errors.is_empty());
    for name in ["aside/tree/a", "aside/tree/b", "aside/tree/sub/c"] {
        assert!(here.path(name).exists(), "{name}");
    }
}

#[tokio::test]
async fn a_delete_holds_few_folders_open_however_deep_the_tree() {
    let here = Scratch::new();
    let deep = format!("tree/{}file", "d/".repeat(60));
    here.make(&[&deep, "tree/d/beside"]);
    let meddler = Meddler::new(At::Removing(""), || {});

    let errors = run_meddled(&meddler, &[here.path("tree")], None).await;

    assert_eq!(errors, []);
    assert!(!here.path("tree").exists());
    assert!(meddler.most.load(Ordering::SeqCst) <= 4);
    assert_eq!(meddler.open.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_delete_takes_nothing_from_a_folder_it_could_not_read_completely() {
    if running_as_root() {
        return; // root ignores the folder's mode bits
    }
    let here = Scratch::new();
    here.make(&["tree/shut/x", "tree/y"]);
    let shut = here.path("tree/shut");
    // Listable, but nothing in it can be looked at.
    std::fs::set_permissions(&shut, PermissionsExt::from_mode(0o444)).unwrap();
    let meddler = Meddler::new(At::Removing(""), || {});

    let errors = run_meddled(&meddler, &[here.path("tree")], None).await;
    std::fs::set_permissions(&shut, PermissionsExt::from_mode(0o755)).unwrap();

    let message = tr!("items-left-out-delete");
    assert_eq!(
        errors,
        [(Location::local(&shut), VfsError::Other { message })]
    );
    assert_eq!(here.holds("tree"), ["shut/", "shut/x"]);
}

#[tokio::test]
async fn a_delete_works_in_a_folder_that_cannot_be_listed() {
    let here = Scratch::new();
    here.make(&["p/tree/x"]);
    let parent = here.path("p");
    std::fs::set_permissions(&parent, PermissionsExt::from_mode(0o333)).unwrap();
    let meddler = Meddler::new(At::Removing(""), || {});

    let errors = run_meddled(&meddler, &[parent.join("tree")], None).await;
    std::fs::set_permissions(&parent, PermissionsExt::from_mode(0o755)).unwrap();

    assert_eq!(errors, []);
    assert_eq!(here.holds("p"), [""; 0]);
}
