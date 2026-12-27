//! A folder meets a link of the same name: Merge, Overwrite and Cancel
//! (issue #160).

use super::*;
use crate::core::vfs::FileId;

/// The local backend, playing a disk or a server, whose every call can be
/// made to go wrong.
#[derive(Clone)]
struct Steps {
    remote: bool,
    /// Whether it can rename between folders.
    one_disk: bool,
    can_rename: bool,
    /// `real_path` answers with the path it was given, like a server that
    /// doesn't follow links there.
    blind: bool,
    /// Says that the source and the destination are on two disks.
    tells_disks: bool,
    /// Cancel is pressed while the folder of this name is listed, once the
    /// flag is set.
    cancel_at_list: Option<(&'static str, Arc<AtomicBool>)>,
    trip: Arc<Trip>,
}

/// What goes wrong, and at which call (1-based; 0 is never).
struct Trip {
    at: usize,
    wrong: Wrong,
    calls: Mutex<usize>,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Wrong {
    /// The call fails and does nothing.
    Fails,
    /// The call does its work and then fails: the answer got lost.
    AnswerLost,
    /// That call and every later one fail: the connection is gone.
    Dead,
    /// Cancel is pressed during the call.
    Cancel,
}

impl Trip {
    fn never() -> Arc<Trip> {
        Trip::at(0, Wrong::Fails, Arc::default())
    }

    fn at(at: usize, wrong: Wrong, cancel: Arc<AtomicBool>) -> Arc<Trip> {
        Arc::new(Trip {
            at,
            wrong,
            calls: Mutex::new(0),
            cancel,
        })
    }

    /// Whether the last run had a call to go wrong at.
    fn tripped(&self) -> bool {
        *self.calls.lock().unwrap() >= self.at
    }

    /// Runs one backend call with whatever goes wrong at it.
    async fn call<T>(
        &self,
        work: impl Future<Output = Result<T, VfsError>> + Send,
    ) -> Result<T, VfsError> {
        let now = {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        let hit = now == self.at;
        match self.wrong {
            Wrong::Fails if hit => Err(injected("one")),
            Wrong::Dead if self.at > 0 && now >= self.at => Err(injected("every")),
            Wrong::AnswerLost if hit => {
                let _ = work.await;
                Err(injected("answer"))
            }
            Wrong::Cancel if hit => {
                let done = work.await;
                self.cancel.store(true, Ordering::Relaxed);
                done
            }
            _ => work.await,
        }
    }
}

#[async_trait]
impl Backend for Steps {
    fn scheme(&self) -> &'static str {
        if self.remote { "sftp" } else { "file" }
    }
    fn caps(&self) -> Caps {
        let mut caps = LocalBackend::new().caps();
        caps.set(Caps::RENAME_IN_PLACE, self.can_rename);
        caps
    }
    async fn list(&self, l: &Location) -> Result<Vec<FileEntry>, VfsError> {
        let listed = self.trip.call(LocalBackend::new().list(l)).await;
        if let Some((name, armed)) = &self.cancel_at_list
            && l.path.ends_with(name)
            && armed.load(Ordering::Relaxed)
        {
            self.trip.cancel.store(true, Ordering::Relaxed);
        }
        listed
    }
    async fn metadata(&self, l: &Location) -> Result<FileEntry, VfsError> {
        self.trip.call(LocalBackend::new().metadata(l)).await
    }
    async fn read(&self, l: &Location) -> Result<ReadStream, VfsError> {
        let data = self.trip.call(LocalBackend::new().read(l)).await?;
        let trip = self.trip.clone();
        // One more call at the end of the data.
        let end = futures::stream::once(async move {
            let read = trip.call(async { Ok(Vec::new()) }).await;
            read.map_err(|_| injected("read"))
        });
        Ok(data.chain(end).boxed())
    }
    async fn write(&self, l: &Location) -> Result<WriteSink, VfsError> {
        self.write_with(l, WriteOptions::default()).await
    }
    async fn write_with(&self, l: &Location, o: WriteOptions) -> Result<WriteSink, VfsError> {
        self.trip.call(LocalBackend::new().write_with(l, o)).await
    }
    async fn same_file(&self, a: &Location, b: &Location) -> Result<bool, VfsError> {
        self.trip.call(LocalBackend::new().same_file(a, b)).await
    }
    async fn is_inside(&self, l: &Location, folder: &Location) -> Result<bool, VfsError> {
        let inside = LocalBackend::new();
        self.trip.call(inside.is_inside(l, folder)).await
    }
    async fn real_path(&self, l: &Location) -> Result<Location, VfsError> {
        if self.blind {
            return Ok(l.clone());
        }
        let real = self.trip.call(LocalBackend::new().real_path(l)).await?;
        Ok(Location {
            path: real.path,
            ..l.clone()
        })
    }
    async fn identity(&self, l: &Location) -> Result<Option<FileId>, VfsError> {
        Ok(self.tells_disks.then(|| FileId {
            device: u64::from(l.path.ends_with("dst")),
            inode: 1,
            created: None,
        }))
    }
    async fn mkdir(&self, l: &Location) -> Result<(), VfsError> {
        self.trip.call(LocalBackend::new().mkdir(l)).await
    }
    async fn rename(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        let between_folders = from.path.parent() != to.path.parent();
        assert!(!(self.tells_disks && between_folders), "known to fail");
        if !self.one_disk && from.path.parent() != to.path.parent() {
            return Err(VfsError::CrossDevice {
                message: "Invalid cross-device link".to_owned(),
            });
        }
        self.trip.call(LocalBackend::new().rename(from, to)).await
    }
    async fn rename_noreplace(&self, from: &Location, to: &Location) -> Result<(), VfsError> {
        if std::fs::symlink_metadata(&to.path).is_ok() {
            return Err(VfsError::AlreadyExists {
                location: to.to_string(),
            });
        }
        self.rename(from, to).await
    }
    async fn remove(&self, l: &Location) -> Result<(), VfsError> {
        self.trip.call(LocalBackend::new().remove(l)).await
    }
    async fn set_times(
        &self,
        l: &Location,
        accessed: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> Result<(), VfsError> {
        LocalBackend::new().set_times(l, accessed, modified).await
    }
    async fn symlink(&self, target: &Path, link: &Location) -> Result<(), VfsError> {
        self.trip
            .call(LocalBackend::new().symlink(target, link))
            .await
    }
    async fn read_link(&self, l: &Location) -> Result<LinkTarget, VfsError> {
        self.trip.call(LocalBackend::new().read_link(l)).await
    }
    async fn set_permissions(&self, l: &Location, mode: u32) -> Result<(), VfsError> {
        LocalBackend::new().set_permissions(l, mode).await
    }
    fn watch(&self, _: &Location) -> Option<BoxStream<'static, DirEvent>> {
        None
    }
}

/// Where the source and the destination are.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Places {
    OneDisk,
    TwoDisks,
    OneServer,
    FromServer,
    ToServer,
}

const EVERYWHERE: [Places; 5] = [
    Places::OneDisk,
    Places::TwoDisks,
    Places::OneServer,
    Places::FromServer,
    Places::ToServer,
];
/// Where the source's path can go through a link at the destination.
const TOGETHER: [Places; 3] = [Places::OneDisk, Places::TwoDisks, Places::OneServer];
const KINDS: [OpKind; 2] = [OpKind::Copy, OpKind::Move];

impl Places {
    fn at(self, path: &Path, is_source: bool) -> Location {
        let mut location = Location::local(path);
        let remote = match self {
            Places::OneDisk | Places::TwoDisks => false,
            Places::OneServer => true,
            Places::FromServer => is_source,
            Places::ToServer => !is_source,
        };
        if remote {
            location.scheme = "sftp".to_owned();
            location.authority = Some("host".to_owned());
        }
        location
    }

