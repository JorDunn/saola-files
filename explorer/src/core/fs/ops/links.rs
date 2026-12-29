//! A folder meets a link of the same name at the destination: the question
//! ([`LinkConflict`]) and what its answers do.
//!
//! **Merge** puts the files into the folder the link leads to. They are
//! written under that folder's real path and not through the link, so a link
//! that changes later sends nothing elsewhere. It is refused when that folder
//! is the source, inside it or around it.
//!
//! **Overwrite** puts the folder in the link's place. The copy is built under
//! a [`PARTIAL_PREFIX`] name beside the link. Only when all of it is there is
//! the link renamed aside, the copy given the name and the link removed. A
//! step that fails undoes the ones before it. An error or a Cancel before
//! that removes the copy and leaves the link alone. A Move on one disk
//! renames the source folder into place instead, by the same steps. Any other
//! Move removes its originals at the very end (`ExecContext::remove_moved`).
//!
//! The paths of the operation itself may go through the link that is being
//! replaced and would lead somewhere else afterwards, so all of them are
//! turned into real paths first (`ExecContext::settle_paths`).
//!
//! **Undo** takes a Merge back like any other merge: item by item, out of the
//! folder the link leads to. A folder that took a link's place stays, and the
//! undo says so: it is written down as one [`MoveStep::Replaced`].
//!
//! **Cancel** stops the operation, like Cancel in the progress strip.

use std::path::PathBuf;

use super::*;

/// The folder `source` meets the link `dest`.
#[derive(Debug, Clone)]
pub struct LinkConflict {
    pub source: Location,
    pub dest: Location,
    /// Where the link leads: the real path of the folder if Merge is
    /// possible, otherwise what the link says. `None` if it can't be read.
    pub leads_to: Option<PathBuf>,
    pub merge: MergeOffer,
}

/// Whether the folder can be merged into what the link leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeOffer {
    Possible,
    /// It leads to a folder, but one that can't be read, or one that is the
    /// source, inside it or around it.
    Refused,
    /// It leads to a file or nowhere, or that can't be told.
    NoFolder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkChoice {
    Merge,
    Overwrite,
    /// Stop the whole operation.
    Cancel,
}

/// The answer to an [`OpEvent::LinkConflict`].
#[derive(Debug, Clone, Copy)]
pub struct LinkDecision {
    pub choice: LinkChoice,
    /// Do the same for every later folder that meets a link. A Merge that
    /// isn't possible there is asked about again.
    pub apply_to_all: bool,
}

/// A folder being built beside a link, to take its place.
pub(super) struct Swap {
    link: Location,
    /// What the link said when the person was asked.
    was: Option<PathBuf>,
    /// The length of `ExecContext::moved`, `errors` and `record` when it
    /// began.
    moved_before: usize,
    errors_before: usize,
    recorded_before: usize,
    /// The same for the modes that wait, and for those that failed.
    pub(super) deferred_before: usize,
    pub(super) unset_before: usize,
}

/// Why a folder didn't get a link's place.
enum SwapFailed {
    /// It couldn't be renamed. The link is as before.
    NotRenamed(VfsError),
    /// The link isn't the one the person was asked about, or couldn't be
    /// moved aside. It is as before.
    Refused(VfsError),
    /// The link couldn't be put back. The error says where to look; nothing
    /// may be removed.
    Stranded(VfsError),
}

impl OpenFolder {
    /// Where the folder is once it is filled and in place.
    pub(super) fn landed_at(&self) -> &Location {
        self.swap.as_ref().map_or(&self.dest, |swap| &swap.link)
    }

    /// The step for a folder that has taken the place of a link.
    pub(super) fn replaced_link(&self) -> Option<MoveStep> {
        self.swap.as_ref().map(|swap| MoveStep::Replaced {
            from: self.source.clone(),
            to: swap.link.clone(),
        })
    }
}

