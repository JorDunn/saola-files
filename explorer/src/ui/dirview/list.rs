//! The virtualized row list: iced 0.14 has no virtualized list widget, so
//! this renders only the `visible[first..last]` slice actually on screen,
//! between two `Space` spacers sized `rows_outside × sizes.list_row`.
//! Every row is the fixed `sizes.list_row` height, which is what makes the
//! spacer math exact. Never build one `Element` per entry — a 100k-entry
//! directory must still only ever construct a screenful.
//!
//! Column headers (name/size/date) set sort on click; size/date use the
//! mono face (`midgard::convert::mono_font`), which is tabular by
//! construction — the style guide's "tabular numerals on size and date
//! columns" rule.
//!
//! In a narrow list the name comes first: the date column gives way, then the
//! size column (see [`columns`]).

use iced::widget::{
    Space, button, column, container, mouse_area, row, scrollable, sensor, text, text_input,
};
use iced::{Element, Fill, Length, Padding};
use midgard::icon::{self, Icon};
use midgard::style::pane_grid::PaneTheme;
use midgard::theme::Sizes;
use midgard::{Chrome, ColorExt, Theme, convert, style};

use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::fs::format::{format_system_time, human_size};
use crate::core::mime::MimeDb;
use crate::core::thumbs::ThumbCache;
use crate::options::SortKey;
use crate::ui::display_name;
use crate::ui::fitted_line::{FittedLine, natural_width};
use crate::{tr, tr_static};

use super::note::NoteBeside;
use super::rename::{RENAME_INPUT_ID, holding_presses};
use super::rows::drawn_rows;
use super::{DirectoryView, Message, row_icon, thumbnail_for};
use crate::ui::held_field::{HeldField, ListingPresses};

/// Extra rows rendered above/below the on-screen slice so a fast scroll
/// flick doesn't show a blank frame before the next `Scrolled` message
/// updates the range.
const OVERSCAN_ROWS: usize = 4;

/// How many rows count as drawn before the listing has reported its height
/// (only the thumbnail requests can ask that early).
const INITIAL_ROWS: usize = 64;

/// Column widths. Layout-specific to this file manager's row shape, not a
/// midgard design-system size — same distinction `window.rs` draws
/// for `RESIZE_EDGE`/`RESIZE_CORNER`. The name column has no fixed width;
/// it's the `Fill` column.
const SIZE_COLUMN: f32 = 84.0;
const DATE_COLUMN: f32 = 168.0;

/// The clear space between the right-aligned Size values and the
/// left-aligned Date values that follow them. It is carved out of the
/// *inside* of the fixed `SIZE_COLUMN` (a right inset on the cell), so the
/// column widths, and with them `name_unit_budget`, stay exactly as they
/// were. Header cells and row cells both take it from here, which is what
/// keeps their text edges on the same x positions.
fn size_cell_inset(pill_gap: f32) -> f32 {
    pill_gap
}

/// What the Size and Date columns get of a list. The name column takes what
/// they leave.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Columns {
    size: f32,
    date: f32,
    /// Whether the column has room for its words. One that has not is left
    /// empty.
    show_size: bool,
    show_date: bool,
}

/// The narrowest width each column shows in: its header, with the sort
/// arrow, or its widest value, as the fonts in use draw them.
fn needs(t: &Theme) -> (f32, f32) {
    let header = |label: &str| {
        let font = convert::mono_font_medium(t);
        natural_width(label, t.typography.roles.label.size, font)
            + t.sizes.gap_tight
            + t.sizes.icon_row
    };
    let value = |text: &str| {
        natural_width(
            text,
            t.typography.roles.secondary.size,
            convert::mono_font(t),
        )
    };
    let widest_size = tr!("size-kilobytes", size = "1023.9");
    let size = header(tr_static!("dirview-column-size")).max(value(&widest_size))
        + size_cell_inset(t.sizes.pill_gap);
    let date = header(tr_static!("dirview-column-modified")).max(value("0000-00-00 00:00"));
    // A long translation must not hide its column for good.
    (size.min(SIZE_COLUMN), date.min(DATE_COLUMN))
}