    fn backend(self) -> Steps {
        Steps {
            remote: false,
            one_disk: self != Places::TwoDisks,
            can_rename: true,
            blind: false,
            tells_disks: false,
            cancel_at_list: None,
            trip: Trip::never(),
        }
    }
}

/// How one operation went.
struct Went {
    links: Vec<LinkConflict>,
    names: Vec<Conflict>,
    errors: Vec<(Location, VfsError)>,
    cancelled: bool,
    cancel_requested: bool,
}

/// Pastes `sources` into `into`, asking `on_link` and `on_name` what the
/// person would answer.
async fn paste_with(
    places: Places,
    backend: Steps,
    kind: OpKind,
    sources: &[PathBuf],
    into: &Path,
    mut on_link: impl FnMut(&LinkConflict) -> (LinkChoice, bool),
    mut on_name: impl FnMut(&Conflict) -> (ConflictChoice, bool),
) -> Went {
    let mut request = OpRequest::new(
        OpIdSource::default().alloc(),
        kind,
        sources.iter().map(|path| places.at(path, true)).collect(),
        places.at(into, false),
    );
    request.cancel = backend.trip.cancel.clone();
    let (tx, mut events) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
    let resolve = Arc::new(move |location: &Location| {
        Some(Box::new(Steps {
            remote: !location.is_local(),
            ..backend.clone()
        }) as Box<dyn Backend>)
    });
    tokio::spawn(execute(request.clone(), tx, resolve));
    let mut went = Went {
        links: Vec::new(),
        names: Vec::new(),
        errors: Vec::new(),
        cancelled: false,
        cancel_requested: false,
    };
    let mut ended = false;
    while let Some(event) = events.next().await {
        match event {
            OpEvent::LinkConflict {
                conflict,
                mut reply,
            } => {
                let (choice, apply_to_all) = on_link(&conflict);
                went.links.push(conflict);
                let decision = LinkDecision {
                    choice,
                    apply_to_all,
                };
                reply.try_send(decision).unwrap();
            }
            OpEvent::Conflict {
                conflict,
                mut reply,
            } => {
                let (choice, apply_to_all) = on_name(&conflict);
                went.names.push(conflict);
                let decision = ConflictDecision {
                    choice,
                    apply_to_all,
                };
                reply.try_send(decision).unwrap();
            }
            OpEvent::Finished { errors, .. } => (went.errors, ended) = (errors, true),
            OpEvent::Cancelled => (went.cancelled, ended) = (true, true),
            OpEvent::CancelledWithErrors => went.cancelled = true,
            _ => {}
        }
    }
    assert!(ended, "the operation never finished");
    went.cancel_requested = request.cancel_requested();
    went
}

fn no_name_question(conflict: &Conflict) -> (ConflictChoice, bool) {
    panic!("asked about {conflict:?}");
}

/// [`paste_with`] on backends that work, each link answered `choice`.
async fn paste_onto_link(
    places: Places,
    kind: OpKind,
    sources: &[PathBuf],
    into: &Path,
    choice: LinkChoice,
) -> Went {
    let backend = places.backend();
    let on_link = |_: &LinkConflict| (choice, false);
    paste_with(
        places,
        backend,
        kind,
        sources,
        into,
        on_link,
        no_name_question,
    )
    .await
}

fn link(target: impl AsRef<Path>, at: impl AsRef<Path>) {
    std::os::unix::fs::symlink(target, at).unwrap();
}

fn folder(at: impl AsRef<Path>) {
    std::fs::create_dir_all(at).unwrap();
}

fn put(at: impl AsRef<Path>, contents: &[u8]) {
    std::fs::write(at, contents).unwrap();
}

/// Fills `at` with a file, a folder with a file, an empty folder and a link.
fn fill(at: &Path) {
    folder(at.join("sub"));
    folder(at.join("empty"));
    put(at.join("f"), NEW);
    put(at.join("sub/g"), NEW);
    link("sub", at.join("to-sub"));
}

/// Whether all that [`fill`] makes is really in the folder `at`.
fn is_whole(at: &Path) -> bool {
    let holds_new = |name: &str| std::fs::read(at.join(name)).is_ok_and(|data| data == NEW);
    std::fs::symlink_metadata(at).is_ok_and(|meta| meta.is_dir())
        && holds_new("f")
        && holds_new("sub/g")
        && at.join("empty").is_dir()
        && std::fs::read_link(at.join("to-sub")).is_ok_and(|target| target == Path::new("sub"))
}

/// `home` with a file in it, `dst/<at>` a link to `target` (seen from the
/// root) and `src/<at>` a filled folder. Returns the root.
fn folder_meets_link(at: &str, target: &str) -> PathBuf {
    // Its real path, so that it can be compared with what is shown.
    let root = std::fs::canonicalize(tempdir()).unwrap();
    folder(root.join("home"));
    put(root.join("home/precious"), OLD);
    fill(&root.join("src").join(at));
    let at = root.join("dst").join(at);
    folder(at.parent().unwrap());
    link(root.join(target), at);
    root
}

#[tokio::test]
async fn overwrite_puts_the_folder_in_the_place_of_the_link() {
    for places in EVERYWHERE {
        for kind in KINDS {
            for target in ["home", "home/precious", "gone"] {
                for at in ["x", "pack/x", "pack/in/deeper/x"] {
                    let what = format!("{places:?} {kind:?} {target} {at}");
                    let root = folder_meets_link(at, target);
                    let (src, dst) = (root.join("src"), root.join("dst"));
                    put(src.join("after"), NEW);
                    let first = src.join(Path::new(at).components().next().unwrap());
                    let sources = [first.clone(), src.join("after")];
                    let home = snapshot(&root.join("home"));
                    let went =
                        paste_onto_link(places, kind, &sources, &dst, LinkChoice::Overwrite).await;
                    assert!(went.errors.is_empty(), "{what}: {:?}", went.errors);
                    let [asked] = &went.links[..] else {
                        panic!("{what}: {:?}", went.links);
                    };
                    assert_eq!(asked.dest, places.at(&dst.join(at), false), "{what}");
                    assert_eq!(asked.leads_to, Some(root.join(target)), "{what}");
                    let offer = if target == "home" {
                        MergeOffer::Possible
                    } else {
                        MergeOffer::NoFolder
                    };
                    assert_eq!(asked.merge, offer, "{what}");
                    assert!(is_whole(&dst.join(at)), "{what}");
                    assert_eq!(read(dst.join("after")), NEW, "{what}");
                    assert_eq!(snapshot(&root.join("home")), home, "{what}");
                    assert!(!present(root.join("gone")), "{what}");
                    let folder_at = dst.join(at);
                    assert_eq!(temporaries(folder_at.parent().unwrap()), [""; 0], "{what}");
                    if kind == OpKind::Copy {
                        assert!(is_whole(&src.join(at)), "{what}");
                    } else {
                        assert!(!present(&first) && !present(src.join("after")), "{what}");
                    }
                    cleanup(root);
                }
            }
        }
    }
}

#[tokio::test]
async fn merge_fills_the_folder_behind_the_link_and_keeps_the_link() {
    for places in EVERYWHERE {
        for kind in KINDS {
            for at in ["x", "pack/in/x"] {
                for choice in [ConflictChoice::Overwrite, ConflictChoice::Skip] {
                    let what = format!("{places:?} {kind:?} {at} {choice:?}");
                    let root = folder_meets_link(at, "home");
                    let (src, dst, home) = (root.join("src"), root.join("dst"), root.join("home"));
                    // On both sides: a file, and a folder with a file.
                    folder(home.join("sub"));
                    put(home.join("f"), OLD);
                    put(home.join("sub/other"), OLD);
                    let first = src.join(Path::new(at).components().next().unwrap());
                    let went = paste_with(
                        places,
                        places.backend(),
                        kind,
                        std::slice::from_ref(&first),
                        &dst,
                        |_| (LinkChoice::Merge, false),
                        |_| (choice, false),
                    )
                    .await;
                    assert_eq!(went.links.len(), 1, "{what}");
                    let [asked] = &went.names[..] else {
                        panic!("{what}: {:?}", went.names);
                    };
                    assert_eq!(asked.dest.path, home.join("f"), "{what}");
                    assert_eq!(target_of(dst.join(at)), home, "{what}: the link stays");
                    let skipped = choice == ConflictChoice::Skip;
                    assert_eq!(read(home.join("f")), if skipped { OLD } else { NEW });
                    assert_eq!(read(home.join("sub/g")), NEW, "{what}");
                    assert_eq!(read(home.join("sub/other")), OLD, "{what}");
                    assert_eq!(read(home.join("precious")), OLD, "{what}");
                    assert_eq!(target_of(home.join("to-sub")), Path::new("sub"));
                    assert!(home.join("empty").is_dir(), "{what}");
                    let source = src.join(at);
                    match (kind, skipped) {
                        (OpKind::Copy, _) => assert!(is_whole(&source), "{what}"),
                        (_, true) => {
                            assert_eq!(read(source.join("f")), NEW, "{what}");
                            assert!(!present(source.join("sub")), "{what}");
                        }
                        _ => assert!(!present(&first), "{what}: {:?}", went.errors),
                    }
                    assert_eq!(went.errors.is_empty(), kind == OpKind::Copy || !skipped);
                    cleanup(root);
                }
            }
        }
    }
}

#[tokio::test]
async fn a_merge_that_cannot_be_done_is_not_offered_and_never_begun() {
    let unreadable = "locked";
    for places in TOGETHER {
        for kind in KINDS {
            // Seen from the root; the source is `src/pack/x`.
            for target in [
                "src/pack/x",
                "src/pack/x/sub",
                "src/pack",
                "src/pack/beside",
                "src",
                "",
                "to-source",
                "to-parent",
                unreadable,
                "gone",
                "home/precious",
            ] {
                for whole_pack in [false, true] {
                    if target == "src/pack/beside" && !whole_pack {
                        continue; // that one is no part of the source then
                    }
                    let what = format!("{places:?} {kind:?} {target:?} {whole_pack}");
                    let root = folder_meets_link("pack/x", target);
                    folder(root.join("src/pack/beside"));
                    folder(root.join("locked"));
                    link("src/pack/x", root.join("to-source"));
                    link("src", root.join("to-parent"));
                    let mode = |bits| {
                        let mode = std::fs::Permissions::from_mode(bits);
                        std::fs::set_permissions(root.join("locked"), mode).unwrap();
                    };
                    let (source, into) = if whole_pack {
                        (root.join("src/pack"), root.join("dst"))
                    } else {
                        (root.join("src/pack/x"), root.join("dst/pack"))
                    };
                    let pasted = root.join("src/pack/x");
                    let before = snapshot(&root);
                    mode(0o000);
                    let choice = LinkChoice::Merge;
                    // Nothing else is in the pack, or it would be copied too.
                    let went = paste_onto_link(places, kind, &[source], &into, choice).await;
                    mode(0o755);
                    let [asked] = &went.links[..] else {
                        panic!("{what}: {:?}", went.links);
                    };
                    assert_ne!(asked.merge, MergeOffer::Possible, "{what}");
                    let at_source = |(at, _): &&(Location, VfsError)| at.path == pasted;
                    assert_eq!(went.errors.iter().filter(at_source).count(), 1, "{what}");
                    assert_eq!(target_of(root.join("dst/pack/x")), root.join(target));
                    assert!(is_whole(&pasted), "{what}");
                    if !whole_pack {
                        assert_eq!(snapshot(&root), before, "{what}");
                    }
                    cleanup(root);
                }
            }
        }
    }
}

#[tokio::test]
async fn cancel_stops_the_operation_and_leaves_what_was_done() {
    for places in EVERYWHERE {
        for kind in KINDS {
            for apply_to_all in [false, true] {
                let root = folder_meets_link("x", "home");
                let (src, dst) = (root.join("src"), root.join("dst"));
                // Taken names, so that a Move can't rename them beforehand.
                for name in ["before", "later"] {
                    put(src.join(name), NEW);
                    put(dst.join(name), OLD);
                }
                let went = paste_with(
                    places,
                    places.backend(),
                    kind,
                    &["before", "x", "later"].map(|name| src.join(name)),
                    &dst,
                    |_| (LinkChoice::Cancel, apply_to_all),
                    |_| (ConflictChoice::Overwrite, true),
                )
                .await;
                let what = format!("{places:?} {kind:?}");
                assert!(went.cancelled && went.cancel_requested, "{what}");
                assert!(went.errors.is_empty(), "{what}: {:?}", went.errors);
                assert_eq!(went.links.len(), 1, "{what}");
                assert_eq!(target_of(dst.join("x")), root.join("home"), "{what}");
                assert!(is_whole(&src.join("x")), "{what}");
                assert_eq!(read(dst.join("before")), NEW, "{what}");
                assert_eq!(read(dst.join("later")), OLD, "{what}");
                assert_eq!(read(src.join("later")), NEW, "{what}");
                assert_eq!(temporaries(&dst), [""; 0], "{what}");
                cleanup(root);
            }
        }
    }
}

#[tokio::test]
async fn an_answer_for_all_covers_only_its_own_kind_of_question() {
    for kind in KINDS {
        for choice in [LinkChoice::Merge, LinkChoice::Overwrite] {
            for link_for_all in [false, true] {
                let root = folder_meets_link("a", "home");
                let (src, dst) = (root.join("src"), root.join("dst"));
                let mut sources = vec![src.join("1"), src.join("a"), src.join("b")];
                fill(&src.join("b"));
                folder(root.join("second"));
                link(root.join("second"), dst.join("b"));
                for name in ["1", "2"] {
                    put(src.join(name), NEW);
                    put(dst.join(name), OLD);
                }
                sources.push(src.join("2"));
                let went = paste_with(
                    Places::OneDisk,
                    Places::OneDisk.backend(),
                    kind,
                    &sources,
                    &dst,
                    |_| (choice, link_for_all),
                    |_| (ConflictChoice::Overwrite, !link_for_all),
                )
                .await;
                let what = format!("{kind:?} {choice:?} {link_for_all}");
                assert!(went.errors.is_empty(), "{what}: {:?}", went.errors);
                let asked = (went.links.len(), went.names.len());
                assert_eq!(asked, if link_for_all { (1, 2) } else { (2, 1) }, "{what}");
                let merged = choice == LinkChoice::Merge;
                for (name, target) in [("a", "home"), ("b", "second")] {
                    let landed = root.join(if merged { target } else { "dst" });
                    let landed = if merged { landed } else { landed.join(name) };
                    assert!(is_whole(&landed), "{what} {name}");
                    let meta = std::fs::symlink_metadata(dst.join(name)).unwrap();
                    assert_eq!(meta.is_symlink(), merged, "{what} {name}");
                }
                cleanup(root);
            }
        }
    }
}

#[tokio::test]
async fn a_merge_for_all_asks_again_where_it_is_not_possible() {
    let root = folder_meets_link("a", "home");
    let (src, dst) = (root.join("src"), root.join("dst"));
    fill(&src.join("b"));
    link(root.join("gone"), dst.join("b"));
    fill(&src.join("c"));
    folder(root.join("third"));
    link(root.join("third"), dst.join("c"));
    let went = paste_with(
        Places::OneDisk,
        Places::OneDisk.backend(),
        OpKind::Copy,
        &["a", "b", "c"].map(|name| src.join(name)),
        &dst,
        |asked| match asked.merge {
            MergeOffer::Possible => (LinkChoice::Merge, true),
            _ => (LinkChoice::Overwrite, false),
        },
        no_name_question,
    )
    .await;
    assert!(went.errors.is_empty(), "{:?}", went.errors);
    assert_eq!(went.links.len(), 2, "a and b, but not c");
    assert!(is_whole(&root.join("home")) && is_whole(&dst.join("b")));
    assert!(is_whole(&root.join("third")));
    cleanup(root);
}

/// Every name in the paths of an operation may go through the very link that
/// is replaced.
#[tokio::test]
async fn overwrite_works_when_the_sources_are_reached_through_the_link() {
    for places in TOGETHER {
        for kind in KINDS {
            for through in ["dst/x", "alias", "home"] {
                let what = format!("{places:?} {kind:?} {through}");
                let root = std::fs::canonicalize(tempdir()).unwrap();
                let (home, dst) = (root.join("home"), root.join("dst"));
                fill(&home.join("x"));
                // Would be taken for the next source once `dst/x` is a copy
                // of `home/x`.
                put(home.join("x/later"), OLD);
                put(home.join("later"), NEW);
                fill(&home.join("tree"));
                folder(&dst);
                // Keeps a Move from renaming it before the question.
                put(dst.join("later"), OLD);
                folder(dst.join("tree"));
                link(&home, dst.join("x"));
                link("dst/x", root.join("alias"));
                let sources = ["x", "later", "tree"].map(|name| root.join(through).join(name));
                let went = paste_with(
                    places,
                    places.backend(),
                    kind,
                    &sources,
                    &dst,
                    |_| (LinkChoice::Overwrite, false),
                    |_| (ConflictChoice::Overwrite, false),
                )
                .await;
                assert!(went.errors.is_empty(), "{what}: {:?}", went.errors);
                assert!(is_whole(&dst.join("x")), "{what}");
                assert_eq!(read(dst.join("x/later")), OLD, "{what}");
                assert_eq!(read(dst.join("later")), NEW, "{what}");
                assert!(is_whole(&dst.join("tree")), "{what}");
                assert_eq!(temporaries(&dst), [""; 0], "{what}");
                if kind == OpKind::Copy {
                    assert!(is_whole(&home.join("x")) && is_whole(&home.join("tree")));
                    assert_eq!(read(home.join("later")), NEW, "{what}");
                } else {
                    assert_eq!(snapshot(&home), [], "{what}: all of it was moved");
                }
                cleanup(root);
            }
        }
    }
}

/// The folder being copied is reached through a link that is met inside it.
#[tokio::test]
async fn overwrite_deeper_in_a_tree_keeps_the_rest_of_the_source_in_reach() {
    for places in TOGETHER {
        for kind in KINDS {
            let what = format!("{places:?} {kind:?}");
            let root = std::fs::canonicalize(tempdir()).unwrap();
            let (home, dst) = (root.join("home"), root.join("dst"));
            for name in ["a", "x", "z"] {
                fill(&home.join("pack").join(name));
            }
            folder(dst.join("pack"));
            link(&home, dst.join("pack/x"));
            let source = dst.join("pack/x/pack");
            let choice = LinkChoice::Overwrite;
            let went = paste_onto_link(places, kind, &[source], &dst, choice).await;
            assert!(went.errors.is_empty(), "{what}: {:?}", went.errors);
            for name in ["a", "x", "z"] {
                assert!(is_whole(&dst.join("pack").join(name)), "{what} {name}");
            }
            assert_eq!(present(home.join("pack")), kind == OpKind::Copy, "{what}");
            cleanup(root);
        }
    }
}

#[tokio::test]
async fn overwrite_works_when_the_destination_is_reached_through_the_link() {
    for places in EVERYWHERE {
        for kind in KINDS {
            let root = folder_meets_link("x", "dst");
            let (src, dst) = (root.join("src"), root.join("dst"));
            fill(&src.join("y"));
            let sources = [src.join("x"), src.join("y")];
            let choice = LinkChoice::Overwrite;
            let went = paste_onto_link(places, kind, &sources, &dst.join("x"), choice).await;
            let what = format!("{places:?} {kind:?}: {:?}", went.errors);
            assert!(went.errors.is_empty(), "{what}");
            assert!(
                is_whole(&dst.join("x")) && is_whole(&dst.join("y")),
                "{what}"
            );
            assert_eq!(temporaries(&dst), [""; 0], "{what}");
            cleanup(root);
        }
    }
}

/// The copy is complete by then, but the link has not been touched yet.
#[tokio::test]
async fn a_cancel_after_the_last_item_still_keeps_the_link() {
    for kind in KINDS {
        let root = folder_meets_link("x", "home");
        let (source, dst) = (root.join("src/other/x"), root.join("dst"));
        folder(source.join("last"));
        let armed = Arc::new(AtomicBool::new(false));
        let mut backend = Places::TwoDisks.backend();
        // Armed after the scan, which lists the folder as well.
        backend.cancel_at_list = Some(("x/last", armed.clone()));
        let went = paste_with(
            Places::TwoDisks,
            backend,
            kind,
            std::slice::from_ref(&source),
            &dst,
            |_| {
                armed.store(true, Ordering::Relaxed);
                (LinkChoice::Overwrite, false)
            },
            no_name_question,
        )
        .await;
        assert!(
            went.cancelled && went.errors.is_empty(),
            "{:?}",
            went.errors
        );
        assert_eq!(target_of(dst.join("x")), root.join("home"), "{kind:?}");
        assert_eq!(temporaries(&dst), [""; 0], "{kind:?}");
        assert!(source.join("last").is_dir(), "{kind:?}");
        cleanup(root);
    }
}

/// Two disks that are known to be two: the link is not moved aside for a
/// rename that can't work.
#[tokio::test]
async fn a_move_to_another_disk_copies_before_it_touches_the_link() {
    let root = folder_meets_link("x", "home");
    let backend = Steps {
        tells_disks: true,
        ..Places::TwoDisks.backend()
    };
    let went = paste_with(
        Places::TwoDisks,
        backend,
        OpKind::Move,
        &[root.join("src/x")],
        &root.join("dst"),
        |_| (LinkChoice::Overwrite, false),
        no_name_question,
    )
    .await;
    assert!(went.errors.is_empty(), "{:?}", went.errors);
    assert!(is_whole(&root.join("dst/x")) && !present(root.join("src/x")));
    cleanup(root);
}

#[tokio::test]
async fn a_link_that_changed_while_asking_is_left_alone() {
    for places in EVERYWHERE {
        for kind in KINDS {
            for choice in [LinkChoice::Merge, LinkChoice::Overwrite] {
                // `dst/x` itself changes, or a second link it leads to.
                for second in [false, true] {
                    if second && choice == LinkChoice::Overwrite {
                        continue; // the link to replace is still the same
                    }
                    let root = folder_meets_link("x", if second { "middle" } else { "home" });
                    link("home", root.join("middle"));
                    folder(root.join("other"));
                    let changed = root.join(if second { "middle" } else { "dst/x" });
                    let went = paste_with(
                        places,
                        places.backend(),
                        kind,
                        &[root.join("src/x")],
                        &root.join("dst"),
                        |_| {
                            std::fs::remove_file(&changed).unwrap();
                            link(root.join("other"), &changed);
                            (choice, false)
                        },
                        no_name_question,
                    )
                    .await;
                    let what = format!("{places:?} {kind:?} {choice:?} {second}");
                    let expected = link_changed_error("x");
                    let reasons: Vec<_> = went.errors.iter().map(|(_, err)| err.clone()).collect();
                    assert_eq!(reasons, [expected], "{what}");
                    assert_eq!(target_of(&changed), root.join("other"), "{what}");
                    assert_eq!(snapshot(&root.join("other")), [], "{what}");
                    assert_eq!(snapshot(&root.join("home")).len(), 1, "{what}");
                    assert!(is_whole(&root.join("src/x")), "{what}");
                    assert_eq!(temporaries(&root.join("dst")), [""; 0], "{what}");
                    cleanup(root);
                }
            }
        }
    }
}

fn link_changed_error(name: &str) -> VfsError {
    VfsError::Other {
        message: crate::tr!("link-changed", name = name),
    }
}

/// Once begun, a merge goes on in the folder the person was shown.
#[tokio::test]
async fn a_link_that_changes_during_a_merge_sends_nothing_elsewhere() {
    for places in EVERYWHERE {
        for kind in KINDS {
            let root = folder_meets_link("x", "home");
            let (home, at) = (root.join("home"), root.join("dst/x"));
            folder(root.join("other"));
            // A file before and after, whatever the order: one of the two is
            // asked about first.
            put(home.join("f"), OLD);
            let went = paste_with(
                places,
                places.backend(),
                kind,
                &[root.join("src/x")],
                &root.join("dst"),
                |_| (LinkChoice::Merge, false),
                |_| {
                    std::fs::remove_file(&at).unwrap();
                    link(root.join("other"), &at);
                    (ConflictChoice::Overwrite, false)
                },
            )
            .await;
            assert!(went.errors.is_empty(), "{:?}", went.errors);
            assert!(is_whole(&home), "{places:?} {kind:?}");
            assert_eq!(snapshot(&root.join("other")), [], "{places:?} {kind:?}");
            cleanup(root);
        }
    }
}

#[tokio::test]
async fn overwrite_is_refused_where_it_would_be_a_risk() {
    for kind in KINDS {
        for blind in [false, true] {
            // A server that can't rename, or one that hides that the source
            // is reached through the link.
            let places = Places::OneServer;
            let root = std::fs::canonicalize(tempdir()).unwrap();
            fill(&root.join("home/x"));
            folder(root.join("dst"));
            link(root.join("home"), root.join("dst/x"));
            let before = snapshot(&root);
            let backend = Steps {
                can_rename: blind,
                blind,
                ..places.backend()
            };
            let went = paste_with(
                places,
                backend,
                kind,
                &[root.join("dst/x/x")],
                &root.join("dst"),
                |_| (LinkChoice::Overwrite, false),
                no_name_question,
            )
            .await;
            let message = if blind {
                crate::tr!("link-overwrite-path-unknown")
            } else {
                crate::tr!("link-overwrite-unsupported")
            };
            let source = places.at(&root.join("dst/x/x"), true);
            assert_eq!(went.errors, [(source, VfsError::Other { message })]);
            assert_eq!(snapshot(&root), before);
            assert_eq!(target_of(root.join("dst/x")), root.join("home"));
            cleanup(root);
        }
    }
}

#[tokio::test]
async fn overwrite_keeps_the_link_when_part_of_the_folder_cannot_be_read() {
    for places in EVERYWHERE {
        for kind in KINDS {
            for unreadable in ["", "sub", "sub/g"] {
                let root = folder_meets_link("x", "home");
                let (x, dst) = (root.join("src/x"), root.join("dst"));
                let locked = x.join(unreadable);
                let mode = |bits| {
                    let mode = std::fs::Permissions::from_mode(bits);
                    std::fs::set_permissions(&locked, mode).unwrap();
                };
                mode(0o000);
                let sources = std::slice::from_ref(&x);
                let choice = LinkChoice::Overwrite;
                let went = paste_onto_link(places, kind, sources, &dst, choice).await;
                let what = format!("{places:?} {kind:?} {unreadable:?}: {:?}", went.errors);
                // One rename moves it whole, without reading it.
                let renamed = kind == OpKind::Move
                    && matches!(places, Places::OneDisk | Places::OneServer)
                    && !unreadable.is_empty();
                if renamed {
                    let at = dst.join("x").join(unreadable);
                    let mode = std::fs::Permissions::from_mode(0o755);
                    std::fs::set_permissions(at, mode).unwrap();
                    assert!(went.errors.is_empty() && is_whole(&dst.join("x")), "{what}");
                } else {
                    mode(0o755);
                    let expected = if unreadable.is_empty() { 1 } else { 2 };
                    assert_eq!(went.errors.len(), expected, "{what}");
                    assert_eq!(target_of(dst.join("x")), root.join("home"), "{what}");
                    assert!(is_whole(&x), "{what}");
                }
                assert_eq!(temporaries(&dst), [""; 0], "{what}");
                assert_eq!(snapshot(&root.join("home")).len(), 1, "{what}");
                cleanup(root);
            }
        }
    }
}

/// Something goes wrong at every call the operation makes, one after the
/// other: the link is there as before, or the whole folder is, or the error
/// says where both are. Nothing of the source is ever gone without a copy.
#[tokio::test]
async fn overwrite_never_loses_the_link_or_the_source_whatever_fails() {
    for through in [false, true] {
        for places in if through {
            &TOGETHER[..]
        } else {
            &EVERYWHERE[..]
        } {
            for kind in KINDS {
                for wrong in [Wrong::Fails, Wrong::AnswerLost, Wrong::Dead, Wrong::Cancel] {
                    let mut at = 1;
                    while overwrite_with_trouble(*places, kind, through, wrong, at).await {
                        at += 1;
                    }
                    assert!(at > 20, "only {at} calls were seen");
                }
            }
        }
    }
}

/// Returns `false` when the operation had ended before its `at`-th call.
async fn overwrite_with_trouble(
    places: Places,
    kind: OpKind,
    through: bool,
    wrong: Wrong,
    at: usize,
) -> bool {
    let what = format!("{places:?} {kind:?} through: {through} {wrong:?} at {at}");
    let root = std::fs::canonicalize(tempdir()).unwrap();
    let (home, dst) = (root.join("home"), root.join("dst"));
    folder(&home);
    put(home.join("precious"), OLD);
    folder(&dst);
    link(&home, dst.join("x"));
    // Where the source really is, and how it is spelled.
    let (source, spelled) = if through {
        (home.join("x"), dst.join("x/x"))
    } else {
        (root.join("src/x"), root.join("src/x"))
    };
    fill(&source);

    let trip = Trip::at(at, wrong, Arc::default());
    let backend = Steps {
        trip: trip.clone(),
        ..places.backend()
    };
    let went = paste_with(
        places,
        backend,
        kind,
        &[spelled],
        &dst,
        |_| (LinkChoice::Overwrite, false),
        no_name_question,
    )
    .await;
    let what = format!("{what}: {:?}", went.errors);

    assert_eq!(read(home.join("precious")), OLD, "{what}");
    let said: String = went.errors.iter().map(|(_, err)| err.to_string()).collect();
    let is_link = |path: PathBuf| std::fs::read_link(path).is_ok_and(|target| target == home);
    let kept = is_link(dst.join("x"));
    let arrived = is_whole(&dst.join("x"));
    let left = temporaries(&dst);
    if kept {
        assert!(is_whole(&source), "{what}: the source is as it was");
    } else if !arrived {
        // Both renames back failed: the connection is gone.
        assert_eq!(wrong, Wrong::Dead, "{what}");
        assert!(left.iter().any(|name| is_link(dst.join(name))), "{what}");
        assert!(is_whole(&source), "{what}");
    }
    if kind == OpKind::Copy {
        assert!(is_whole(&source), "{what}");
    }
    // Whatever stays behind is named.
    for name in &left {
        assert!(said.contains(name.as_str()), "{what}: {left:?}");
    }
    if wrong == Wrong::Cancel {
        assert!(kept || arrived, "{what}");
        assert_eq!(went.cancelled, kept && trip.tripped(), "{what}");
        assert!(
            left.is_empty() && went.errors.is_empty(),
            "{what}: {left:?}"
        );
    }
    if went.errors.is_empty() && !went.cancelled {
        // `false` only when a Move left its source without saying so.
        assert!(arrived || !went.links.is_empty(), "{what}");
        assert_eq!(present(&source), kind == OpKind::Copy, "{what}");
    }
    cleanup(root);
    trip.tripped()
}
