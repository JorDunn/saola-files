//! What a Move really did, step by step, so that an undo takes back exactly
//! that and nothing that was at the destination before.
//!
//! The engine (`core::fs::ops`) writes a [`MoveRecord`] while it works and
//! hands it over in `OpEvent::Moved`, also after a Cancel or a failure. The
//! undo stack keeps it in `UndoEntry::Move`, and [`MoveRecord::plan`] turns
//! it into what to do.
//!
//! **An undo is the record read backwards.** The folders a merge emptied and
//! removed come back first, the items are renamed back into them, and a
//! folder the Move had to make at the destination goes last, if it is empty.
//! A folder both sides had is in no step, so it stays, with everything that
//! was in it.
//!
//! **Two kinds of step are never taken back**, and the person is told:
//!
//! - [`MoveStep::Replaced`]: the item took the place of another one, which is
//!   gone. Moving it away again would not bring that one back.
//! - [`MoveStep::Copied`]: the item was copied and its original removed (to
//!   another disk, say). No rename can bring it back.
//!
//! A Move can also go on with what it moved itself: two picked folders of one
//! name, say, or an item and the folder it is in. Undoing all of it backwards
//! is still exact, but not undoing a part. So if one of these two kinds is in
//! such a Move, nothing is taken back ([`UndoPlan::tangled`]).
//!
//! A folder that holds only such items isn't made again at its old place
//! either: it would come back empty.
//!
//! **A toast offers an undo only if it takes back all that was moved**
//! ([`MoveRecord::can_be_undone`]). With one of these two kinds in the Move,
//! a button could take back only the rest. Ctrl+Z does that, and says what
//! stayed.

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use crate::core::vfs::{FileId, Location};

/// One thing a Move did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveStep {
    /// `from` is at `to` now, by one rename onto a free name. A folder went
    /// with everything in it.
    Renamed {
        from: Location,
        to: Location,
        /// Which item it is, where that could be told. Looked up at once:
        /// another program can change it for another before the Move ends.
        id: Option<FileId>,
    },
    /// `from` took the place of what was at `to`.
    Replaced { from: Location, to: Location },
    /// `from` was copied to the free name `to`, and then removed.
    Copied { from: Location, to: Location },
    /// The folder `to` was made, to hold what is in the folder `from`.
    FolderMade {
        from: Location,
        to: Location,
        /// The same as in [`MoveStep::Renamed`].
        id: Option<FileId>,
    },
    /// The folder `from` was removed, with nothing left in it.
    FolderRemoved(RemovedFolder),
}

/// A folder that is gone, and what it takes to make it again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedFolder {
    pub at: Location,
    /// Its permission bits, where the backend can tell.
    pub mode: Option<u32>,
    /// When it was modified, before the Move took anything out of it.
    pub modified: Option<SystemTime>,
    /// Which folder it was, where that could be told. Older undo steps know it
    /// by this.
    pub id: Option<FileId>,
}

/// Everything one Move did, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveRecord {
    steps: Vec<MoveStep>,
    /// The picked items of which something was moved, for the label.
    items: Vec<Location>,
    /// The folder the items were moved into, as it was asked for.
    destination: Option<Location>,
    /// Steps that took something away from its old place.
    taken: usize,
    /// `taken` when the last picked item ended.
    taken_before: usize,
    /// Folders whose paths went through a link: the other spellings of each,
    /// by its real path. The steps have the real ones; other undo entries may
    /// have the others.
    aliases: HashMap<Location, Vec<Location>>,
    /// Whether a picked item was inside another one.
    nested: bool,
    /// Whether all the steps have real paths, that go through no link.
    is_real: bool,
    /// [`UndoPlan::unsure`].
    unsure: bool,
    /// [`Self::can_be_undone`], worked out once by [`Self::finish`].
    offers_undo: Option<bool>,
}

/// What an undo of a Move has to do, in this order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UndoPlan {
    pub steps: Vec<UndoMoveStep>,
    /// Items that replaced another one, and stay.
    pub replaced: Vec<(Location, Location)>,
    /// Items that were copied, and stay. A folder of which nothing comes
    /// back stands for everything in it.
    pub copied: Vec<(Location, Location)>,
    /// Nothing is taken back, because steps that stay and steps that could
    /// be undone build on each other. The other fields are empty.
    pub tangled: bool,
    /// Nothing is taken back, because a path of the Move led elsewhere or
    /// nowhere by the end, or couldn't be looked up. Then it isn't certain
    /// which items are whose. The other fields are empty.
    pub unsure: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoMoveStep {
    MakeFolder(RemovedFolder),
    PutBack { from: Location, to: Location },
    RemoveFolder(Location),
}