impl ExecContext {
    /// Asks what to do with the folder `source`, whose name the link `dest`
    /// has, and does it.
    pub(super) async fn folder_meets_link(
        &mut self,
        source: Location,
        dest: Location,
        before: FileEntry,
        source_backend: &dyn Backend,
    ) {
        let link = self.dest_backend.read_link(&dest).await.ok();
        let leads_to_folder = link
            .as_ref()
            .is_some_and(|link| link.leads_to == Some(EntryKind::Directory));
        let place = if leads_to_folder {
            self.merge_place(&source, &dest).await.ok()
        } else {
            None
        };
        let was = link.map(|link| link.path);
        let conflict = LinkConflict {
            source: source.clone(),
            dest: dest.clone(),
            leads_to: place
                .as_ref()
                .map(|place| place.path.clone())
                .or_else(|| was.clone()),
            merge: match (&place, leads_to_folder) {
                (Some(_), _) => MergeOffer::Possible,
                (None, true) => MergeOffer::Refused,
                (None, false) => MergeOffer::NoFolder,
            },
        };
        let choice = self.ask_about_link(conflict).await;
        if self.is_cancelled() {
            return;
        }
        // The question may have been open for a long time.
        if choice != LinkChoice::Cancel
            && let Err(err) = self.check_held(&source).await
        {
            self.errors.push((source, err));
            return;
        }
        let begun = match choice {
            LinkChoice::Merge => {
                self.merge_through(&source, &dest, before, place, source_backend)
                    .await
            }
            LinkChoice::Overwrite => {
                self.overwrite_link(&source, &dest, before, was, source_backend)
                    .await
            }
            LinkChoice::Cancel => {
                self.cancel.store(true, Ordering::Relaxed);
                self.cancelled = true;
                return;
            }
        };
        if let Err(err) = begun {
            self.errors.push((source, err));
        }
    }

    /// The answer for one link: the remembered one where it can be done,
    /// otherwise the person's. A question nobody can answer is a Cancel.
    async fn ask_about_link(&mut self, conflict: LinkConflict) -> LinkChoice {
        match self.remembered_link {
            Some(LinkChoice::Merge) if conflict.merge != MergeOffer::Possible => {}
            Some(choice) => return choice,
            None => {}
        }
        let (reply, mut answer) = mpsc::channel(1);
        if !send_event(&mut self.tx, OpEvent::LinkConflict { conflict, reply }).await {
            return LinkChoice::Cancel;
        }
        let Some(decision) = answer.next().await else {
            return LinkChoice::Cancel;
        };
        if decision.apply_to_all {
            self.remembered_link = Some(decision.choice);
        }
        self.confirm_paths().await;
        decision.choice
    }

    /// The real path of the folder that the link `dest` leads to, if `source`
    /// can be merged into it.
    async fn merge_place(&self, source: &Location, dest: &Location) -> Result<Location, VfsError> {
        let backend = self.dest_backend.as_ref();
        let place = backend.real_path(dest).await?;
        if !is_real_directory(&backend.metadata(&place).await?) {
            return Err(VfsError::NotADirectory {
                location: place.to_string(),
            });
        }
        if same_backend(source, dest) {
            for (inner, outer) in [(&place, &self.root), (source, &place)] {
                match backend.is_inside(inner, outer).await {
                    Ok(false) => {}
                    Ok(true) => {
                        return Err(VfsError::Other {
                            message: crate::tr!("link-merge-into-itself"),
                        });
                    }
                    Err(err) => return Err(into_itself_unknown(&err)),
                }
            }
        }
        backend.list(&place).await?;
        Ok(place)
    }

    /// Enters `source` with the folder behind the link `dest` as its
    /// destination, if that is still `place`.
    async fn merge_through(
        &mut self,
        source: &Location,
        dest: &Location,
        before: FileEntry,
        place: Option<Location>,
        source_backend: &dyn Backend,
    ) -> Result<(), VfsError> {
        let (children, partly_read) = source_backend.list_reporting_gaps(source).await?;
        let now = self.merge_place(source, dest).await?;
        if place.as_ref() != Some(&now) {
            return Err(link_changed(dest));
        }
        self.open.push(OpenFolder {
            source: source.clone(),
            dest: now,
            before,
            children: children.into_iter(),
            swap: None,
            partly_read,
            made: false,
        });
        if partly_read {
            self.fail_partly_read(source);
        }
        Ok(())
    }

