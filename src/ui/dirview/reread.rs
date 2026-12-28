//! Readings of the shown folder are numbered, so that one which is answered
//! late does not put older rows over newer ones, and the view knows which are
//! still on the way.
//!
//! The first does not hold while an inline rename runs: `sent_rename.rs` has
//! rules of its own for rows that are out of date then, and reads again when
//! a rename that worked ends. After a refused one the older rows stay; what
//! the watcher reported meanwhile is read again (`details.rs`).

use std::sync::Arc;

use iced::Task;

use crate::core::fs::entry::FileEntry;
use crate::core::vfs::{Location, VfsError};

use super::{DirectoryView, Event, Message};

impl DirectoryView {
    /// The number of a reading that is about to start. It is on the way
    /// until the number is dropped.
    pub(super) fn number_listing(&mut self) -> Arc<u64> {
        // Readings stopped before this one can no longer bring anything back.
        if !self.listing_awaited() {
            self.details.forget_removed();
        }
        self.details.overtake();
        self.listings
            .retain(|(_, number)| number.strong_count() > 0);
        self.readings = self.readings.wrapping_add(1);
        let number = Arc::new(self.readings);
        self.listings
            .push((self.location.clone(), Arc::downgrade(&number)));
        number
    }

    /// `update`'s `Message::Read` arm.
    pub(super) fn on_read(
        &mut self,
        number: Arc<u64>,
        location: Location,
        result: Result<Vec<FileEntry>, VfsError>,
    ) -> (Task<Message>, Option<Event>) {
        // Dropping the number says this reading has answered.
        let answered = *number;
        drop(number);
        let overtaken = answered < self.newest_landed && !self.sent_renames.any_running();
        if overtaken || location != self.location {
            // It may have been the last one on the way.
            return (self.read_details(), None);
        }
        self.newest_landed = self.newest_landed.max(answered);
        let listed = result.is_ok();
        let (task, event) = self.on_listed(location, result);
        if listed {
            self.finish_bulk_rename(answered);
        }
        (Task::batch([task, self.read_details()]), event)
    }
}
