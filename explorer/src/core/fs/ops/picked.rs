//! What was picked, and whether a path still means it ([`Picked`]).
//!
//! The items of one operation can be in several folders, and the path of one
//! can go through a name that the operation changes for another: an item is
//! moved away and something else arrives under its name, or a link on the way
//! is moved or replaced. So where each picked item really is gets noted before
//! anything changes, and the item is worked on there. One whose place was
//! taken by the time of its turn is left out and named in the error.
//!
//! [`Picked::arrive`] has to hear of every new entry that can be at a picked
//! item's place: every write inside a folder being filled. The first renames
//! and a Copy's new folder beside its original only write to free names at the
//! top of the folder pasted into. Nothing has been taken out of there, so no
//! picked item can have had such a name.
//!
//! Where a server can't say where a link leads, an item is taken by the path
//! it was picked with, and only what arrives on that path as spelled is
//! noticed. If the path goes through a link, and the operation moves that link
//! or changes what is where it leads, then what is under the path by the
//! item's turn is moved or copied. That can be something nobody picked, and no
//! error says so.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use super::links::RealNames;
use super::*;

#[derive(Default)]
pub(super) struct Picked {
    /// Each picked item as it was picked: where it really was at the start,
    /// or why it could not be looked at then.
    noted: HashMap<Location, Result<Location, VfsError>>,
    /// The real places where this operation has put something, all of them on
    /// the destination's backend.
    arrived: HashSet<PathBuf>,
    /// The items whose real place can't be told.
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
                    // By its path as spelled where the backend can't say.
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

    /// Whether it can't be told where the item picked as `source` really is.
    pub(super) fn is_untold(&self, source: &Location) -> bool {
        self.untold.contains(source)
    }

    /// Where the item picked as `source` was at the start, as far as that
    /// could be told.
    pub(super) fn noted_place(&self, source: &Location) -> Location {
        match self.noted.get(source) {
            Some(Ok(real)) => real.clone(),
            _ => source.clone(),
        }
    }

    /// Where to work from for the item picked as `source`: where it really was
    /// at the start, however its path leads by now. Fails if this operation
    /// has put something there since, which is then not what was picked. A
    /// path that was not picked itself is returned as it is.
    pub(super) fn real(&self, source: &Location) -> Result<Location, VfsError> {
        let real = match self.noted.get(source) {
            Some(Ok(real)) => real,
            Some(Err(err)) => return Err(err.clone()),
            None => return Ok(source.clone()),
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    /// An item that could not be looked at when the operation began may be
    /// there by its turn. It is still not what was picked.
    #[test]
    fn an_item_that_could_not_be_looked_at_is_left_out() {
        let source = Location::local("/later/f");
        let dest = Location::local("/dst");
        let why = VfsError::NotFound {
            location: source.to_string(),
        };
        let mut names = RealNames::default();
        names.lost.insert(source.clone(), why.clone());
        let picked = Picked::new(std::slice::from_ref(&source), &dest, &names);
        assert_eq!(picked.real(&source), Err(why));
    }
}
