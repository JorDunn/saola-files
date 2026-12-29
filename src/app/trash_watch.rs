//! Keeps the Trash view up to date while it is on screen: read again when this
//! window's own file work ends, and when another program changes the trash
//! (see `ui::trashview`). Off screen there is nothing to do, because opening
//! the view reads it.
//!
//! Disks that come and go are watched the same way, by the mount table.

use iced::{Subscription, Task};

use super::{App, Message, trash_task};

impl App {
    /// Something that can have put items into the trash, or taken them out,
    /// has ended.
    pub(super) fn reload_shown_trash(&mut self) -> Task<Message> {
        if !self.trash_active {
            return Task::none();
        }
        trash_task(self.trash_view.load())
    }

    pub(super) fn trash_subscription(&self) -> Subscription<Message> {
        if !self.trash_active {
            return Subscription::none();
        }
        self.trash_view.subscription().map(Message::Trash)
    }

    pub(super) fn trash_mounts_subscription(&self) -> Subscription<Message> {
        if !self.trash_active {
            return Subscription::none();
        }
        self.trash_view.mounts_subscription().map(Message::Trash)
    }
}