    /// Puts `source` in the place of the link `dest`: at once if one rename
    /// can move it, otherwise by entering it with a new folder beside the
    /// link as its destination ([`Self::finish_swap`] does the rest).
    async fn overwrite_link(
        &mut self,
        source: &Location,
        dest: &Location,
        before: FileEntry,
        was: Option<PathBuf>,
        source_backend: &dyn Backend,
    ) -> Result<(), VfsError> {
        if !self.dest_backend.caps().contains(Caps::RENAME_IN_PLACE) {
            return Err(VfsError::Other {
                message: crate::tr!("link-overwrite-unsupported"),
            });
        }
        // Wherever the link leads: the paths may also go through `source`,
        // which a Move takes away.
        let (source, dest) = self.settle_paths(source, dest).await?;
        let Some(parent) = dest.parent() else {
            return Err(link_changed(&dest));
        };
        let (children, partly_read) = source_backend.list_reporting_gaps(&source).await?;
        let replaced = MoveStep::Replaced {
            from: source.clone(),
            to: dest.clone(),
        };
        if self.may_rename() && !self.on_two_disks(&source, &parent).await {
            match self.swap_in(&source, &dest, was.as_deref()).await {
                Ok(leftover) => {
                    self.picked.arrive(&dest);
                    self.record.push(replaced);
                    self.count_tree_done(&dest).await;
                    return leftover.map_or(Ok(()), Err);
                }
                Err(SwapFailed::Refused(err)) => return Err(err),
                Err(SwapFailed::Stranded(err)) => {
                    self.picked.arrive(&dest);
                    // It may have been moved all the same.
                    if let Err(VfsError::NotFound { .. }) = source_backend.metadata(&source).await {
                        self.record.push(replaced);
                    }
                    return Err(err);
                }
                // Another disk, say. A copy can still do it.
                Err(SwapFailed::NotRenamed(_)) => {}
            }
        }
        for _ in 0..TEMP_NAME_ATTEMPTS {
            let temp = parent.join(temp_name(PARTIAL_PREFIX));
            match self.dest_backend.mkdir_private(&temp).await {
                Ok(()) => {}
                Err(VfsError::AlreadyExists { .. }) => continue,
                Err(err) => {
                    // It may have been made all the same.
                    let _ = self.dest_backend.remove(&temp).await;
                    return Err(err);
                }
            }
            let unread = source.clone();
            self.open.push(OpenFolder {
                source,
                dest: temp,
                before,
                children: children.into_iter(),
                swap: Some(Swap {
                    link: dest,
                    was,
                    moved_before: self.moved.len(),
                    errors_before: self.errors.len(),
                    recorded_before: self.record.step_count(),
                    deferred_before: self.deferred_modes.len(),
                    unset_before: self.unset_modes.count(),
                }),
                partly_read,
                made: true,
            });
            // After `errors_before`, so that the unfinished copy never takes
            // the link's place.
            if partly_read {
                self.fail_partly_read(&unread);
            }
            return Ok(());
        }
        Err(VfsError::AlreadyExists {
            location: dest.to_string(),
        })
    }

    /// Whether the two are known to be on different disks, where no rename
    /// can work: then the link need not be touched to find that out.
    async fn on_two_disks(&self, a: &Location, b: &Location) -> bool {
        let backend = self.dest_backend.as_ref();
        match (backend.identity(a).await, backend.identity(b).await) {
            (Ok(Some(a)), Ok(Some(b))) => a.device != b.device,
            _ => false,
        }
    }

    /// Whether items may be moved by renaming them now. Not into a folder
    /// that is still being built: if that is given up, the originals must
    /// still be where they were. Nor out of a folder that wasn't read
    /// completely, which keeps everything it holds.
    pub(super) fn may_rename(&self) -> bool {
        self.rename_moves
            && self
                .open
                .iter()
                .all(|folder| folder.swap.is_none() && !folder.partly_read)
    }