/// The name column keeps `sizes.window_sidebar` for itself. Only what a
/// wider list has beyond that goes to the columns, first to Size and then to
/// Date, so the date gives way first. Each column's width grows pixel by
/// pixel with the list and its words appear once they fit: nothing moves to
/// and fro, and the name never gets narrower as the list gets wider.
fn columns(list_width: f32, sizes: &Sizes, needs: (f32, f32)) -> Columns {
    let row = 2.0 * sizes.pill_gap + sizes.icon_row + sizes.pill_gap;
    let spare = (list_width - row - sizes.window_sidebar).max(0.0);
    let size = spare.min(SIZE_COLUMN);
    let date = (spare - size).min(DATE_COLUMN);
    Columns {
        size,
        date,
        show_size: size >= needs.0,
        show_date: date >= needs.1,
    }
}

/// How many *width units* of filename fit in the name column at a given
/// list width — the list's analogue of the grid's fixed-tile budget, except
/// that here the column is `Fill`, so the number has to come from a real
/// measurement rather than a token.
///
/// Every subtraction below is one thing the row actually spends its width
/// on, read straight off `entry_row`'s layout:
///
/// - `2.0 * pill_gap` — the row's own `padding([0, pill_gap])`, one gap on
///   each side.
/// - `columns` — what the Size and Date columns take (see [`columns`]), before
///   the `Fill` name column sees any.
/// - `icon_row` — the glyph (or thumbnail) box at the head of the name cell.
/// - one more `pill_gap` — the name row's `.spacing(pill_gap)` between that
///   icon and the label itself.
///
/// Nothing is subtracted for the scrollbar, deliberately: iced's default
/// `Scrollable` reserves no layout width for its bar (this file never sets
/// `.spacing()` on the scrollable, which is what would turn the overlay into
/// a reserved gutter), so the bar floats over the end of the row: over the
/// tail of the date column, or, with the columns hidden, over the last pixels
/// of the name column. Subtracting a guessed scrollbar width here would be a
/// magic number paying for space that was never taken.
///
/// Squeezing the window narrower than the rest of the row makes
/// `available` negative. That is fine and upstream-documented: `unit_budget`
/// saturates a negative through `as usize` to 0 and then clamps to its floor
/// of 4, so the worst case is every name eliding down to three narrow
/// characters plus the `…` — never a panic, never a budget of 0 that would
/// render every label as a lone ellipsis.
///
/// Pure function of five `f32`s, which is what makes it testable below
/// without a `Theme` or a renderer — the same posture `grid.rs` takes.
fn name_unit_budget(
    list_width: f32,
    columns: f32,
    font: f32,
    pill_gap: f32,
    icon_row: f32,
) -> usize {
    let available = list_width - 2.0 * pill_gap - columns - icon_row - pill_gap;
    midgard::overflow::unit_budget(available, font)
}