impl MoveRecord {
    /// A record of plain renames, `(from, to)`, each a picked item.
    pub fn of_renames(pairs: impl IntoIterator<Item = (Location, Location)>) -> Self {
        let mut record = MoveRecord::default();
        for (from, to) in pairs {
            let item = from.clone();
            record.destination = record.destination.or_else(|| to.parent());
            record.push(MoveStep::Renamed { from, to, id: None });
            record.end_item(item);
        }
        record
    }

    /// The Move was asked to put its items into `folder`.
    pub fn set_destination(&mut self, folder: Location) {
        self.destination = Some(folder);
    }

    /// The folder the items were moved into: as it was asked for first, then
    /// any other paths the Move knows it by. Empty if it was never set.
    pub fn destination(&self) -> Vec<Location> {
        let Some(asked) = &self.destination else {
            return Vec::new();
        };
        let mut names = vec![asked.clone()];
        // Through a link, the steps have the folder's real path instead.
        let real = self.aliases.iter();
        let real = real.filter(|(_, spellings)| spellings.contains(asked));
        names.extend(real.map(|(real, _)| real.clone()));
        let others: Vec<_> = names.iter().flat_map(|at| self.other_names(at)).collect();
        names.extend(others);
        names
    }

    /// A folder that took a link's place is one step, however many originals
    /// go, so the same [`MoveStep::Replaced`] again is not added.
    pub fn push(&mut self, step: MoveStep) {
        if matches!(step, MoveStep::Replaced { .. }) && self.steps.last() == Some(&step) {
            return;
        }
        if !matches!(step, MoveStep::FolderMade { .. }) {
            self.taken += 1;
        }
        self.steps.push(step);
    }

    /// The picked item `source` is dealt with.
    pub fn end_item(&mut self, source: Location) {
        if self.taken > self.taken_before {
            self.items.push(source);
        }
        self.taken_before = self.taken;
    }

    /// How many steps there are.
    pub fn step_count(&self) -> usize {
        self.steps.len()
    }

    /// Drops every [`MoveStep::FolderMade`] after the first `kept` steps:
    /// those folders are gone, or have other names now.
    pub fn forget_folders_made_since(&mut self, kept: usize) {
        let later = self.steps.split_off(kept.min(self.steps.len()));
        let is_made = |step: &MoveStep| matches!(step, MoveStep::FolderMade { .. });
        self.steps
            .extend(later.into_iter().filter(|step| !is_made(step)));
    }