    /// Everything in `folder` was dealt with. One that was built beside a
    /// link now takes the link's place, if nothing is missing from it. `true`
    /// if the folder is where it belongs.
    pub(super) async fn finish_swap(&mut self, folder: &OpenFolder) -> bool {
        let Some(swap) = &folder.swap else {
            return true;
        };
        // Folders made under the temporary name. Nothing else can have been
        // written down since: nothing is renamed into a folder being built.
        self.record.forget_folders_made_since(swap.recorded_before);
        if self.is_cancelled() {
            self.give_up_swap(folder).await;
            return false;
        }
        let failed = if self.errors.len() > swap.errors_before {
            VfsError::Other {
                message: crate::tr!("link-overwrite-incomplete", name = file_name_of(&swap.link)),
            }
        } else {
            match self
                .swap_in(&folder.dest, &swap.link, swap.was.as_deref())
                .await
            {
                Ok(leftover) => {
                    self.picked.arrive(&swap.link);
                    if let Some(err) = leftover {
                        self.errors.push((folder.source.clone(), err));
                    }
                    // Removing any of the originals makes the whole folder
                    // one that is here to stay.
                    for moved in self.moved.iter_mut().skip(swap.moved_before) {
                        moved.step = folder.replaced_link();
                        if let Some(dating) = &mut moved.dating
                            && let Ok(rest) = dating.at.path.strip_prefix(&folder.dest.path)
                        {
                            dating.at = swap.link.join(rest);
                        }
                        if let Some(copy) = &mut moved.folder
                            && let Ok(rest) = copy.at.path.strip_prefix(&folder.dest.path)
                        {
                            copy.at = swap.link.join(rest);
                        }
                    }
                    return true;
                }
                Err(SwapFailed::Stranded(err)) => {
                    self.picked.arrive(&swap.link);
                    self.moved.truncate(swap.moved_before);
                    self.deferred_modes.truncate(swap.deferred_before);
                    self.errors.push((folder.source.clone(), err));
                    return false;
                }
                Err(SwapFailed::NotRenamed(err) | SwapFailed::Refused(err)) => err,
            }
        };
        self.errors.push((folder.source.clone(), failed));
        self.give_up_swap(folder).await;
        false
    }

    /// Leaves every folder the walk is in, and removes what was built to
    /// take a link's place.
    pub(super) async fn leave_open_folders(&mut self) {
        while let Some(folder) = self.open.pop() {
            self.give_up_swap(&folder).await;
        }
    }

    /// Removes the unfinished copy, if `folder` was one, and forgets that its
    /// originals were to be removed. Not stopped by a Cancel.
    async fn give_up_swap(&mut self, folder: &OpenFolder) {
        let Some(swap) = &folder.swap else {
            return;
        };
        self.moved.truncate(swap.moved_before);
        self.deferred_modes.truncate(swap.deferred_before);
        self.record.forget_folders_made_since(swap.recorded_before);
        let (tx, _) = mpsc::channel(1); // nobody needs to hear of this
        let mut removal = RemovalState {
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
            items_done: 0,
            errors: Vec::new(),
            omitted: 0,
            cancelled: false,
        };
        let backend = self.dest_backend.as_ref();
        let held = match parent_and_name(&folder.dest) {
            Ok((parent, name)) => Chain::open(backend, parent)
                .await
                .map(|chain| (chain, name)),
            Err(err) => Err(err),
        };
        match held {
            Ok((mut chain, name)) => remove_tree(&mut removal, backend, &mut chain, name).await,
            Err(err) => removal.fail(folder.dest.clone(), err),
        }
        if removal.failure_count() == 0 {
            // Nothing is left to say a mode of.
            self.unset_modes.forget_since(swap.unset_before);
        }
        if removal.failure_count() > 0 {
            let message = crate::tr!("cancel-partial-left", name = file_name_of(&folder.dest));
            self.errors
                .push((folder.source.clone(), VfsError::Other { message }));
        }
    }