pub(super) fn view<'a>(
    state: &'a DirectoryView,
    t: &'a Theme,
    mime_db: &'a MimeDb,
    thumb_cache: &'a ThumbCache,
    around: Padding,
) -> Element<'a, Message> {
    if let Some(err) = &state.error {
        // `err.to_string()` is owned, so `empty_state` gets a `String` it
        // can consume into a `text` widget directly — a `&str` borrowing
        // this temporary can't outlive this function, but the returned
        // `Element<'a, _>` must.
        return empty_state_owned(t, display_name::readable_words(&err.to_string()));
    }
    let drawn = state.drawn();
    if drawn.entries.is_empty() {
        let message = if state.loading {
            tr_static!("status-loading")
        } else if state.left_out {
            tr_static!("dirview-left-out")
        } else {
            tr_static!("dirview-empty")
        };
        return empty_state(t, message);
    }

    // `responsive` is how a widget learns its own width in iced 0.14: the
    // closure runs *inside* `Widget::layout`, after limits are known, and is
    // handed the `Size` this container actually got. That is the only place
    // in a `view()` where a real pixel width exists, and it is why the name
    // budget can be a measurement instead of a guess.
    //
    // Two things this closure must honour. It is `Fn`, not `FnOnce` — iced
    // re-runs it on every relayout — so everything it captures is captured
    // by value, which is free here: `&DirectoryView`, `&Theme`, `&MimeDb`
    // and `&ThumbCache` are all shared references, and shared references are
    // `Copy`. And it must
    // return the *same tree shape* every run
    // (`column![header, scrollable]`, always): `Responsive::diff` defers to
    // the ordinary `diff_children`, so a stable shape means the scrollable's
    // widget state — including the scroll offset — is matched up and carried
    // across a resize instead of being torn down and reset to the top.
    let needs = needs(t);
    iced::widget::responsive(move |size| {
        let columns = columns(size.width, &t.sizes, needs);
        let units = name_unit_budget(
            size.width,
            columns.size + columns.date,
            t.typography.roles.body.size,
            t.sizes.pill_gap,
            t.sizes.icon_row,
        );

        let row_height = t.sizes.list_row;
        let total = drawn.visible.len();
        let offset = state
            .scroll
            .map_or(0.0, |viewport| viewport.absolute_offset().y);
        // The column header is `list_row` tall and does not scroll.
        let height = (size.height - row_height).max(0.0);
        let (first, last) = drawn_items(total, offset, Some(height), &t.sizes);

        let before = Space::new().height(row_height * first as f32);
        let after = Space::new().height(row_height * total.saturating_sub(last) as f32);

        let rows = drawn
            .visible
            .get(first..last)
            .unwrap_or(&[])
            .iter()
            .enumerate()
            .filter_map(|(offset, &entry_index)| {
                drawn.entries.get(entry_index).map(|entry| {
                    let n = first + offset;
                    entry_row(
                        state,
                        t,
                        mime_db,
                        thumb_cache,
                        n,
                        entry,
                        units,
                        columns,
                        around,
                    )
                })
            });

        let body_column = column(
            std::iter::once(before.into())
                .chain(rows)
                .chain(std::iter::once(after.into())),
        )
        .width(Fill);

        let left = state.rename_state().map(|_| Message::RenameLeft(true));
        let body = scrollable(ListingPresses::new(body_column, RENAME_INPUT_ID, left))
            .id(state.scroll_id.clone())
            .on_scroll(Message::Scrolled)
            .style(style::scrollable::rest(t, Chrome::Window))
            .width(Fill)
            .height(Fill);

        let body = sensor(body)
            .on_show(Message::ListingShown)
            .on_resize(Message::ListingResized);

        column![header_row(state, t, columns), body]
            .width(Fill)
            .height(Fill)
            .into()
    })
    .into()
}

/// Which slice of `visible` is drawn, given the scroll offset and the
/// height of the scrolling area (not counting the column header).
pub(super) fn drawn_items(
    total: usize,
    offset: f32,
    height: Option<f32>,
    sizes: &Sizes,
) -> (usize, usize) {
    drawn_rows(
        total,
        offset,
        height,
        sizes.list_row,
        OVERSCAN_ROWS,
        INITIAL_ROWS,
    )
}

