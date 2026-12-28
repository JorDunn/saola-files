//! What was picked, and whether a path still means it ([`Picked`]).
//!
//! The items of one operation can be in several folders, and the path of one
//! can go through a name that the operation changes for another: an item is
//! moved away and something else arrives under its name, or a link on the way
//! is moved or replaced. So where each picked item really is gets noted before
//! anything changes, and the item is worked on there. One whose place was
//! taken by the time of its turn is left out and named in the error.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use super::links::RealNames;
use super::*;

#[derive(Default)]
pub(super) struct Picked {
    /// Each picked item as it is spelled now: where it really was at the
    /// start, or why it could not be looked at then.
    noted: HashMap<Location, Result<Location, VfsError>>,
    /// The real places where this operation has put something, all of them on
    /// the destination's backend.
    arrived: HashSet<PathBuf>,
    /// The items whose real place isn't known, though a link leads to them.
    untold: HashSet<Location>,
    /// The destination folder, as it was asked for and as it really is.
    dest: Option<(Location, Location)>,
}

impl Picked {
    pub(super) fn new(sources: &[Location], dest_dir: &Location, names: &RealNames) -> Self {
        let noted = sources
            .iter()
            .map(|source| {
                let noted = match names.lost.get(source) {
                    Some(err) => Err(err.clone()),
                    // Spelled as it is where the backend can't say.
                    None => Ok(names.sources.get(source).unwrap_or(source).clone()),
                };
                (source.clone(), noted)
            })
            .collect();
        let real_dest = names.dest.get(dest_dir).unwrap_or(dest_dir);
        Picked {
            noted,
            untold: names.untold.clone(),
            arrived: HashSet::new(),
            dest: Some((dest_dir.clone(), real_dest.clone())),
        }
    }

    /// Something was put at `at`, a path in the destination.
    pub(super) fn arrive(&mut self, at: &Location) {
        let real = match &self.dest {
            Some((dest, real)) if same_backend(at, dest) => {
                match at.path.strip_prefix(&dest.path) {
                    Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                    _ => at.clone(),
                }
            }
            _ => at.clone(),
        };
        self.arrived.insert(real.path);
    }

    /// The item noted as `old` is spelled `new` from here on.
    pub(super) fn respell(&mut self, old: &Location, new: &Location) {
        if old != new
            && let Some(noted) = self.noted.get(old).cloned()
        {
            self.noted.insert(new.clone(), noted);
        }
    }

    /// Where to work from for the item spelled `source`: where it really was
    /// at the start, however its path leads by now. Fails if this operation
    /// has put something there since, which is then not what was picked. A
    /// path that was not picked itself is returned as it is.
    pub(super) fn real(&self, source: &Location) -> Result<Location, VfsError> {
        let real = match self.noted.get(source) {
            Some(Ok(real)) => real,
            Some(Err(err)) => return Err(err.clone()),
            None => return Ok(source.clone()),
        };
        // Where that isn't known, anything new may be on its way.
        if self.untold.contains(source) && !self.arrived.is_empty() {
            return Err(replaced());
        }
        // Something new at the item's name, or at a name above it.
        if let Some((_, dest)) = &self.dest
            && same_backend(real, dest)
            && real.path.ancestors().any(|at| self.arrived.contains(at))
        {
            return Err(replaced());
        }
        Ok(real.clone())
    }
}

/// The error for a path that means something else than it did.
fn replaced() -> VfsError {
    VfsError::Other {
        message: crate::tr!("error-picked-replaced"),
    }
}