    /// Whether `at` is a link that says `target`; any link will do if that
    /// isn't known.
    async fn is_link_to(&self, at: &Location, target: Option<&Path>) -> Result<bool, VfsError> {
        let backend = self.dest_backend.as_ref();
        if !backend.metadata(at).await?.is_symlink {
            return Ok(false);
        }
        match target {
            Some(target) => Ok(backend.read_link(at).await?.path == target),
            None => Ok(true),
        }
    }

    /// Gives the folder `from` the name of the link `link`, which goes.
    /// Returns what to report if the link is still there under another name.
    /// Every rename is a no-replace one, so nothing else is ever replaced.
    async fn swap_in(
        &self,
        from: &Location,
        link: &Location,
        was: Option<&Path>,
    ) -> Result<Option<VfsError>, SwapFailed> {
        let backend = self.dest_backend.as_ref();
        match self.is_link_to(link, was).await {
            Ok(true) => {}
            // Somebody deleted it meanwhile: the name is free.
            Err(VfsError::NotFound { .. }) => {
                let renamed = backend.rename_noreplace(from, link).await;
                return renamed.map(|()| None).map_err(SwapFailed::NotRenamed);
            }
            Ok(false) => return Err(SwapFailed::Refused(link_changed(link))),
            Err(err) => return Err(SwapFailed::Refused(err)),
        }
        let Some(parent) = link.parent() else {
            return Err(SwapFailed::Refused(link_changed(link)));
        };
        let aside = parent.join(temp_name(REPLACED_PREFIX));
        let moved_aside = backend.rename_noreplace(link, &aside).await;
        // Looked at again under a name nobody else uses: only the link that
        // the person was asked about may be removed below.
        let failed = match (moved_aside, self.is_link_to(&aside, was).await) {
            (Ok(()), Ok(true)) => None,
            (Ok(()), Ok(false)) => Some(SwapFailed::Refused(link_changed(link))),
            (Ok(()), Err(err)) | (Err(err), _) => Some(SwapFailed::Refused(err)),
        };
        let failed = match failed {
            Some(failed) => failed,
            None => match backend.rename_noreplace(from, link).await {
                Ok(()) => match backend.metadata(link).await {
                    Ok(entry) if is_real_directory(&entry) => {
                        let kept = backend.remove(&aside).await.is_err();
                        return Ok(kept.then(|| VfsError::Other {
                            message: crate::tr!("link-kept", old = file_name_of(&aside)),
                        }));
                    }
                    // Nothing may be removed while it can't be told where
                    // the folder is.
                    _ => return Err(SwapFailed::Stranded(link_stranded(from, link, &aside))),
                },
                Err(err) => SwapFailed::NotRenamed(err),
            },
        };
        // Twice, so that one lost request doesn't cost the link its name.
        let back = backend.rename_noreplace(&aside, link).await.is_ok()
            || backend.rename_noreplace(&aside, link).await.is_ok();
        // It may never have left its place. A link there doesn't show that:
        // it can be another program's, with the old one still aside.
        let is_aside = !matches!(
            backend.metadata(&aside).await,
            Err(VfsError::NotFound { .. })
        );
        if back || (!is_aside && matches!(self.is_link_to(link, was).await, Ok(true))) {
            Err(failed)
        } else {
            Err(SwapFailed::Stranded(link_stranded(from, link, &aside)))
        }
    }

    /// Every Overwrite of `dest` with a file or a link begins here. If `dest`
    /// is a link that paths of this operation may go through, they are turned
    /// into real ones first: afterwards the link leads elsewhere or is gone,
    /// and a Move would remove an item nobody picked. A link to a file counts
    /// too: another program can have swapped a folder behind it for that file
    /// while the question was open. Returns `source` and `dest` as they are to
    /// be used from now on. (A folder that replaces a link always settles the
    /// paths; see [`Self::overwrite_link`].)
    pub(super) async fn before_replacing(
        &mut self,
        source: &Location,
        dest: &Location,
    ) -> Result<(Location, Location), VfsError> {
        let unchanged = (source.clone(), dest.clone());
        // Looked at now: the question may have been open for a while.
        match self.dest_backend.metadata(dest).await {
            Ok(entry) if entry.is_symlink => {}
            Ok(_) | Err(VfsError::NotFound { .. }) => return Ok(unchanged),
            Err(err) => return Err(err),
        }
        match self.settle_paths(source, dest).await {
            // No item to be read is where the link is, so none of their paths
            // goes through it: a link to a file can go without real paths.
            Err(_) if !self.reads_from(dest) && self.leads_to_no_folder(dest).await => {
                Ok(unchanged)
            }
            settled => settled,
        }
    }