fn header_row<'a>(
    state: &'a DirectoryView,
    t: &'a Theme,
    columns: Columns,
) -> Element<'a, Message> {
    use iced::alignment::Horizontal;

    // Each header is aligned the way its own column's values are (see
    // `entry_row`): Name and Date read left-to-right, Size is right-aligned
    // so the digits line up under each other.
    let name = header_cell(
        t,
        tr_static!("dirview-column-name"),
        SortKey::Name,
        state,
        Fill,
        Horizontal::Left,
    );
    let size: Element<'a, Message> = if columns.show_size {
        header_cell(
            t,
            tr_static!("dirview-column-size"),
            SortKey::Size,
            state,
            Length::Fixed(columns.size),
            Horizontal::Right,
        )
    } else {
        Space::new().width(columns.size).into()
    };
    let date: Element<'a, Message> = if columns.show_date {
        header_cell(
            t,
            tr_static!("dirview-column-modified"),
            SortKey::Modified,
            state,
            Length::Fixed(columns.date),
            Horizontal::Left,
        )
    } else {
        Space::new().width(columns.date).into()
    };

    // `align_y` on the container, *not* only on the row: a `container`
    // hands its child loose limits and then aligns the resulting node, so
    // this is the one place in this row that can actually centre the
    // header cells inside the `list_row`-tall band. Without it they sit
    // flush against the band's top edge.
    container(row![name, size, date].align_y(iced::Center))
        .width(Fill)
        .height(t.sizes.list_row)
        .padding([0.0, t.sizes.pill_gap])
        .align_y(iced::Center)
        .into()
}

fn header_cell<'a>(
    t: &'a Theme,
    label: &'a str,
    key: SortKey,
    state: &DirectoryView,
    width: Length,
    align: iced::alignment::Horizontal,
) -> Element<'a, Message> {
    let name = text(label)
        .size(t.typography.roles.label.size)
        .font(convert::mono_font_medium(t));

    // `arrow-down-a-z`/`arrow-up-a-z` (style guide's sort-direction pair)
    // stand in for direction on every sortable column, not just Name —
    // the shape (ascending vs descending), not the literal "A-Z" reading,
    // is what a Size/Date column borrows from them.
    let content: Element<'a, Message> = if state.sort == key {
        let glyph = if state.sort_descending {
            Icon::ArrowDownAZ
        } else {
            Icon::ArrowUpAZ
        };
        row![
            name,
            icon::icon(
                t,
                glyph,
                t.sizes.icon_row,
                t.ground(Chrome::Window).text.secondary.into_iced()
            ),
        ]
        .spacing(t.sizes.gap_tight)
        .align_y(iced::Center)
        .into()
    } else {
        name.into()
    };

    // A `button` never aligns its own content — it places it at the
    // padding's top-left corner (see `entry_row`'s note) — so a header
    // cell with an explicit column width would always render its label
    // hard against the column's left edge. The `container` fills the
    // button's inner width and does the aligning instead.
    //
    // Horizontal padding is explicit (a right inset on the right-aligned Size column only) rather than
    // iced's default 10 px each side: a row's cells have no such padding,
    // and the header has to put its text where the row puts its values.
    button(container(content).width(Fill).align_x(align))
        .padding(iced::Padding {
            top: t.sizes.gap_tight,
            right: if align == iced::alignment::Horizontal::Right {
                size_cell_inset(t.sizes.pill_gap)
            } else {
                0.0
            },
            bottom: t.sizes.gap_tight,
            left: 0.0,
        })
        .style(style::button::bare(t, Chrome::Window))
        .on_press(Message::HeaderClicked(key))
        .width(width)
        .into()
}

