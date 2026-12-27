//! `App::view`: the window's composition — explorer body or Trash
//! browser, the ops/undo footer strip, any feature layers, and the modal
//! dialogs layered over it (properties, connect, conflict, bulk
//! rename, permanent-delete question, in that stacking order).
//!
//! A feature that draws over the window body adds a `fn <feature>_layer(
//! &self) -> Option<Element<'_, Message>>` in its own `src/app/<feature>.rs`
//! and one `layers.extend(self.<feature>_layer());` line under the marker
//! below. Layers stack above the body and footer, below the modal dialogs.

use iced::{Element, Fill};

use skidbladnir::{core, tr_static, ui};

use super::{App, Message};

/// Every dialog, lowest first, which is the order they are drawn in. The
/// permanent-delete question is above the others: it also gets the keys
/// first (`App::keyboard_target`).
///
/// A new dialog is a new variant, so that the pointer test
/// (`app::pointer_tests`) opens it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Modal {
    Properties,
    Connect,
    Conflict,
    LinkConflict,
    BulkRename,
    ConfirmDelete,
    /// "Empty the trash?", inline above the Trash list.
    EmptyTrash,
}

impl Modal {
    pub(super) fn all() -> impl Iterator<Item = Modal> {
        std::iter::successors(Some(Modal::Properties), |modal| modal.next())
    }

    /// The dialog above this one. Written as a `match` so that a new variant
    /// does not compile until it has a place here.
    fn next(self) -> Option<Modal> {
        match self {
            Modal::Properties => Some(Modal::Connect),
            Modal::Connect => Some(Modal::Conflict),
            Modal::Conflict => Some(Modal::LinkConflict),
            Modal::LinkConflict => Some(Modal::BulkRename),
            Modal::BulkRename => Some(Modal::ConfirmDelete),
            Modal::ConfirmDelete => Some(Modal::EmptyTrash),
            Modal::EmptyTrash => None,
        }
    }
}

impl App {
    pub(crate) fn view(&self) -> Element<'_, Message> {
        let t = &self.theme;