    /// Whether any item still to be read is on the backend of `at`.
    fn reads_from(&self, at: &Location) -> bool {
        std::iter::once(&self.root)
            .chain(&self.waiting)
            .any(|source| same_backend(source, at))
    }

    /// Whether the link at `at` is known to lead to something else than a
    /// folder.
    async fn leads_to_no_folder(&self, at: &Location) -> bool {
        let link = self.dest_backend.read_link(at).await;
        link.is_ok_and(|link| {
            link.leads_to
                .is_some_and(|kind| kind != EntryKind::Directory)
        })
    }

    /// Looks whether the paths of a Move still lead where they did, after a
    /// time in which anything can have happened. If not, it can't be undone.
    pub(super) async fn confirm_paths(&mut self) {
        if self.is_move
            && !self
                .real_names
                .still_lead_there(&self.resolve, self.settled)
                .await
        {
            self.record.doubt();
        }
    }

    /// Turns every path this operation still uses into its real one, so that
    /// none goes through a link that is about to be replaced. The waiting
    /// items stay spelled as picked: [`Picked`] knows where they really are.
    /// What was written down for the undo is turned too ([`RealNames`]).
    /// Changes nothing if anything fails. Returns `source` and `dest` the same
    /// way.
    async fn settle_paths(
        &mut self,
        source: &Location,
        dest: &Location,
    ) -> Result<(Location, Location), VfsError> {
        if self.settled {
            return Ok((source.clone(), dest.clone()));
        }
        if self.real_names.incomplete {
            return Err(path_unknown());
        }
        // A Move has looked at this above. For a Copy it is only the items
        // still to come that matter.
        if self
            .waiting
            .iter()
            .any(|source| self.picked.is_untold(source))
        {
            return Err(path_unknown());
        }
        self.confirm_paths().await;
        let mut real = RealPaths::new(self.resolve.clone(), self.dest_dir.clone());
        let root = real.entry(&self.root).await?;
        let new_dest = real.entry(dest).await?;
        let dest_dir = real.folder(&self.dest_dir).await?;
        let mut open_dests = Vec::with_capacity(self.open.len());
        for folder in &self.open {
            open_dests.push(real.folder(&folder.dest).await?);
        }

        // The walk never follows a link in the source, so all it holds is
        // spelled as the top-level folder plus real folders.
        if let (Some(old), Some(new)) = (self.root.parent(), root.parent()) {
            self.holders.respell(&old, &new);
        }
        let old_root = std::mem::replace(&mut self.root, root);
        let rebase = |at: &Location| match at.path.strip_prefix(&old_root.path) {
            Ok(rest) if rest.as_os_str().is_empty() => self.root.clone(),
            Ok(rest) => self.root.join(rest),
            Err(_) => at.clone(),
        };
        let new_source = rebase(source);
        for (folder, dest) in self.open.iter_mut().zip(open_dests) {
            folder.source = rebase(&folder.source);
            folder.dest = dest;
        }
        for moved in &mut self.moved {
            moved.source = rebase(&moved.source);
            if let Some(step) = &mut moved.step {
                self.real_names.respell(step);
            }
        }
        self.kept = self.kept.iter().map(rebase).collect();
        self.record.respell(|step| self.real_names.respell(step));
        self.dest_dir = dest_dir;
        self.settled = true;
        Ok((new_source, new_dest))
    }
}