// One past clippy's default threshold of 7 parameters. `t` is "how to
// draw", the two
// caches are "what to draw from", and the last three are this row's own
// coordinates — no two of them are the same kind of thing, so a bundling
// struct would be indirection for its own sake (CLAUDE.md: "prefer
// explicit code over clever abstraction"), the same call the sibling
// `ui::explorer::view` already makes for its own parameter list.
#[allow(clippy::too_many_arguments)]
fn entry_row<'a>(
    state: &'a DirectoryView,
    t: &'a Theme,
    mime_db: &'a MimeDb,
    thumb_cache: &'a ThumbCache,
    visible_index: usize,
    entry: &'a FileEntry,
    units: usize,
    columns: Columns,
    around: Padding,
) -> Element<'a, Message> {
    // Stage 8: a row mid-inline-rename swaps its label for a `text_input`
    // and stops being a clickable button entirely (there is nothing sane
    // for a click on a field mid-edit to do) — checked by name, matching
    // `RenameState::original`'s own doc comment on why the target is fixed
    // by name rather than by (possibly now-stale) row position.
    if let Some(rename) = state.rename_state()
        && rename.original == entry.name
    {
        return renaming_row(t, state, mime_db, entry, rename, columns, around);
    }

    let selected = state.selection.is_selected(&entry.name);
    let has_cursor = state.selection.cursor() == Some(visible_index);

    // Glyph shape carries type, never hue (style guide §1) — the icon's
    // tint only ever follows selected/not-selected (the same two-value
    // split `row_style` below draws the row background/text from); unlike
    // the row's own button chrome it can't also brighten on hover, since
    // an `svg::Style` closure is fixed at build time, not re-evaluated
    // per `button::Status`. On a selected row it takes the color the
    // row's own style gives its text.
    let pane = PaneTheme::new(t, Chrome::Window, true);
    let icon_color = if selected {
        pane.selected_text()
    } else {
        t.ground(Chrome::Window).text.primary
    };
    // Stage 11: a cached thumbnail (regular files only — see
    // `DirectoryView::thumbnail_candidates`, the only producer of what
    // fills `thumb_cache`) replaces the glyph for this one row; everything
    // else (directories, symlinks, unsupported mimetypes, a cache miss
    // still in flight) falls back to the glyph exactly as before this
    // stage. Scaled to the same `sizes.icon_row` box the glyph already
    // draws in — no separate thumbnail-specific size token needed here.
    let icon: Element<'a, Message> = match thumbnail_for(state.drawn().location, thumb_cache, entry)
    {
        Some(handle) => iced::widget::image(handle.handle())
            .width(t.sizes.icon_row)
            .height(t.sizes.icon_row)
            .into(),
        None => icon::icon(
            t,
            row_icon(state.drawn().location, entry, mime_db),
            t.sizes.icon_row,
            icon_color.into_iced(),
        )
        .into(),
    };

    // Two belts for one job, because each covers what the other can't (the
    // same pairing `grid.rs::tile` draws, for the same reasons).
    //
    // `truncate` is the style guide's honest answer to a name that doesn't
    // fit (§7: cut at a width limit, exactly one `…` — one glyph, never
    // three dots — and no motion), spending the budget in UAX #11 width
    // units so a CJK or emoji name lands at about the same pixel width as a
    // Latin one instead of running twice as long. What a unit-counted
    // budget still can't see is the spread *within* narrow characters
    // (`mmmm` vs `llll`), so a wide-for-its-count name can paint a little
    // past where the budget said it would.
    //
    // `Wrapping::None` is the hard guarantee for exactly that residue, and
    // here it is the belt that actually matters: a name long enough to wrap
    // made the row taller than `sizes.list_row`, and every spacer offset in
    // `view()` above is computed from that height being fixed — so a
    // wrapped row didn't just look wrong, it walked the whole virtualized
    // list out of sync with its own scroll position. That was a real layout
    // bug, not a cosmetic one. A few pixels of horizontal lean into the
    // size column's left margin is the cost, and it is the cheap one.
    //
    // Only the *rendering* is marked and shortened: `entry.name` is untouched, so
    // selection, the rename target match, and the sort all still key off
    // the real `OsString`. Nothing downstream ever sees the elided string.
    // `FittedLine` measures what the count only estimates, so a name of wide
    // letters ends in its `…` too and not under the next column.
    let name = FittedLine::new(
        midgard::overflow::truncate(&display_name::readable(&entry.name), units),
        t.typography.roles.body.size,
        convert::ui_font(t),
    );

    let name_row = row![icon, name]
        .spacing(t.sizes.pill_gap)
        .align_y(iced::Center);

    // `.height(Fill)` is what actually centres this row's cells inside the
    // `list_row`-tall button below. An iced `button` lays its content out
    // at the padding's top-left corner and never aligns it
    // (`layout::padded` -> `layout::positioned`), so a `Shrink`-height row
    // ends up pinned to the top of the 38px row with `align_y(Center)`
    // only centring the cells against each other. Filling the height gives
    // `align_y` the button's full height to centre within.
    let content = row![
        container(name_row).width(Fill),
        size_cell(t, entry, columns),
        date_cell(t, entry, columns),
    ]
    .height(Fill)
    .align_y(iced::Center)
    .padding([0.0, t.sizes.pill_gap]);

    // No `mouse_area(...).on_double_click(...)` wrapper: this button's
    // `on_press` captures every left press over the row (it must — the
    // themed hover/press styling and press-swallowing both depend on it),
    // and iced's `MouseArea` forwards events to its child first, so an
    // outer double-click handler would never see a single press. Doubles
    // are paired app-side instead — see `Message::RowClicked`'s docs.
    // The right button is not the button widget's: the wrapper reports it
    // (position first, from `RightClick` further out) — see `context.rs`.
    mouse_area(
        button(content)
            .style(pane.list_row(selected, has_cursor))
            .width(Fill)
            .height(t.sizes.list_row)
            .padding(0)
            .on_press(state.row_press(Message::RowClicked(visible_index))),
    )
    .on_right_press(
        state.row_press(Message::Context(super::context::Message::RowPressed(
            visible_index,
        ))),
    )
    .into()
}

