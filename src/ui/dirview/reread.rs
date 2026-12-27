//! Reading the shown folder again after file work, for a folder that is not
//! watched. Who is read again is the app's rule (`src/app/reread.rs`); this
//! is what the view does about it.

use std::ffi::OsString;

use iced::Task;

use super::sent_rename::Marks;
use super::{DirectoryView, Message};

impl DirectoryView {
    /// How many readings of a folder this view has started.
    pub fn readings(&self) -> u64 {
        self.readings
    }

    /// Lists the folder again, keeping the rows on screen until the new ones
    /// are there. `renamed` is `(name before, name after)` of items that the
    /// work gave another name.
    ///
    /// A reading already under way can be from before the work ended. A
    /// second one beside it could be answered first and then be overwritten
    /// by the older rows, so the second starts when the first has landed.
    pub fn read_again(&mut self, renamed: Vec<(OsString, OsString)>) -> Task<Message> {
        self.renamed_back = renamed;
        if self.loading {
            self.read_again = true;
            Task::none()
        } else {
            self.load()
        }
    }

    /// The reading owed since [`Self::read_again`], once one has landed.
    pub(super) fn start_owed_reading(&mut self) -> Task<Message> {
        if std::mem::take(&mut self.read_again) {
            self.load()
        } else {
            Task::none()
        }
    }

    /// Moves the selection, the cursor, the Shift anchor and an open rename
    /// field to the names that renamed items have in the new listing. Called
    /// when `entries` has just been replaced.
    pub(super) fn follow_renamed_back(&mut self, marks: &mut Marks) {
        // Not from rows that are still the ones from before the work.
        if !self.read_again {
            let mut renamed = std::mem::take(&mut self.renamed_back);
            // An item that did not get its name is left alone.
            renamed.retain(|(_, to)| self.has_entry(to));
            self.selection.rename_all(&renamed);
            marks.rename_all(&renamed);
            if let Some(state) = self.rename.as_mut()
                && let Some((_, to)) = renamed.iter().find(|(from, _)| *from == state.original)
            {
                // Text the person has typed stays.
                if state.is_untouched() {
                    state.buffer = to.to_string_lossy().into_owned();
                }
                state.original = to.clone();
            }
        }
    }
}
