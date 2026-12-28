//! The question asked when a folder is pasted where a link has its name:
//! Merge, Overwrite or Cancel. What each does is in `core::fs::ops::links`.
//!
//! `App` holds the question and the place its answer goes to; this module
//! only draws it. It has to be answered with one of its buttons: no key and
//! no press beside it does that, as for the ordinary conflict question.

use std::ffi::OsStr;
use std::path::Path;

use iced::widget::text::Wrapping;
use iced::widget::{Space, button, checkbox, column, container, row, text};
use iced::{Center, Element, Fill, Length};
use midgard::theme::PADDINGS;
use midgard::{Chrome, ColorExt, Theme, convert, overflow, style};

use crate::core::fs::ops::{LinkChoice, LinkConflict, MergeOffer};
use crate::ui::display_name;
use crate::ui::pinned_footer::PinnedFooter;
use crate::{tr, tr_static};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    /// One of the buttons, which answers at once.
    ChoiceSelected(LinkChoice),
    ApplyToAllToggled(bool),
}

/// Roughly how much of a line of the dialog a path in the text may take, so
/// that all of the question can be read in a small window.
const PATH_LINES: f32 = 0.8;

pub fn view<'a>(
    t: &'a Theme,
    conflict: &'a LinkConflict,
    apply_to_all: bool,
) -> Element<'a, Message> {
    let title_units =
        overflow::unit_budget(t.sizes.dialog_width, t.typography.roles.dialog_title.size);
    let title = text(title(conflict, title_units))
        .size(t.typography.roles.dialog_title.size)
        .font(convert::display_font(t))
        .color(t.ground(Chrome::Window).text.primary.into_iced())
        .wrapping(Wrapping::WordOrGlyph)
        .width(Fill);

    let path_units = overflow::unit_budget(
        t.sizes.dialog_width * PATH_LINES,
        t.typography.roles.secondary.size,
    );
    let body = column(sentences(conflict, path_units).into_iter().map(|sentence| {
        text(sentence)
            .size(t.typography.roles.secondary.size)
            .font(convert::ui_font_regular(t))
            .color(t.ground(Chrome::Window).text.secondary.into_iced())
            .wrapping(Wrapping::WordOrGlyph)
            .width(Fill)
            .into()
    }))
    .spacing(t.sizes.popover_padding / 4.0);

    let apply_all = checkbox(apply_to_all)
        .label(tr_static!("link-conflict-apply-to-all"))
        .on_toggle(Message::ApplyToAllToggled)
        .style(style::toggles::checkbox(t, Chrome::Window))
        .text_size(t.typography.roles.secondary.size)
        .font(convert::ui_font_regular(t));

    let mut buttons = row![
        choice(t, tr!("action-cancel"), LinkChoice::Cancel),
        Space::new().width(Fill),
        choice(t, tr!("conflict-overwrite"), LinkChoice::Overwrite),
    ];
    if conflict.merge == MergeOffer::Possible {
        buttons = buttons.push(choice(t, tr!("link-conflict-merge"), LinkChoice::Merge));
    }
    let answers = column![
        apply_all,
        buttons
            .spacing(t.sizes.pill_gap)
            .align_y(Center)
            .width(Fill)
    ]
    .spacing(t.sizes.popover_padding / 2.0);

    // In a window too small for all of it, the title gives way first and the
    // answers never do (see `confirm_delete`).
    let spacing = t.sizes.popover_padding / 2.0;
    let words = PinnedFooter::new(
        container(title).clip(true),
        container(body).clip(true),
        spacing,
    );
    let content = PinnedFooter::new(words, answers, spacing);
    container(container(content).width(Length::Fixed(t.sizes.dialog_width)))
        .style(style::dialog::surface(t, Chrome::Window))
        .padding(t.sizes.popover_padding)
        .into()
}

fn title(conflict: &LinkConflict, units: usize) -> String {
    let name = conflict.dest.path.file_name().unwrap_or_default();
    let name = display_name::elide_middle(&display_name::readable(name), units);
    tr!("link-conflict-title", name = name)
}

/// Where the link leads, and what the answers do.
fn sentences(conflict: &LinkConflict, units: usize) -> Vec<String> {
    let shown = |path: &OsStr| display_name::elide_middle(&display_name::readable(path), units);
    let folder = conflict.dest.path.parent().unwrap_or(Path::new("/"));
    let folder = shown(folder.as_os_str());
    let mut sentences = vec![match &conflict.leads_to {
        Some(target) => tr!(
            "link-conflict-body",
            folder = folder,
            target = shown(target.as_os_str())
        ),
        None => tr!("link-conflict-body-unknown", folder = folder),
    }];
    match conflict.merge {
        MergeOffer::Possible => sentences.push(tr!("link-conflict-about-merge")),
        MergeOffer::Refused => sentences.push(tr!("link-conflict-no-merge")),
        MergeOffer::NoFolder => {}
    }
    sentences.push(tr!("link-conflict-about-overwrite"));
    sentences
}

fn choice<'a>(t: &'a Theme, label: String, choice: LinkChoice) -> Element<'a, Message> {
    button(
        text(label)
            .size(t.typography.roles.body.size)
            .font(convert::ui_font(t)),
    )
    .style(style::button::rest(t, Chrome::Window))
    .padding(PADDINGS.dialog_button)
    .on_press(Message::ChoiceSelected(choice))
    .into()
}