/// The inline-rename presentation of one row: the ordinary glyph, plus a
/// `text_input` in place of the name label. Size/date columns stay put so
/// the row's width/height don't jump while editing. Why a name was refused
/// is said on a card beside the row (`note.rs`).
fn renaming_row<'a>(
    t: &'a Theme,
    state: &'a DirectoryView,
    mime_db: &'a MimeDb,
    entry: &'a FileEntry,
    rename: &'a super::rename::RenameState,
    columns: Columns,
    around: Padding,
) -> Element<'a, Message> {
    let icon = icon::icon(
        t,
        row_icon(state.location(), entry, mime_db),
        t.sizes.icon_row,
        t.ground(Chrome::Window).text.primary.into_iced(),
    );

    let field = text_input(tr_static!("dirview-rename-placeholder"), &rename.buffer)
        .id(RENAME_INPUT_ID)
        // Neither while the rename runs: the field is not editable then,
        // and its keys go on to the list (`keys.rs`).
        .on_input_maybe(rename.sent.is_none().then_some(Message::RenameChanged))
        .on_submit_maybe(rename.sent.is_none().then_some(Message::RenameSubmitted))
        .style(style::text_input::rest(t, Chrome::Window))
        .font(convert::ui_font(t))
        .size(t.typography.roles.body.size)
        .width(Fill);

    let field = HeldField::new(field, &rename.buffer, state.field_keeps_focus())
        .on_press(rename.left.then_some(Message::RenameLeft(false)));
    let field = holding_presses(field, rename.sent.is_some());

    let name_row = row![icon, field]
        .spacing(t.sizes.pill_gap)
        .align_y(iced::Center);

    let content = row![
        container(name_row).width(Fill),
        size_cell(t, entry, columns),
        date_cell(t, entry, columns),
    ]
    .align_y(iced::Center)
    .padding([0.0, t.sizes.pill_gap]);

    // `align_y` so a row mid-rename sits on the same centre line as the
    // ordinary rows around it (a `container` — unlike a `button` — does
    // align its child, so this is all that's needed here).
    let row = container(content)
        .width(Fill)
        .height(t.sizes.list_row)
        .align_y(iced::Center);
    // The column header is one row tall too.
    NoteBeside::new(row, state.rename_note(), t)
        .headroom(t.sizes.list_row)
        .around(around)
        // Past the row's padding, the glyph and the gap after it.
        .inset(t.sizes.pill_gap + t.sizes.icon_row + t.sizes.pill_gap)
        .into()
}