/// Where the paths of a Move really led before it changed anything. The steps
/// of the Move are written down as its paths are spelled, and turned into real
/// ones with this at the end, or before a link that they may go through is
/// replaced. By then it is too late to look: the Move may have taken away the
/// folders, or a link among them.
#[derive(Default)]
pub(super) struct RealNames {
    /// Each picked item.
    pub(super) sources: HashMap<Location, Location>,
    /// The destination folder.
    pub(super) dest: HashMap<Location, Location>,
    /// The picked items that could not be looked at, and why. They are left
    /// out.
    pub(super) lost: HashMap<Location, VfsError>,
    /// The picked items that are there, but where can't be told.
    pub(super) untold: HashSet<Location>,
    /// Something couldn't be looked up, so no such link may be replaced.
    incomplete: bool,
    /// Something is known to be reached in a way that can't be looked up, so
    /// nothing may be undone.
    unsure: bool,
    /// Every folder that was looked up: as spelled, really, and which one it
    /// was, where that can be told.
    folders: Vec<(Location, Location, Option<FileId>)>,
}

impl RealNames {
    pub(super) async fn of(sources: &[Location], dest_dir: &Location, resolve: &Resolve) -> Self {
        let mut real = RealPaths::new(resolve.clone(), dest_dir.clone());
        let mut names = RealNames::default();
        let mut found = real.folder(dest_dir).await;
        if found.is_err() {
            // Again, so that one lost request changes nothing.
            found = real.folder(dest_dir).await;
        }
        match found {
            Ok(found) => {
                names.dest.insert(dest_dir.clone(), found);
            }
            Err(err) => names.miss(&err),
        }
        for source in sources {
            let mut found = real.entry(source).await;
            if found.is_err() {
                found = real.entry(source).await;
            }
            match found {
                Ok(found) => {
                    names.sources.insert(source.clone(), found);
                }
                Err(err) => match item_error(resolve, source).await {
                    Some(why) => {
                        names.lost.insert(source.clone(), why);
                    }
                    // It is there, and only where it is can't be told.
                    None => {
                        names.untold.insert(source.clone());
                        names.miss(&err);
                    }
                },
            }
        }
        for (spelled, real) in real.seen {
            let id = identity_of(resolve, &real).await;
            names.folders.push((spelled, real, id));
        }
        names
    }

    fn miss(&mut self, err: &VfsError) {
        self.incomplete = true;
        // A backend that never tells is taken by its word, as always.
        self.unsure |= !matches!(err, VfsError::Unsupported { .. });
    }

    /// Whether every path still leads to the folder it led to at the start.
    /// Another program can point a link elsewhere while a question is open.
    /// Then the Move goes on in another folder than the record says. With
    /// `settled` only the real paths are in use any more.
    pub(super) async fn still_lead_there(&self, resolve: &Resolve, settled: bool) -> bool {
        for (spelled, real, id) in &self.folders {
            let spelled = if settled { real } else { spelled };
            let mut now = RealPaths::new(resolve.clone(), real.clone());
            let mut found = now.folder(spelled).await;
            if found.is_err() {
                found = now.folder(spelled).await;
            }
            match found {
                Ok(found) if found == *real => {
                    let now = identity_of(resolve, real).await;
                    if id.is_some() && now.is_some() && now != *id {
                        return false;
                    }
                }
                // The Move itself can have taken it, with another picked item.
                // Nothing leads elsewhere then.
                Err(VfsError::NotFound { .. }) if spelled == real => {}
                _ => return false,
            }
        }
        true
    }

    /// Turns a finished `record` into real paths, unless that `is_done`: the
    /// Move may have taken away a link that its own paths go through. Paths
    /// that couldn't be looked up stay as they were spelled.
    pub(super) async fn settle(&self, record: &mut MoveRecord, resolve: &Resolve, is_done: bool) {
        if !record.is_empty() && (self.unsure || !self.still_lead_there(resolve, is_done).await) {
            record.doubt();
        }
        if !is_done {
            record.respell(|step| self.respell(step));
        }
        if !self.incomplete {
            record.has_real_paths();
        }
        record.look_for_nested(self.sources.values());
        for (spelled, real) in &self.dest {
            record.add_alias(real.clone(), spelled.clone());
        }
        for (spelled, real) in &self.sources {
            if let (Some(spelled), Some(real)) = (spelled.parent(), real.parent()) {
                record.add_alias(real, spelled);
            }
        }
        record.finish();
    }

