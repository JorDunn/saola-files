//! A folder meets a link of the same name: Merge, Overwrite and Cancel
//! (issue #160).

use super::*;
use crate::core::vfs::FileId;

mod several_folders;
mod undo;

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
    /// Another program's link takes the name of one that is moved aside, just
    /// before that (`true`) or just after.
    intruder: Option<(PathBuf, bool)>,
    /// Says that the source and the destination are on two disks.
    tells_disks: bool,
    /// Cancel is pressed while the folder of this name is listed, once the
    /// flag is set.
    cancel_at_list: Option<(&'static str, Arc<AtomicBool>)>,
    /// Lists the item of this name at this place, and the others by name.
    /// Without it the order is the disk's own, which no test may rely on.
    listed_at: Option<(&'static str, usize)>,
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
    /// The answer gets lost, and every later call fails.
    LostThenDead,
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
            Wrong::LostThenDead if hit => {
                let _ = work.await;
                Err(injected("answer"))
            }
            Wrong::LostThenDead if self.at > 0 && now > self.at => Err(injected("every")),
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
        let mut listed = self.trip.call(LocalBackend::new().list(l)).await;
        if let (Some((name, place)), Ok(entries)) = (self.listed_at, &mut listed) {
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            if let Some(now) = entries.iter().position(|entry| entry.name == name) {
                let entry = entries.remove(now);
                entries.insert(place.min(entries.len()), entry);
            }
        }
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
        if !self.tells_disks && !self.remote {
            return self.trip.call(LocalBackend::new().identity(l)).await;
        }
        Ok(self.tells_disks.then(|| FileId {
            device: u64::from(l.path.ends_with("dst")),
            inode: 1,
            created: None,
            is_folder: true,
            is_link: false,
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
        // A server's rename never replaces.
        if self.remote && std::fs::symlink_metadata(&to.path).is_ok() {
            return Err(VfsError::AlreadyExists {
                location: to.to_string(),
            });
        }
        let aside = name_starts(&to.path, REPLACED_PREFIX);
        let intrude = |now_before: bool| {
            if let Some((target, before)) = &self.intruder
                && aside
                && now_before == *before
            {
                let _ = std::fs::remove_file(&from.path);
                link(target, &from.path);
            }
        };
        intrude(true);
        let renamed = self.trip.call(LocalBackend::new().rename(from, to)).await;
        intrude(false);
        renamed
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
            intruder: None,
            tells_disks: false,
            cancel_at_list: None,
            listed_at: None,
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
    /// How many files were counted before anything was written.
    files_total: usize,
    /// What a Move wrote down for its undo.
    record: Option<MoveRecord>,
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
        files_total: 0,
        record: None,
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
            OpEvent::Moved(record) => went.record = Some(record),
            OpEvent::Started { files_total, .. } => went.files_total = files_total,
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
                    assert_eq!(went.errors, [], "{what}: what was skipped is no error");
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

/// What replaces the link in these tests, by the name of its folder.
const REPLACEMENTS: [&str; 3] = ["link", "file", "folder"];

/// `home/l` (a link to `home/other`, a file or a folder), and `dst/l`, a link
/// to `home`. `home/other` has an `l` and a `z` of its own, which nobody picks.
fn three_of_a_name(replacement: &str, third: &str) -> PathBuf {
    let root = std::fs::canonicalize(tempdir()).unwrap();
    let home = root.join("home");
    folder(home.join("other"));
    folder(root.join("dst"));
    link(&home, root.join("dst/l"));
    match replacement {
        "link" => link(home.join("other"), home.join("l")),
        "file" => put(home.join("l"), NEW),
        _ => fill(&home.join("l")),
    }
    match third {
        "link" => link("precious", home.join("other/l")),
        "file" => put(home.join("other/l"), OLD),
        _ => folder(home.join("other/l")),
    }
    put(home.join("other/z"), OLD);
    // Taken there too if `dst/l` is a copy of `home/l`.
    if replacement == "folder" {
        put(home.join("l/z"), OLD);
    }
    put(home.join("z"), NEW);
    root
}

fn is_replacement(replacement: &str, at: &Path, home: &Path) -> bool {
    match replacement {
        "link" => std::fs::read_link(at).is_ok_and(|target| target == home.join("other")),
        "file" => std::fs::symlink_metadata(at).is_ok_and(|meta| meta.is_file()) && read(at) == NEW,
        _ => is_whole(at),
    }
}

/// Pastes with Overwrite as the answer to everything.
async fn overwrite_all(places: Places, kind: OpKind, sources: &[PathBuf], into: &Path) -> Went {
    let backend = places.backend();
    let on_link = |_: &LinkConflict| (LinkChoice::Overwrite, false);
    let on_name = |_: &Conflict| (ConflictChoice::Overwrite, false);
    paste_with(places, backend, kind, sources, into, on_link, on_name).await
}

#[tokio::test]
async fn whatever_replaces_a_link_only_what_was_picked_is_moved() {
    for places in TOGETHER {
        for kind in KINDS {
            for replacement in REPLACEMENTS {
                for third in ["link", "file", "folder"] {
                    for with_z in [false, true] {
                        let what = format!("{places:?} {kind:?} {replacement} {third} {with_z}");
                        let root = three_of_a_name(replacement, third);
                        let (home, dst) = (root.join("home"), root.join("dst"));
                        let mut sources = vec![dst.join("l/l")];
                        if with_z {
                            sources.push(dst.join("l/z"));
                            // Keeps a Move from renaming it beforehand.
                            put(dst.join("z"), OLD);
                        }
                        let other = snapshot(&home.join("other"));
                        let went = overwrite_all(places, kind, &sources, &dst).await;
                        assert!(went.errors.is_empty(), "{what}: {:?}", went.errors);
                        assert_eq!(snapshot(&home.join("other")), other, "{what}");
                        assert!(is_replacement(replacement, &dst.join("l"), &home), "{what}");
                        let stays = kind == OpKind::Copy;
                        assert_eq!(present(home.join("l")), stays, "{what}");
                        assert_eq!(present(home.join("z")), stays || !with_z, "{what}");
                        if with_z {
                            assert_eq!(read(dst.join("z")), NEW, "{what}");
                        }
                        assert_eq!(temporaries(&dst), [""; 0], "{what}");
                        cleanup(root);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn whatever_replaces_a_link_later_items_land_where_they_should() {
    for places in EVERYWHERE {
        for kind in KINDS {
            for replacement in REPLACEMENTS {
                let what = format!("{places:?} {kind:?} {replacement}");
                let root = three_of_a_name(replacement, "file");
                let (home, dst) = (root.join("home"), root.join("dst"));
                std::fs::remove_file(dst.join("l")).unwrap();
                link(&dst, dst.join("l"));
                put(dst.join("z"), OLD);
                let other = snapshot(&home.join("other"));
                let sources = [home.join("l"), home.join("z")];
                let went = overwrite_all(places, kind, &sources, &dst.join("l")).await;
                assert!(went.errors.is_empty(), "{what}: {:?}", went.errors);
                assert_eq!(snapshot(&home.join("other")), other, "{what}");
                assert!(is_replacement(replacement, &dst.join("l"), &home), "{what}");
                assert_eq!(read(dst.join("z")), NEW, "{what}");
                cleanup(root);
            }
        }
    }
}

/// Deeper in a folder, where a Move removes its originals at the end.
#[tokio::test]
async fn a_link_replaced_inside_a_tree_keeps_the_originals_right() {
    for places in TOGETHER {
        for kind in KINDS {
            let what = format!("{places:?} {kind:?}");
            let root = std::fs::canonicalize(tempdir()).unwrap();
            let (home, dst) = (root.join("home"), root.join("dst"));
            // `dst/pack/l` leads to `home`; the pack is picked through it.
            folder(home.join("pack"));
            folder(home.join("other/pack"));
            folder(dst.join("pack"));
            for name in ["a", "z"] {
                put(home.join("pack").join(name), NEW);
                put(home.join("other/pack").join(name), OLD);
            }
            link(home.join("other"), home.join("pack/l"));
            link("precious", home.join("other/pack/l"));
            link(&home, dst.join("pack/l"));
            let other = snapshot(&home.join("other"));
            let went = overwrite_all(places, kind, &[dst.join("pack/l/pack")], &dst).await;
            assert!(went.errors.is_empty(), "{what}: {:?}", went.errors);
            assert_eq!(snapshot(&home.join("other")), other, "{what}");
            for name in ["a", "z"] {
                assert_eq!(read(dst.join("pack").join(name)), NEW, "{what} {name}");
            }
            assert_eq!(target_of(dst.join("pack/l")), home.join("other"), "{what}");
            assert_eq!(present(home.join("pack")), kind == OpKind::Copy, "{what}");
            cleanup(root);
        }
    }
}

/// The destination is reached through the folder that is moved away.
#[tokio::test]
async fn a_moved_folder_that_the_destination_was_spelled_through_replaces_a_link() {
    for places in TOGETHER {
        for target in ["home", "file"] {
            let what = format!("{places:?} {target}");
            let root = std::fs::canonicalize(folder_meets_link("x", target)).unwrap();
            put(root.join("file"), OLD);
            link(root.join("dst"), root.join("src/x/way"));
            let into = root.join("src/x/way");
            let went = overwrite_all(places, OpKind::Move, &[root.join("src/x")], &into).await;
            assert!(went.errors.is_empty(), "{what}: {:?}", went.errors);
            assert!(is_whole(&root.join("dst/x")), "{what}");
            assert!(!present(root.join("src/x")), "{what}");
            assert_eq!(temporaries(&root.join("dst")), [""; 0], "{what}");
            cleanup(root);
        }
    }
}

/// An item that is gone doesn't stop the rest.
#[tokio::test]
async fn a_later_item_that_is_gone_is_reported_and_the_link_replaced() {
    let root = three_of_a_name("file", "file");
    let (home, dst) = (root.join("home"), root.join("dst"));
    let sources = [dst.join("l/l"), dst.join("l/gone/z"), dst.join("l/z")];
    let went = overwrite_all(Places::OneDisk, OpKind::Copy, &sources, &dst).await;
    let [(at, VfsError::NotFound { .. })] = &went.errors[..] else {
        panic!("{:?}", went.errors);
    };
    assert_eq!(at.path, sources[1]);
    assert!(is_replacement("file", &dst.join("l"), &home));
    assert_eq!(read(dst.join("z")), NEW);
    cleanup(root);
}

/// Another program puts a link in place just before, or just after, the old
/// one is moved aside.
#[tokio::test]
async fn a_link_that_another_program_puts_there_is_never_lost() {
    for places in EVERYWHERE {
        for kind in KINDS {
            // The last one leads where the old one does.
            for (before, target) in [(false, "theirs"), (true, "theirs"), (false, "home")] {
                let what = format!("{places:?} {kind:?} before: {before} {target}");
                let root = folder_meets_link("x", "home");
                let theirs = root.join(target);
                folder(&theirs);
                let backend = Steps {
                    intruder: Some((theirs.clone(), before)),
                    ..places.backend()
                };
                let went = paste_with(
                    places,
                    backend,
                    kind,
                    &[root.join("src/x")],
                    &root.join("dst"),
                    |_| (LinkChoice::Overwrite, false),
                    no_name_question,
                )
                .await;
                let what = format!("{what}: {:?}", went.errors);
                assert_eq!(target_of(root.join("dst/x")), theirs, "{what}");
                assert!(is_whole(&root.join("src/x")), "{what}");
                let left = temporaries(&root.join("dst"));
                if before {
                    assert_eq!(went.errors.len(), 1, "{what}");
                    assert_eq!(went.errors[0].1, link_changed_error("x"), "{what}");
                    assert_eq!(left, [""; 0], "{what}");
                } else {
                    assert!(!left.is_empty(), "{what}");
                    let said = went.errors[0].1.to_string();
                    for name in &left {
                        assert!(said.contains(name.as_str()), "{what}: {left:?}");
                    }
                }
                cleanup(root);
            }
        }
    }
}

// ── random operations ────────────────────────────────────────────────────

/// A small generator with a fixed seed, so that a failure comes back.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((mixed ^ (mixed >> 31)) % sides as u64) as usize
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.roll(from.len())]
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Item {
    File(String),
    Link(PathBuf),
    Folder,
}

/// All there is under `root`, by real path.
fn all_items(root: &Path) -> std::collections::BTreeMap<PathBuf, Item> {
    let mut items = std::collections::BTreeMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(at) = folders.pop() {
        for entry in std::fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            let kind = std::fs::symlink_metadata(&path).unwrap().file_type();
            let item = if kind.is_symlink() {
                Item::Link(target_of(&path))
            } else if kind.is_dir() {
                folders.push(path.clone());
                Item::Folder
            } else {
                Item::File(String::from_utf8(read(&path)).unwrap())
            };
            items.insert(path, item);
        }
    }
    items
}

/// `at` with the links in the folders above it followed.
fn real_entry(at: &Path) -> Option<PathBuf> {
    let parent = std::fs::canonicalize(at.parent()?).ok()?;
    Some(parent.join(at.file_name()?))
}

/// Few names, so that they meet often.
const NAMES: [&str; 3] = ["l", "x", "z"];

/// A random tree: folders two deep, files that all differ, and links.
fn random_tree(dice: &mut Dice) -> PathBuf {
    let root = std::fs::canonicalize(tempdir()).unwrap();
    let mut folders: Vec<PathBuf> = ["a", "b", "c"].iter().map(|name| root.join(name)).collect();
    folders.iter().for_each(folder);
    for level in 0..2 {
        for at in folders.clone() {
            for name in NAMES {
                let path = at.join(name);
                if !present(&path) && dice.roll(4) == level {
                    folder(&path);
                    folders.push(path);
                }
            }
        }
    }
    let mut files = Vec::new();
    for at in &folders {
        for name in NAMES {
            let path = at.join(name);
            if present(&path) {
                continue;
            }
            match dice.roll(6) {
                0 | 1 => {
                    put(&path, format!("file {}", files.len()).as_bytes());
                    files.push(path);
                }
                2 | 3 => link(dice.pick(&folders), &path),
                4 if !files.is_empty() => link(dice.pick(&files), &path),
                4 => link(root.join("gone"), &path),
                _ => {}
            }
        }
    }
    root
}

/// A random spelling of an item, often through links.
fn random_path(dice: &mut Dice, root: &Path) -> PathBuf {
    let mut at = root.join(dice.pick(&["a", "b", "c"]));
    for _ in 0..dice.roll(4) {
        let next = at.join(dice.pick(&NAMES));
        if next.is_dir() {
            at = next;
        }
    }
    at
}

/// Random operations on random trees full of links, also picked ones and
/// ones in the spelling of the sources and the destination. What was not
/// picked and not given up with an Overwrite is as before, no contents are
/// lost, and nothing that wasn't picked is copied.
#[tokio::test]
async fn random_operations_touch_only_what_was_picked() {
    let mut replaced_links = 0;
    for seed in 0..1500 {
        let mut dice = Dice(seed);
        let root = random_tree(&mut dice);
        let into = random_path(&mut dice, &root);
        let mut sources = Vec::new();
        for _ in 0..12 {
            let source = random_path(&mut dice, &root).join(dice.pick(&NAMES));
            if present(&source) && sources.len() < 3 && !sources.contains(&source) {
                sources.push(source);
            }
        }
        let kind = *dice.pick(&KINDS);
        let places = *dice.pick(&TOGETHER);
        let before = all_items(&root);
        let picked: Vec<PathBuf> = sources.iter().filter_map(|at| real_entry(at)).collect();
        let is_picked = |at: &Path| picked.iter().any(|picked| at.starts_with(picked));

        // The items that an Overwrite was answered for, as they were then.
        let given_up = std::cell::RefCell::new(Vec::new());
        let give_up = |at: &Location| {
            let real = real_entry(&at.path).expect("it exists");
            let held = all_items(real.parent().unwrap()).remove(&real);
            given_up.borrow_mut().push((real, held));
        };
        let dice = std::cell::RefCell::new(dice);
        let went = paste_with(
            places,
            places.backend(),
            kind,
            &sources,
            &into,
            |asked| match dice.borrow_mut().roll(8) {
                0 => (LinkChoice::Cancel, false),
                1 | 2 if asked.merge == MergeOffer::Possible => (LinkChoice::Merge, false),
                _ => {
                    give_up(&asked.dest);
                    (LinkChoice::Overwrite, false)
                }
            },
            |asked| match dice.borrow_mut().roll(8) {
                0 => (ConflictChoice::Skip, false),
                1 => (ConflictChoice::RenameCopy, false),
                _ => {
                    give_up(&asked.dest);
                    (ConflictChoice::Overwrite, false)
                }
            },
        )
        .await;
        let after = all_items(&root);
        let given_up = given_up.into_inner();
        let what = || {
            format!(
                "seed {seed}, {places:?} {kind:?} {sources:?} into {into:?}\nerrors {:?}\n\
                 given up {given_up:?}\nbefore {before:#?}\nafter {after:#?}",
                went.errors
            )
        };

        let is_given_up = |at: &Path| given_up.iter().any(|(gone, _)| gone == at);
        for (at, item) in &before {
            if (kind == OpKind::Copy || !is_picked(at)) && !is_given_up(at) {
                assert_eq!(after.get(at), Some(item), "{at:?} changed\n{}", what());
            }
        }
        let count = |items: &std::collections::BTreeMap<PathBuf, Item>, item: &Item| {
            items.values().filter(|other| *other == item).count()
        };
        let mut may_spread = Vec::new();
        for (_, item) in before.iter().filter(|(at, _)| is_picked(at)) {
            may_spread.push(item);
            // A link to a file is copied as that file.
            if let Item::Link(target) = item {
                may_spread.extend(before.get(target));
            }
        }
        for item in before.values() {
            if let Item::File(_) = item {
                let lost = count(&after, item) == 0;
                let agreed = given_up.iter().any(|(_, held)| held.as_ref() == Some(item));
                assert!(!lost || agreed, "{item:?} is lost\n{}", what());
                let spread = count(&after, item) > count(&before, item);
                assert!(
                    !spread || may_spread.contains(&item),
                    "{item:?} was not picked\n{}",
                    what()
                );
            }
        }
        let hidden = |at: &&PathBuf| at.to_string_lossy().contains(".midgard-files-");
        assert_eq!(after.keys().find(hidden), None, "{}", what());
        replaced_links += given_up
            .iter()
            .filter(|(_, held)| matches!(held, Some(Item::Link(_))))
            .count();
        cleanup(root);
    }
    assert!(replaced_links > 200, "only {replaced_links} links replaced");
}
