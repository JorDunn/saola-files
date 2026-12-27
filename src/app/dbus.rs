//! D-Bus activation (Stage 15): handling decoded
//! `org.freedesktop.FileManager1`/`io.nodetwo.Midgard.Files1` calls — raise,
//! browse, reveal-and-select, and properties.

use std::ffi::OsString;

use iced::{Task, window};

use core::fs::entry::FileEntry;
use core::vfs::Location;
use skidbladnir::{core, integration, modules, tr, ui};

use super::properties::resolve_dbus_properties;
use super::{App, Message, directory_task};

impl App {
    /// `Message::Dbus`'s handling (Stage 15): every `integration::dbus::
    /// Event` implies "bring the window to front" (see that module's own
    /// doc comment), so every arm batches `raise_window_task` alongside
    /// whatever else it does.
    pub(super) fn handle_dbus_event(&mut self, event: integration::dbus::Event) -> Task<Message> {
        use integration::dbus::Event;
        let raise = raise_window_task();
        match event {
            Event::Raise => raise,
            Event::Browse(location) => {
                self.supersede_listing(&location);
                Task::batch([raise, self.navigate_active(location)])
            }
            Event::Reveal(location) => {
                self.supersede_listing(&location);
                let (reveal, listing) = self.reveal_active(location).abortable();
                self.dbus_listing = listing;
                Task::batch([raise, reveal])
            }
            Event::Properties(locations) => Task::batch([
                raise,
                Task::perform(
                    resolve_dbus_properties(locations),
                    Message::DbusPropertiesResolved,
                ),
            ]),
        }
    }

    /// Several calls can arrive close together, above all when D-Bus started
    /// the app and hands over everything it kept waiting. The last one wins,
    /// so the listing an earlier one still waits for is stopped. Not for a
    /// server address: that opens the connect dialog, and the view behind it
    /// keeps what it is loading.
    fn supersede_listing(&mut self, location: &Location) {
        if location.is_local() {
            self.dbus_listing.abort();
        }
    }

    /// `Event::Reveal`'s handling: lists `location`'s parent and selects
    /// `location` itself once the listing lands, replaying the exact
    /// `dirview::Message::TargetResolved` pathway `DirectoryView::
    /// open_select` already sends through at startup (see that
    /// constructor's own doc comment) — just built from an *already-
    /// running* view's location instead of a fresh one, so this reuses
    /// `DirectoryView::update`'s existing handling rather than adding a
    /// second way to apply a pending selection.
    ///
    /// Degrades to an ordinary browse (`Self::navigate_active`) — no
    /// selection highlight, just landing in the right place — when there's
    /// nothing to select (`location` names a bare root, with no filename
    /// component) or when `location`'s parent is a remote scheme this
    /// session hasn't connected to yet (routes into the same auto-connect
    /// dialog `navigate_active` already opens for that case; there's no
    /// listing to select against until a connection exists).
    fn reveal_active(&mut self, location: Location) -> Task<Message> {
        let (Some(parent), Some(name)) = (
            location.parent(),
            location.path.file_name().map(|n| n.to_os_string()),
        ) else {
            return self.navigate_active(location);
        };
        if !parent.is_local() && self.remote.pooled(&parent).is_none() {
            return self.navigate_active(parent);
        }
        if let Some(view) = ui::explorer::find_mut(&mut self.views, self.focused) {
            view.expect_target();
        }
        directory_task(
            self.focused,
            Task::perform(
                list_for_reveal(parent, name),
                |(location, select, result)| {
                    ui::dirview::Message::TargetResolved(location, select, result)
                },
            ),
        )
    }
}

/// Brings the app's one window to front — every `integration::dbus::
/// Event` implies "look at me" (Stage 15: D-Bus activation). `window::
/// latest()` is the iced 0.14 idiom for "the window this single-window
/// app happens to have" (CLAUDE.md's "Single-window Tasks" gotcha);
/// `and_then` only chains into `window::gain_focus` if a window actually
/// exists, degrading to doing nothing rather than assuming one always
/// does.
fn raise_window_task() -> Task<Message> {
    window::latest().and_then(window::gain_focus)
}

/// `Self::reveal_active`'s async half (Stage 15): lists `parent` and
/// pairs the result with `name` in exactly the `(Location, Option<
/// OsString>, Result<Vec<FileEntry>, VfsError>)` shape `dirview::Message::
/// TargetResolved` already expects — see that variant's own doc comment.
/// A `parent` with no backend (an unresolvable scheme, or a remote
/// authority that raced ahead and dropped its pooled connection between
/// `reveal_active`'s own check and this call actually running) surfaces as
/// an ordinary worded `VfsError` the directory view already knows how to
/// render as its empty state, not a panic or a silently dropped call.
async fn list_for_reveal(
    parent: Location,
    name: OsString,
) -> (
    Location,
    Option<OsString>,
    Result<Vec<FileEntry>, core::vfs::VfsError>,
) {
    let listing = match modules::resolve(&parent) {
        Some(backend) => backend.list(&parent).await,
        None => Err(core::vfs::VfsError::Unavailable {
            message: tr!("error-no-backend", scheme = parent.scheme.as_str()),
        }),
    };
    (parent, Some(name), listing)
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use iced_test::runtime::{Action, task};
    use integration::dbus::Event;

    use super::*;

    /// The directory messages `task` ends up sending.
    async fn listings(task: Task<Message>) -> usize {
        let Some(stream) = task::into_stream(task) else {
            return 0;
        };
        stream
            .filter(|action| {
                let listing = matches!(action, Action::Output(Message::Explorer(_)));
                std::future::ready(listing)
            })
            .count()
            .await
    }

    #[tokio::test]
    async fn a_newer_request_stops_the_listing_an_older_one_waits_for() {
        let dir = std::env::temp_dir().join(format!("skid-dbus-listing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let file = Location::local(dir.join("a.txt"));
        std::fs::write(&file.path, "a").expect("a scratch file");
        let folder = Location::local(dir.clone());
        let args = skidbladnir::cli::Cli {
            target: Some(dir.as_os_str().to_owned()),
            ..Default::default()
        };

        let (mut app, start) = App::new(Default::default(), args, Default::default());
        let reveal = app.handle_dbus_event(Event::Reveal(file.clone()));
        let browse = app.handle_dbus_event(Event::Browse(folder));
        assert_eq!(listings(start).await, 0, "the start's own listing");
        assert_eq!(listings(reveal).await, 0, "the older request's");
        assert_eq!(listings(browse).await, 1, "the newest request's");

        let last = app.handle_dbus_event(Event::Reveal(file));
        assert_eq!(listings(last).await, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