    fn respell(&self, step: &mut MoveStep) {
        match step {
            MoveStep::Renamed { from, to, .. }
            | MoveStep::Replaced { from, to }
            | MoveStep::Copied { from, to }
            | MoveStep::FolderMade { from, to, .. } => {
                *from = real_name(&self.sources, from);
                *to = real_name(&self.dest, to);
            }
            MoveStep::FolderRemoved(folder) => folder.at = real_name(&self.sources, &folder.at),
        }
    }
}

/// Why the item at `at` can't be looked at, or `None` if it can.
async fn item_error(resolve: &Resolve, at: &Location) -> Option<VfsError> {
    let Some(backend) = resolve(at) else {
        return Some(no_backend(at));
    };
    if backend.metadata(at).await.is_ok() {
        return None;
    }
    // Again, so that one lost request leaves nothing out.
    backend.metadata(at).await.err()
}

async fn identity_of(resolve: &Resolve, at: &Location) -> Option<FileId> {
    resolve(at)?.identity(at).await.ok().flatten()
}

/// `at` with the innermost of `names` that it is, or is in, in its real
/// spelling. One that is in none has its real spelling already.
fn real_name(names: &HashMap<Location, Location>, at: &Location) -> Location {
    let mut above = Some(at.clone());
    while let Some(folder) = above {
        if let Some(real) = names.get(&folder) {
            return match at.path.strip_prefix(&folder.path) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real.clone(),
            };
        }
        above = folder.parent();
    }
    at.clone()
}

/// Looks up real paths, each folder once.
struct RealPaths {
    resolve: Resolve,
    /// A place whose backend has to know real paths. Another backend that
    /// doesn't can't lead through the link either.
    must_know: Location,
    /// The real path of each folder looked up, by how it was spelled.
    seen: HashMap<Location, Location>,
}

impl RealPaths {
    fn new(resolve: Resolve, must_know: Location) -> Self {
        RealPaths {
            resolve,
            must_know,
            seen: HashMap::new(),
        }
    }

    /// The real path of the item `at` itself: a link is not followed, the
    /// folder it is in is.
    async fn entry(&mut self, at: &Location) -> Result<Location, VfsError> {
        match (at.parent(), at.path.file_name()) {
            (Some(parent), Some(name)) => Ok(self.folder(&parent).await?.join(name)),
            _ => self.folder(at).await,
        }
    }

    async fn folder(&mut self, at: &Location) -> Result<Location, VfsError> {
        if let Some(real) = self.seen.get(at) {
            return Ok(real.clone());
        }
        let backend = (self.resolve)(at).ok_or_else(|| no_backend(at))?;
        let real = match backend.real_path(at).await {
            Ok(real) => real,
            Err(VfsError::Unsupported { .. }) if !same_backend(at, &self.must_know) => {
                return Ok(at.clone());
            }
            Err(err) => return Err(err),
        };
        // Some servers answer with a path that still goes through a link.
        let mut above = Some(real.clone());
        while let Some(folder) = above {
            if backend.metadata(&folder).await?.is_symlink {
                return Err(path_unknown());
            }
            above = folder.parent();
        }
        self.seen.insert(at.clone(), real.clone());
        Ok(real)
    }
}

/// The error for a link that stays because it isn't known what goes through it.
fn path_unknown() -> VfsError {
    VfsError::Other {
        message: crate::tr!("link-overwrite-path-unknown"),
    }
}

/// The error for a link that is no longer the one the person was asked about.
fn link_changed(link: &Location) -> VfsError {
    VfsError::Other {
        message: crate::tr!("link-changed", name = file_name_of(link)),
    }
}

/// The error for a link that was moved aside and couldn't be put back.
fn link_stranded(from: &Location, link: &Location, aside: &Location) -> VfsError {
    VfsError::Other {
        message: crate::tr!(
            "link-overwrite-stranded",
            name = file_name_of(link),
            new = file_name_of(from),
            old = file_name_of(aside)
        ),
    }
}
