//! The conflict-resolution dialog: a modal shown whenever `core::fs::ops`
//! hits a destination that already exists. Severity by wording only, per
//! CLAUDE.md's design language — no danger/warning color, no fourth hue;
//! this is an ordinary `container::card` at the dialog radius, the same
//! chrome any other Saola confirmation surface uses.
//!
//! `main.rs::App` owns the actual state (which `Conflict` is pending, the
//! reply `mpsc::Sender`, and the "Apply to all" checkbox) — this module
//! only ever renders it and emits [`Message`]; the reply send itself
//! happens in `App::update`, the one place that also owns the channel.

use std::ffi::OsStr;

use iced::widget::{button, checkbox, column, container, row, scrollable, text};
use iced::{Center, Element, Fill, Length};
use midgard::icon::{self, Icon};
use midgard::theme::PADDINGS;
use midgard::{Chrome, ColorExt, Theme, convert, style};

use crate::core::fs::ops::{Conflict, ConflictChoice};
use crate::core::vfs::Location;
use crate::ui::display_name::readable;
use crate::{tr, tr_static};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    /// One of the three resolution buttons — clicking any of them submits
    /// immediately (there is no separate "OK" step); `apply_to_all`'s
    /// current checkbox state travels with it into
    /// `core::fs::ops::ConflictDecision`.
    ChoiceSelected(ConflictChoice),
    ApplyToAllToggled(bool),
}

/// Renders the modal: title naming the colliding entry, the two full
/// locations for disambiguation, three resolution buttons, and the "Apply
/// to all" checkbox. `apply_to_all` is `App`'s current checkbox state, fed
/// back in at render time (this module holds no state of its own).
pub fn view<'a>(t: &'a Theme, conflict: &'a Conflict, apply_to_all: bool) -> Element<'a, Message> {
    let dest_name = conflict
        .dest
        .path
        .file_name()
        .map(readable)
        .unwrap_or_else(|| place(&conflict.dest));

    let title = text(tr!("conflict-title", name = dest_name.as_str()))
        .size(t.typography.roles.dialog_title.size)
        .font(convert::display_font(t))
        .color(t.ground(Chrome::Window).text.primary.into_iced());

    let body = text(tr!(
        "conflict-body",
        dest = place(&conflict.dest),
        source = place(&conflict.source)
    ))
    .size(t.typography.roles.secondary.size)
    .font(convert::ui_font_regular(t))
    .color(t.ground(Chrome::Window).text.secondary.into_iced());

    let buttons = column![
        choice_button(
            t,
            tr_static!("conflict-keep-both"),
            Icon::Copy,
            ConflictChoice::RenameCopy
        ),
        choice_button(
            t,
            tr_static!("conflict-overwrite"),
            Icon::ClipboardPaste,
            ConflictChoice::Overwrite
        ),
        choice_button(
            t,
            tr_static!("conflict-skip"),
            Icon::X,
            ConflictChoice::Skip
        ),
    ]
    .spacing(t.sizes.pill_gap / 2.0);

    let apply_all = checkbox(apply_to_all)
        .label(tr_static!("conflict-apply-to-all"))
        .on_toggle(Message::ApplyToAllToggled)
        .style(style::toggles::checkbox(t, Chrome::Window))
        .text_size(t.typography.roles.secondary.size)
        .font(convert::ui_font_regular(t));

    let content = column![title, body, buttons, apply_all]
        .spacing(t.sizes.popover_padding / 2.0)
        .width(Length::Fixed(t.sizes.dialog_width));

    // Scrolls when the window is too short for it, so every answer and the
    // checkbox stay reachable.
    let content = scrollable(container(content).padding(t.sizes.popover_padding))
        .style(style::scrollable::rest(t, Chrome::Window))
        .height(Length::Shrink);

    // `style::dialog::surface`: the dialog kit's card, on the window's
    // ground, so it is light or dark as the window is.
    container(content)
        .style(style::dialog::surface(t, Chrome::Window))
        .into()
}

/// A whole location as the question words it.
fn place(location: &Location) -> String {
    readable(OsStr::new(&location.to_string()))
}

fn choice_button<'a>(
    t: &'a Theme,
    label: &'a str,
    glyph: Icon,
    choice: ConflictChoice,
) -> Element<'a, Message> {
    let content = row![
        icon::icon(
            t,
            glyph,
            t.sizes.icon_row,
            t.ground(Chrome::Window).text.primary.into_iced()
        ),
        text(label)
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t)),
    ]
    .spacing(t.sizes.pill_gap)
    .align_y(Center);

    // These three buttons are `Fill`-width so they stack as equal-width
    // rows in the dialog card — which means their glyph+label has to be
    // centred explicitly. An iced `button` places its content at the
    // padding's top-left corner and never aligns it, so without the
    // wrapping `container` (which does align its child) every label would
    // sit hard against the button's left edge.
    button(container(content).center_x(Fill))
        .style(style::button::rest(t, Chrome::Window))
        .padding(PADDINGS.dialog_button)
        .width(Fill)
        .on_press(Message::ChoiceSelected(choice))
        .into()
}
