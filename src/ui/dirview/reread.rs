//! Readings of the shown folder are numbered, so that one which is answered
//! late does not put older rows over newer ones. This does not hold while an
//! inline rename runs: `sent_rename.rs` has rules of its own for rows that
//! are out of date then, and reads again when the rename ends.

use iced::Task;

use crate::core::fs::entry::FileEntry;
use crate::core::vfs::{Location, VfsError};

use super::{DirectoryView, Event, Message};

impl DirectoryView {
    /// `update`'s `Message::Read` arm.
    pub(super) fn on_read(
        &mut self,
        number: u64,
        location: Location,
        result: Result<Vec<FileEntry>, VfsError>,
    ) -> (Task<Message>, Option<Event>) {
        let overtaken = number < self.newest_landed && !self.sent_renames.any_running();
        if overtaken || location != self.location {
            return (Task::none(), None);
        }
        self.newest_landed = self.newest_landed.max(number);
        let newer_on_the_way = number < self.readings;
        let (task, event) = self.on_listed(location, result);
        // Details read now could be newer than the listing still to come.
        self.loading |= newer_on_the_way;
        (Task::batch([task, self.read_details()]), event)
    }
}