    /// Looks whether any of the `picked` items, by their real paths, is inside
    /// another one.
    pub fn look_for_nested<'a>(&mut self, picked: impl Iterator<Item = &'a Location>) {
        let picked: HashSet<&Location> = picked.collect();
        self.nested = picked.iter().any(|item| {
            let folder = item.parent();
            folder.is_some_and(|folder| is_at_or_in(&folder, &picked))
        });
    }

    /// The steps have only real paths from now on.
    pub fn has_real_paths(&mut self) {
        self.is_real = true;
    }

    pub fn is_real(&self) -> bool {
        self.is_real
    }

    /// It isn't certain that the steps are about the folders they name.
    pub fn doubt(&mut self) {
        self.unsure = true;
    }

    /// Nothing more is written down. Works out now what the app asks later on
    /// the thread that draws its window.
    pub fn finish(&mut self) {
        self.offers_undo = Some(self.works_out_to_something());
    }

    /// Remembers that the folder `real` was called `spelled`.
    pub fn add_alias(&mut self, real: Location, spelled: Location) {
        if real == spelled {
            return;
        }
        // One real folder has few spellings, but a Move can have many folders.
        let spellings = self.aliases.entry(real).or_default();
        if !spellings.contains(&spelled) {
            spellings.push(spelled);
        }
    }

    /// The other paths that `at` had when this Move began.
    pub fn other_names(&self, at: &Location) -> Vec<Location> {
        let mut names = Vec::new();
        if self.aliases.is_empty() {
            return names;
        }
        // Looked up for `at` and each folder it is in, not by going through
        // all the aliases: this is asked for every item of a Move.
        let mut above = Some(at.clone());
        while let Some(real) = above {
            if let Some(spellings) = self.aliases.get(&real)
                && let Ok(rest) = at.path.strip_prefix(&real.path)
            {
                names.extend(
                    spellings
                        .iter()
                        .map(|spelled| match rest.as_os_str().is_empty() {
                            true => spelled.clone(),
                            false => spelled.join(rest),
                        }),
                );
            }
            above = real.parent();
        }
        names
    }

    /// Changes how the paths of the steps are spelled.
    pub fn respell(&mut self, change: impl FnMut(&mut MoveStep)) {
        self.steps.iter_mut().for_each(change);
    }

    /// How many steps took something away from its old place.
    pub fn taken(&self) -> usize {
        self.taken
    }

    /// Whether nothing was moved. Something may still have been copied.
    pub fn is_empty(&self) -> bool {
        self.taken == 0
    }

    pub fn items(&self) -> &[Location] {
        &self.items
    }

    /// Where the items are now that an undo would act on.
    pub fn held_at(&self) -> impl Iterator<Item = &Location> {
        self.steps.iter().filter_map(|step| match step {
            MoveStep::Renamed { to, .. } | MoveStep::FolderMade { to, .. } => Some(to),
            _ => None,
        })
    }

    /// As if made on a server, which can't tell one item from another.
    #[cfg(test)]
    pub fn forget_identities(&mut self) {
        for step in &mut self.steps {
            match step {
                MoveStep::Renamed { id, .. } | MoveStep::FolderMade { id, .. } => *id = None,
                MoveStep::FolderRemoved(folder) => folder.id = None,
                MoveStep::Replaced { .. } | MoveStep::Copied { .. } => {}
            }
        }
    }

    /// Which items [`Self::held_at`] are, where the Move could tell.
    pub fn identities(&self) -> impl Iterator<Item = (&Location, FileId)> {
        self.steps.iter().filter_map(|step| match step {
            MoveStep::Renamed { to, id, .. } | MoveStep::FolderMade { to, id, .. } => {
                Some((to, (*id)?))
            }
            _ => None,
        })
    }

    /// Works out what an undo does, and what it leaves.
    pub fn plan(&self) -> UndoPlan {
        if self.unsure {
            return UndoPlan {
                unsure: true,
                ..UndoPlan::default()
            };
        }
        if self.is_tangled() {
            return UndoPlan {
                tangled: true,
                ..UndoPlan::default()
            };
        }
        // The folders above each item that comes back, and above each one
        // that stays, on both sides.
        let mut above_back = HashSet::new();
        let mut above_stays = HashSet::new();
        for step in &self.steps {
            match step {
                MoveStep::Renamed { from, .. } => add_above(&mut above_back, from),
                MoveStep::Replaced { from, to } | MoveStep::Copied { from, to } => {
                    add_above(&mut above_stays, from);
                    add_above(&mut above_stays, to);
                }
                MoveStep::FolderMade { .. } | MoveStep::FolderRemoved(_) => {}
            }
        }

        let mut plan = UndoPlan::default();
        // Removed folders that are not made again. Read backwards, a folder
        // comes before what was in it.
        let mut stay_gone: HashSet<&Location> = HashSet::new();
        let mut copied = Vec::new();
        for step in self.steps.iter().rev() {
            match step {
                MoveStep::Renamed { from, to, .. } => plan.steps.push(UndoMoveStep::PutBack {
                    from: from.clone(),
                    to: to.clone(),
                }),
                MoveStep::Replaced { from, to } => plan.replaced.push((from.clone(), to.clone())),
                MoveStep::Copied { from, to } => copied.push((from, to)),
                MoveStep::FolderRemoved(folder) => {
                    let at = &folder.at;
                    let parent_gone = at.parent().is_some_and(|above| stay_gone.contains(&above));
                    if above_back.contains(at) || !(above_stays.contains(at) || parent_gone) {
                        plan.steps.push(UndoMoveStep::MakeFolder(folder.clone()));
                    } else {
                        stay_gone.insert(at);
                    }
                }
                MoveStep::FolderMade { from, to, .. } => {
                    if !stay_gone.contains(from) && !above_stays.contains(to) {
                        plan.steps.push(UndoMoveStep::RemoveFolder(to.clone()));
                    }
                }
            }
        }

        let mut named = HashSet::new();
        for (from, to) in copied.into_iter().rev() {
            let mut outermost = (from.clone(), to.clone());
            while let (Some(from), Some(to)) = (outermost.0.parent(), outermost.1.parent())
                && stay_gone.contains(&from)
            {
                outermost = (from, to);
            }
            if named.insert(outermost.0.clone()) {
                plan.copied.push(outermost);
            }
        }
        plan.replaced.reverse();
        // A folder the Move made and nothing went into is left alone too, if
        // there is nothing to bring back: such an undo changes nothing.
        let removes = |step: &UndoMoveStep| matches!(step, UndoMoveStep::RemoveFolder(_));
        if plan.steps.iter().all(removes) {
            plan.steps.clear();
        }
        plan
    }

    /// Whether something stays, and the steps build on each other.
    fn is_tangled(&self) -> bool {
        let stays =
            |step: &MoveStep| matches!(step, MoveStep::Replaced { .. } | MoveStep::Copied { .. });
        self.steps.iter().any(stays) && self.builds_on_itself()
    }

    /// Whether the steps can only be undone all together, or backwards up to
    /// some point. Either one went on with what an earlier one had put
    /// somewhere: took it, or put something into it or in its place. Or it
    /// took a folder that an earlier one had taken an item from or put one in.
    /// Or one picked item was inside another.
    pub fn builds_on_itself(&self) -> bool {
        if self.nested {
            return true;
        }
        let mut placed: HashSet<&Location> = HashSet::new();
        let mut above_touched = HashSet::new();
        for step in &self.steps {
            let (from, to) = match step {
                MoveStep::Renamed { from, to, .. }
                | MoveStep::Replaced { from, to }
                | MoveStep::Copied { from, to }
                | MoveStep::FolderMade { from, to, .. } => (from, Some(to)),
                MoveStep::FolderRemoved(folder) => (&folder.at, None),
            };
            if [Some(from), to]
                .into_iter()
                .flatten()
                .any(|at| is_at_or_in(at, &placed))
            {
                return true;
            }
            let is_item = !matches!(
                step,
                MoveStep::FolderMade { .. } | MoveStep::FolderRemoved(_)
            );
            if is_item && above_touched.contains(from) {
                return true;
            }
            add_above(&mut above_touched, from);
            if let Some(to) = to {
                add_above(&mut above_touched, to);
            }
            // Every merge fills the folders it made.
            if !matches!(step, MoveStep::FolderMade { .. }) {
                placed.extend(to);
            }
        }
        false
    }

    /// Every item that was moved, `(from, to)`.
    pub fn moved(&self) -> impl Iterator<Item = (&Location, &Location)> {
        self.steps.iter().filter_map(|step| match step {
            MoveStep::Renamed { from, to, .. }
            | MoveStep::Replaced { from, to }
            | MoveStep::Copied { from, to } => Some((from, to)),
            _ => None,
        })
    }

    /// Whether to offer an undo: it would bring something back, and would
    /// leave nothing where the Move put it.
    pub fn can_be_undone(&self) -> bool {
        self.offers_undo
            .unwrap_or_else(|| self.works_out_to_something())
    }

    fn works_out_to_something(&self) -> bool {
        let plan = self.plan();
        !plan.steps.is_empty() && plan.copied.is_empty() && plan.replaced.is_empty()
    }
}

/// Whether `at` is one of `places` or inside one.
fn is_at_or_in(at: &Location, places: &HashSet<&Location>) -> bool {
    let mut next = Some(at.clone());
    while let Some(place) = next {
        if places.contains(&place) {
            return true;
        }
        next = place.parent();
    }
    false
}

/// Adds every folder above `location` to `folders`.
fn add_above(folders: &mut HashSet<Location>, location: &Location) {
    let mut next = location.parent();
    // Once a folder is in, so is everything above it.
    while let Some(folder) = next
        && !folders.contains(&folder)
    {
        next = folder.parent();
        folders.insert(folder);
    }
}