        // Stage 9: the Trash browser swaps in for the ordinary
        // sidebar+directory-view composition wholesale, but still shows
        // the same sidebar beside it (`ui::trashview` isn't part of
        // `ui::explorer`'s portal seam — see that module's doc comment —
        // so this is composed directly here rather than by threading a
        // "what's on the right" enum through `ui::explorer::view`).
        let body: Element<'_, Message> = if self.trash_active {
            let sidebar_view: Element<'_, Message> = self
                .sidebar
                .view(t, self.surface, &core::places::trash_location())
                .map(|m| Message::Explorer(ui::explorer::Message::Sidebar(m)));
            let trash_column: Element<'_, Message> =
                self.trash_view.view(t, self.surface).map(Message::Trash);
            // Same region geometry `ui::explorer::view` applies to the
            // ordinary composition (see its comment on `sizes.island_gap`):
            // the sidebar is an inset chrome island either way, so the
            // trash browser must not shift it by a pixel when it swaps in.
            iced::widget::row![sidebar_view, trash_column]
                .spacing(t.sizes.island_gap)
                .padding(t.sizes.island_gap)
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            match self.focused_view() {
                Some(view) => ui::explorer::view(
                    t,
                    self.surface,
                    &self.sidebar,
                    self.focused,
                    view,
                    &self.mime_db,
                    &self.thumb_cache,
                    &self.apps_db,
                    !self.clipboard.is_empty(),
                    Message::Explorer,
                ),
                // Degrades to a blank window ground rather than panicking —
                // `focused` should always name an open view, but the
                // no-panic rule means "should" isn't good enough.
                None => iced::widget::Space::new().into(),
            }
        };

        // The error notice sits directly under the body, so everything the
        // footer adds below (progress strip, undo toast) stays below it and
        // is never covered: see `ui::dialogs::error_notice`'s ordering rule.
        let body = self.with_error_notice(body);

        // Stage 8: the ops strip, stacked below the explorer body (a
        // persistent bar, not a popover) whenever a copy/move is running.
        // Stage 10: the undo toast takes the exact same footer position
        // whenever *no* op is running but an undo-able one just finished —
        // the two are mutually exclusive (an op finishing is what clears
        // `active_op_progress` and, in the same `handle_op_event` call,
        // sets `undo_toast`), so at most one of these two strips is ever
        // showing at once, never both stacked.
        let with_progress: Element<'_, Message> = match (&self.active_op_progress, &self.undo_toast)
        {
            (Some(progress), _) => iced::widget::column![
                body,
                ui::dialogs::progress::view(t, progress).map(Message::Progress),
            ]
            .width(Fill)
            .height(Fill)
            .into(),
            (None, Some(toast)) => iced::widget::column![
                body,
                ui::dialogs::undo_toast::view(t, toast, std::time::Instant::now())
                    .map(Message::UndoToast),
            ]
            .width(Fill)
            .height(Fill)
            .into(),
            (None, None) => self.with_status_bar(body),
        };

        // Feature layers, one line each. With none (today), the body
        // passes through untouched, so the widget tree is exactly what it
        // was before this seam existed.
        #[allow(unused_mut)] // Mutated only once a feature adds a line.
        let mut layers: Vec<Element<'_, Message>> = Vec::new();
        // --- features (alphabetical) ---
        let with_layers: Element<'_, Message> = if layers.is_empty() {
            with_progress
        } else {
            iced::widget::Stack::with_children(std::iter::once(with_progress).chain(layers))
                .width(Fill)
                .height(Fill)
                .into()
        };

        // The dialogs, lowest first: [`Modal`] is the list of them.
        let with_dialogs =
            Modal::all().fold(with_layers, |below, modal| self.with_modal(modal, below));

        ui::window::view(
            t,
            self.surface,
            tr_static!("window-title"),
            with_dialogs,
            Message::Window,
        )
    }

    /// `below` with the dialog `modal` over it, or `below` while that
    /// dialog is closed.
    fn with_modal<'a>(&'a self, modal: Modal, below: Element<'a, Message>) -> Element<'a, Message> {
        match modal {
            Modal::Properties => self.with_properties(below),
            Modal::Connect => self.with_connect(below),
            Modal::Conflict => self.with_conflict(below),
            Modal::LinkConflict => self.with_link_conflict(below),
            Modal::BulkRename => self.with_bulk_rename(below),
            Modal::ConfirmDelete => self.with_confirm_delete(below),
            // Asked inline by the Trash view, which draws it itself.
            Modal::EmptyTrash => below,
        }
    }

    /// The properties dialog (Stage 13) is a modal too, but — unlike the
    /// conflict dialog — has a sane dismiss default (there's no decision
    /// to force), so a press on its scrim closes it.
    fn with_properties<'a>(&'a self, below: Element<'a, Message>) -> Element<'a, Message> {
        let t = &self.theme;
        match &self.pending_properties {
            Some(pending) => {
                let scrim = ui::shield::scrim(
                    t,
                    Some(Message::Properties(
                        ui::dialogs::properties::Message::CloseRequested,
                    )),
                );
                let dialog = iced::widget::container(
                    ui::dialogs::properties::view(t, &self.mime_db, &pending.properties)
                        .map(Message::Properties),
                )
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center);
                iced::widget::stack![below, scrim, dialog].into()
            }
            None => below,
        }
    }

    /// The connect dialog (Stage 14) is a modal with the same "sane
    /// dismiss default" posture as properties: its scrim closes it
    /// (`Self::close_connect_dialog`'s cancel-and-clear) — there's always a reasonable "never mind" for a
    /// connect attempt, unlike the conflict dialog's forced decision.
    fn with_connect<'a>(&'a self, below: Element<'a, Message>) -> Element<'a, Message> {
        let t = &self.theme;
        match &self.pending_connect {
            Some(pending) => {
                let scrim = ui::shield::scrim(
                    t,
                    Some(Message::Connect(
                        ui::dialogs::connect::Message::CancelRequested,
                    )),
                );
                let dialog = iced::widget::container(
                    ui::dialogs::connect::view(t, &pending.connect).map(Message::Connect),
                )
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center);
                iced::widget::stack![below, scrim, dialog].into()
            }
            None => below,
        }
    }

    /// The question about a folder that meets a link. A press on its scrim
    /// does nothing, like the conflict dialog's.
    fn with_link_conflict<'a>(&'a self, below: Element<'a, Message>) -> Element<'a, Message> {
        let t = &self.theme;
        match &self.pending_link_conflict {
            Some(pending) => {
                let scrim = ui::shield::scrim(t, None);
                let dialog = iced::widget::container(
                    ui::dialogs::link_conflict::view(t, &pending.conflict, pending.apply_to_all)
                        .map(Message::LinkConflict),
                )
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center);
                iced::widget::stack![below, scrim, dialog].into()
            }
            None => below,
        }
    }

    /// The conflict dialog is a true modal: a press on its scrim does
    /// nothing, rather than closing it, since there is no sane default
    /// resolution to fall back to.
    fn with_conflict<'a>(&'a self, below: Element<'a, Message>) -> Element<'a, Message> {
        let t = &self.theme;
        match &self.pending_conflict {
            Some(pending) => {
                let scrim = ui::shield::scrim(t, None);
                let dialog = iced::widget::container(
                    ui::dialogs::conflict::view(t, &pending.conflict, pending.apply_to_all)
                        .map(Message::Conflict),
                )
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center);
                iced::widget::stack![below, scrim, dialog].into()
            }
            None => below,
        }
    }
}
