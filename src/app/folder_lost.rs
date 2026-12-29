//! A view's folder has gone from its place: deleted, renamed, unmounted or
//! replaced (`dirview::Event::FolderLost`). The view has let go of its own
//! state; this lets go of what `App` holds about the items that were there,
//! so that none of it acts on whatever has the same path now.
//!
//! What is dropped or stopped is reported as a failure, not as a refusal:
//! several come at once, and a later refusal would replace a refusal.

use std::ffi::OsString;

use iced::Task;

use skidbladnir::core::failure::{Failure, Operation};
use skidbladnir::core::fs::ops::{OpKind, OpRequest};
use skidbladnir::core::vfs::{Location, VfsError};
use skidbladnir::tr;
use skidbladnir::ui::display_name;

use super::reread::is_within;
use super::{App, Message};

impl App {
    /// `unsent` is a new name that was being typed: `(old name, typed)`.
    pub(super) fn on_folder_lost(
        &mut self,
        folder: Location,
        unsent: Option<(OsString, String)>,
    ) -> Task<Message> {
        // The entry of an item that is now under another folder of this name
        // must know it for its own before it acts (`core::fs::undo`).
        self.undo_stack.distrust(std::slice::from_ref(&folder));

        let reason = || VfsError::Other {
            message: tr!("folder-lost-reason"),
        };

        let asked_about = |location: &Location| is_within(location, &folder);
        if self
            .pending_delete
            .as_ref()
            .is_some_and(|pending| pending.locations().iter().any(asked_about))
            && let Some(pending) = self.pending_delete.take()
        {
            let failures = pending
                .into_locations()
                .iter()
                .map(|location| Failure::at(location, reason()))
                .collect();
            self.report_new(Operation::Delete, failures);
        }

        if self
            .pending_bulk_rename
            .as_ref()
            .is_some_and(|pending| is_within(pending.dialog.dir(), &folder))
        {
            self.pending_bulk_rename = None;
            self.report_new(Operation::Rename, vec![Failure::at(&folder, reason())]);
        }

        let shown_in_properties = self.pending_properties.as_ref().is_some_and(|pending| {
            pending
                .properties
                .items
                .iter()
                .any(|(location, _)| is_within(location, &folder))
        });
        if shown_in_properties {
            self.close_properties();
        }

        if let Some(request) = &self.active_op
            && works_in(request, &folder)
        {
            request.request_cancel();
            // A question it is waiting on closes too: with its sender gone
            // the engine stops instead of acting on an answer.
            self.pending_conflict = None;
            self.pending_link_conflict = None;
            let operation = match request.kind {
                OpKind::Copy => Operation::Copy,
                OpKind::Move => Operation::Move,
                OpKind::Trash => Operation::Trash,
                OpKind::Delete => Operation::Delete,
            };
            self.report_new(operation, vec![Failure::at(&folder, reason())]);
        }

        if let Some((old, typed)) = unsent {
            let message = tr!(
                "folder-lost-rename",
                name = display_name::readable_words(&typed)
            );
            let failure = Failure::at(&folder.join(&old), VfsError::Other { message });
            self.report_new(Operation::Rename, vec![failure]);
        }
        Task::none()
    }
}

