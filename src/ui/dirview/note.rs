//! The line under the listing about the open name field: why its name was
//! refused. A list row's date column and a grid tile are both too narrow for
//! that, and a line under the listing covers nothing and moves nothing.

use std::ffi::OsStr;

use iced::widget::{container, scrollable, text};
use iced::{Element, Fill};
use saola_theme::{Surface, Theme, convert, style};

use crate::ui::display_name;

use super::Message;

/// `note` as that line, whole. `height` is what the listing and the line
/// share, and `item` the height of one row or tile: a note that would leave
/// the listing less than that (a very long path in a small window) is
/// scrolled, so that the field stays in sight.
pub(super) fn note_line<'a>(
    t: &'a Theme,
    s: Surface,
    note: &str,
    height: f32,
    item: f32,
) -> Element<'a, Message> {
    // A server words some reasons itself, so the text is made safe to show.
    let words = text(display_name::readable(OsStr::new(note)))
        .size(t.typography.size.secondary)
        .font(convert::ui_font_regular(t))
        .width(Fill)
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph);
    let words = container(words).padding([t.sizes.pill_gap / 2.0, t.sizes.grid_tile_gap]);
    container(scrollable(words).style(style::scrollable::rest(t, s)))
        .max_height((height - item).max(t.sizes.list_row))
        .into()
}