/// A row's Size cell: empty in a column too narrow for it.
fn size_cell<'a>(t: &Theme, entry: &FileEntry, columns: Columns) -> Element<'a, Message> {
    let value: Element<'a, Message> = if columns.show_size {
        text(size_text(entry))
            .size(t.typography.roles.secondary.size)
            .font(convert::mono_font(t))
            .into()
    } else {
        Space::new().into()
    };
    container(value)
        .width(Length::Fixed(columns.size))
        .padding(iced::Padding {
            right: size_cell_inset(t.sizes.pill_gap),
            ..iced::Padding::ZERO
        })
        .align_x(iced::alignment::Horizontal::Right)
        .into()
}

/// A row's Date cell, empty as [`size_cell`] is.
fn date_cell<'a>(t: &Theme, entry: &FileEntry, columns: Columns) -> Element<'a, Message> {
    let value: Element<'a, Message> = if columns.show_date {
        text(date_text(entry))
            .size(t.typography.roles.secondary.size)
            .font(convert::mono_font(t))
            .into()
    } else {
        Space::new().into()
    };
    container(value).width(Length::Fixed(columns.date)).into()
}

fn empty_state<'a>(t: &'a Theme, message: &'a str) -> Element<'a, Message> {
    midgard::widget::empty_state(t, Chrome::Window, message)
}

fn empty_state_owned<'a>(t: &'a Theme, message: String) -> Element<'a, Message> {
    container(
        text(message)
            .size(t.typography.roles.secondary.size)
            .font(convert::ui_font_regular(t))
            .color(t.ground(Chrome::Window).text.tertiary.into_iced()),
    )
    .width(Fill)
    .height(Fill)
    .align_x(iced::alignment::Horizontal::Center)
    .align_y(iced::alignment::Vertical::Center)
    .into()
}

fn size_text(entry: &FileEntry) -> String {
    if entry.kind == EntryKind::Directory {
        String::new()
    } else {
        human_size(entry.size)
    }
}