/// Whether `request` writes into `folder`, or takes items from inside it. An
/// operation on the folder itself, such as the move that takes it away, goes
/// on.
fn works_in(request: &OpRequest, folder: &Location) -> bool {
    let writes =
        matches!(request.kind, OpKind::Copy | OpKind::Move) && is_within(&request.dest_dir, folder);
    writes
        || request
            .sources
            .iter()
            .any(|source| source != folder && is_within(source, folder))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use iced::futures::StreamExt;

    use skidbladnir::core::failure::Operation;
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::fs::ops::{self, OpEvent, OpKind};
    use skidbladnir::core::vfs::Location;
    use skidbladnir::ui::dirview::{self, BulkRenameRequest};
    use skidbladnir::{cli, config, core};

    use crate::app::App;
    use crate::test_dir::TestDir;

    fn app() -> App {
        App::new(
            config::Config::default(),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0
    }

    fn lose(app: &mut App, folder: &Location, unsent: Option<(OsString, String)>) {
        let id = app.focused;
        let event = dirview::Event::FolderLost(folder.clone(), unsent);
        let _ = app.handle_directory_event(id, event);
    }

    fn entry(name: &str) -> FileEntry {
        FileEntry {
            name: name.into(),
            kind: EntryKind::File,
            size: 1,
            modified: None,
            is_symlink: false,
            mode: None,
        }
    }

    fn gone() -> Location {
        Location::local("/nonexistent/disk")
    }

    #[test]
    fn a_question_about_items_of_the_folder_is_closed_and_said() {
        let mut app = app();
        let _ = app.ask_to_delete(vec![gone().join("a")]);
        lose(&mut app, &gone(), None);
        assert!(app.pending_delete.is_none());
        assert!(app.error_notice.is_showing());
        assert!(app.active_op.is_none());
    }

    #[test]
    fn a_question_about_items_elsewhere_stays() {
        let mut app = app();
        let _ = app.ask_to_delete(vec![Location::local("/nonexistent/other/a")]);
        lose(&mut app, &gone(), None);
        assert!(app.pending_delete.is_some());
        assert!(!app.error_notice.is_showing());
    }

    #[test]
    fn the_dialogs_for_items_of_the_folder_are_closed() {
        let mut app = app();
        let _ = app.open_bulk_rename(BulkRenameRequest {
            dir: gone(),
            selected: vec!["a".into(), "b".into()],
            others: Vec::new(),
        });
        let _ = app.open_properties(vec![(gone().join("a"), entry("a"))]);
        assert!(app.pending_bulk_rename.is_some() && app.pending_properties.is_some());
        lose(&mut app, &gone(), None);
        assert!(app.pending_bulk_rename.is_none());
        assert!(app.pending_properties.is_none());
        assert!(app.error_notice.is_showing());
    }

    #[test]
    fn a_name_that_was_being_typed_is_not_dropped_without_a_word() {
        let mut app = app();
        lose(&mut app, &gone(), Some(("a".into(), "new name".to_owned())));
        assert!(app.error_notice.is_showing());
    }

    /// What each notice is about, sorted by name, and how many items it has.
    fn notices(app: &App) -> Vec<String> {
        let mut notices: Vec<String> = app
            .error_notice
            .notices()
            .map(|notice| format!("{:?} {}", notice.operation(), notice.total()))
            .collect();
        notices.sort();
        notices
    }

    #[test]
    fn every_loss_is_said_and_stays_when_more_come_and_a_key_is_refused() {
        let root = TestDir::new("lost-all");
        std::fs::write(root.join("a"), b"x").unwrap();
        let mut app = app();
        let folder = Location::local(&root);
        app.submit_removal(OpKind::Trash, vec![folder.join("a")]);
        let _ = app.ask_to_delete(vec![folder.join("b")]);
        lose(&mut app, &folder, Some(("c".into(), "new name".to_owned())));
        // The cancelled operation has not ended, so this is turned down.
        app.refuse_busy(Operation::Copy, &[folder.join("d")]);

        assert_eq!(notices(&app), ["Copy 1", "Delete 1", "Rename 1", "Trash 1"]);
    }

    /// Whether the running operation was told to stop.
    async fn stopped(app: &App) -> bool {
        let request = app.active_op.clone().expect("an op");
        let events: Vec<OpEvent> = ops::run(&request).collect().await;
        events
            .iter()
            .any(|event| matches!(event, OpEvent::Cancelled))
    }

    #[tokio::test]
    async fn work_inside_the_folder_stops() {
        let root = TestDir::new("lost-op");
        std::fs::write(root.join("a"), b"x").unwrap();
        let mut app = app();
        let folder = Location::local(&root);
        app.submit_removal(OpKind::Delete, vec![folder.join("a")]);
        lose(&mut app, &folder, None);
        assert!(stopped(&app).await);
        assert!(root.join("a").exists());
    }

    #[tokio::test]
    async fn a_question_of_work_that_stops_is_closed_and_nothing_is_replaced() {
        let root = TestDir::new("lost-conflict");
        let into = root.join("into");
        std::fs::create_dir(&into).unwrap();
        std::fs::write(root.join("a"), b"new").unwrap();
        std::fs::write(into.join("a"), b"old").unwrap();
        let mut app = app();
        let id = app.focused;
        app.clipboard
            .set_copy(vec![Location::local(root.join("a"))]);
        let folder = Location::local(&into);
        let paste = dirview::Event::PasteRequested(folder.clone());
        let _ = app.handle_directory_event(id, paste);
        let request = app.active_op.clone().expect("an op");
        let mut events = ops::run(&request);
        while app.pending_conflict.is_none() {
            let _ = app.handle_op_event(events.next().await.expect("a question"));
        }

        lose(&mut app, &folder, None);
        assert!(app.pending_conflict.is_none());
        let rest: Vec<OpEvent> = events.collect().await;
        assert!(matches!(rest.last(), Some(OpEvent::Cancelled)), "{rest:?}");
        assert_eq!(std::fs::read(into.join("a")).unwrap(), b"old");
    }

    #[tokio::test]
    async fn work_on_the_folder_itself_goes_on() {
        let root = TestDir::new("kept-op");
        std::fs::create_dir(root.join("folder")).unwrap();
        let mut app = app();
        let folder = Location::local(root.join("folder"));
        app.submit_removal(OpKind::Delete, vec![folder.clone()]);
        lose(&mut app, &folder, None);
        assert!(!stopped(&app).await);
    }
}
