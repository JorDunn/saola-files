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
//! A folder that holds only such items isn't made again at its old place
//! either: it would come back empty.

use std::collections::HashSet;
use std::time::SystemTime;

use crate::core::vfs::Location;

/// One thing a Move did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoveStep {
    /// `from` is at `to` now, by one rename onto a free name. A folder went
    /// with everything in it.
    Renamed { from: Location, to: Location },
    /// `from` took the place of what was at `to`.
    Replaced { from: Location, to: Location },
    /// `from` was copied to the free name `to`, and then removed.
    Copied { from: Location, to: Location },
    /// The folder `to` was made, to hold what is in the folder `from`.
    FolderMade { from: Location, to: Location },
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
}

/// Everything one Move did, in order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveRecord {
    steps: Vec<MoveStep>,
    /// The picked items of which something was moved, for the label.
    items: Vec<Location>,
    /// Steps that took something away from its old place.
    taken: usize,
    /// `taken` when the last picked item ended.
    taken_before: usize,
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
            record.push(MoveStep::Renamed { from, to });
            record.end_item(item);
        }
        record
    }

    pub fn push(&mut self, step: MoveStep) {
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

    /// Works out what an undo does, and what it leaves.
    pub fn plan(&self) -> UndoPlan {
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
                MoveStep::Renamed { from, to } => plan.steps.push(UndoMoveStep::PutBack {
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
                MoveStep::FolderMade { from, to } => {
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
        plan
    }

    /// Whether an undo would bring anything back.
    pub fn can_be_undone(&self) -> bool {
        self.plan()
            .steps
            .iter()
            .any(|step| !matches!(step, UndoMoveStep::RemoveFolder(_)))
    }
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