fn date_text(entry: &FileEntry) -> String {
    match entry.modified {
        Some(time) => format_system_time(time),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Today's tokens, spelled out once: `typography.roles.body.size` 13.5,
    /// `sizes.pill_gap` 8, `sizes.icon_row` 16.
    fn budget(width: f32) -> usize {
        name_unit_budget(width, SIZE_COLUMN + DATE_COLUMN, 13.5, 8.0, 16.0)
    }

    #[test]
    fn name_budget_at_todays_tokens() {
        // 866 px is roughly what the list content area works out to at the
        // default 1100×720 window, once the window border, the island gaps
        // and the 200 px sidebar are taken out. It is a *representative*
        // width for pinning arithmetic, not a contract — the whole point of
        // `responsive` is that the runtime budget comes from the measured
        // size, so no chrome token here can drift the feature out of true;
        // it can only drift this number.
        //
        // available = 866 − 2×8 − 84 − 168 − 16 − 8 = 574
        // 574 / (13.5 × 0.55) = 77.3, floored to 77 — the value pinned
        // upstream in midgard's own tests, so the two agree.
        assert_eq!(budget(866.0), 77);
    }

    #[test]
    fn size_inset_leaves_room_for_the_widest_size_and_a_gap() {
        // The inset lives inside the fixed column, so it must be a real,
        // non-zero gap (the bug was 0) and must not eat the column: the
        // widest `human_size` string ("1023.9 KB", 9 chars) at the mono
        // face's ~0.6 em advance and 12.5 px has to still fit.
        let gap = size_cell_inset(8.0);
        assert!(gap > 0.0);
        assert!(SIZE_COLUMN - gap >= 9.0 * 0.6 * 12.5);
        // Still a function of the token, so a theme change moves header and
        // rows together.
        assert!(size_cell_inset(12.0) > size_cell_inset(8.0));
    }

    #[test]
    fn name_budget_widens_with_the_window() {
        // Half a niri column against a full one, and one more widening
        // pair: more width has to buy more name, or the feature does
        // nothing on resize.
        assert!(budget(435.0) < budget(866.0));
        assert!(budget(866.0) < budget(1732.0));
    }

    /// One pixel at a time: each column only grows, its words only appear,
    /// and what is left for the name never shrinks.
    #[test]
    fn columns_give_way_without_the_name_ever_shrinking() {
        let sizes = Theme::classic(midgard::theme::Mode::Light).sizes;
        let needs = (76.0, 121.0);
        let row = 2.0 * sizes.pill_gap + sizes.icon_row + sizes.pill_gap;
        let mut last = (0.0, columns(0.0, &sizes, needs));
        for width in 0..1400 {
            let list = width as f32;
            let now = columns(list, &sizes, needs);
            let name = list - row - now.size - now.date;
            assert!(name >= last.0 || width == 0, "{width}: {name}");
            assert!(now.size >= last.1.size && now.date >= last.1.date);
            assert!(now.show_size >= last.1.show_size, "{width}");
            assert!(now.show_date >= last.1.show_date, "{width}");
            // The date is the first to go.
            assert!(now.show_size || !now.show_date, "{width}");
            last = (name, now);
        }
        assert_eq!((last.1.size, last.1.date), (SIZE_COLUMN, DATE_COLUMN));
    }

    #[test]
    fn name_budget_never_falls_below_the_floor() {
        // A window squeezed under the fixed columns drives `available`
        // negative (200 − 16 − 84 − 168 − 8 = −76, and it only gets worse
        // from there). Upstream saturates that to the floor of 4 rather
        // than panicking or computing a budget of 0 — CLAUDE.md's no-panic
        // rule reaching all the way down into layout.
        assert_eq!(budget(200.0), 4);
        assert_eq!(budget(0.0), 4);
        assert_eq!(budget(-50.0), 4);
    }

    #[test]
    fn a_narrow_window_elides_every_script_the_same_way() {
        // 435 px with both columns in place, which leaves a short name
        // column: the cut is the same in every script.
        //
        // available = 435 − 2×8 − 84 − 168 − 16 − 8 = 143
        // 143 / 7.425 = 19.2 → 19 units.
        let narrow = budget(435.0);
        assert_eq!(narrow, 19);
        let cut = |s: &str| midgard::overflow::truncate(s, narrow);

        // Long ASCII: 18 characters of prefix plus the single `…`.
        assert_eq!(
            cut(
                "the-quarterly-financial-report-for-fiscal-year-2026-final-revision-v3-approved-by-the-board-of-directors.txt"
            ),
            "the-quarterly-fina…"
        );
        // Full-width Japanese spends two units per glyph, so the same
        // budget buys nine characters instead of eighteen — which is the
        // point: both land at roughly the same pixel width. The tenth is
        // dropped rather than squeezed into the leftover unit, so the
        // result comes in *under* budget, never over.
        assert_eq!(
            cut("設定ウィンドウのタイトルはとても長いファイル名です.txt"),
            "設定ウィンドウのタ…"
        );
        // Three deer are six units before a single Latin character is
        // spent, which is exactly the accounting that keeps an emoji name
        // from running off the end of the column.
        assert_eq!(
            cut("🦌🦌🦌-saola-deer-emoji-filename.txt"),
            "🦌🦌🦌-saola-deer-…"
        );
        // Exactly at the budget: 19 narrow characters is 19 units, and the
        // cap is inclusive, so this comes back whole — no stray ellipsis on
        // a name that fits.
        assert_eq!(cut("exactly-19-units.md"), "exactly-19-units.md");
        // And a short name is never touched at all.
        assert_eq!(cut("ok.txt"), "ok.txt");
    }
}
