//! Keeping the keyboard cursor on screen: how far the listing has to scroll
//! to show the cursor's row (or grid tile), and the widget operation that
//! scrolls it there.
//!
//! Only keyboard moves ask for this (`keys.rs`). A mouse selection is
//! already under the pointer, so it must not move the list.
//!
//! The listing is virtualized (`list.rs`, `grid.rs`), so the target usually
//! has no widget to measure. Its position is worked out from the fixed row
//! height instead. The current offset and size come from the scrollable
//! itself, at the moment the operation runs: `DirectoryView::scroll` only
//! holds what was last *reported*, which can be a frame behind a held key.

use iced::advanced::widget::operation::{Operation, Scrollable};
use iced::widget::Id;
use iced::widget::scrollable::AbsoluteOffset;
use iced::{Rectangle, Size, Task, Vector};
use saola_theme::tokens::Sizes;

use crate::config::View;

use super::{DirectoryView, grid};

/// Where row (or tile row) of item `index` starts inside the scrolled
/// content, and how tall it is. `width` is the listing's width, which
/// decides how many tiles share a grid row.
fn item_span(mode: View, index: usize, width: f32, sizes: &Sizes) -> (f32, f32) {
    match mode {
        // The column header sits outside the scrollable, so row 0 is at 0.
        View::List => (index as f32 * sizes.list_row, sizes.list_row),
        View::Grid => {
            let columns = grid::column_count(width, sizes.grid_tile, sizes.grid_tile_gap);
            let row = index / columns.max(1);
            let height = sizes.grid_tile + sizes.grid_tile_label;
            (grid::tile_row_top(row, sizes), height)
        }
    }
}

/// The offset that shows the item with the least movement, or `None` when
/// nothing has to move. An item taller than the viewport is shown from its
/// top; a viewport with no height yet has nothing to show it in.
fn reveal_offset(top: f32, height: f32, offset: f32, viewport: f32) -> Option<f32> {
    if viewport <= 0.0 {
        return None;
    }
    let target = if top < offset {
        top
    } else if top + height > offset + viewport {
        (top + height - viewport).min(top)
    } else {
        return None;
    };
    (target != offset).then_some(target)
}

/// How far a listing that lost height, from `before` to `now`, has to scroll so
/// that the name field of item `index` is not cut off by it. `None` if the
/// field stays whole, or none of it was in sight: the person scrolled away
/// from it.
fn field_offset(
    mode: View,
    index: usize,
    width: f32,
    offset: f32,
    before: f32,
    now: f32,
    sizes: &Sizes,
) -> Option<f32> {
    let (item, height) = item_span(mode, index, width, sizes);
    // In a tile the field takes the label's place, under the glyph.
    let (top, height) = match mode {
        View::List => (item, height),
        View::Grid => (item + sizes.grid_tile, sizes.grid_tile_label),
    };
    let was_seen = top < offset + before && top + height > offset;
    reveal_offset(top, height, offset, now).filter(|_| was_seen)
}

/// [`field_offset`], carried out on the listing whose id is `target`.
struct KeepField {
    target: Id,
    mode: View,
    index: usize,
    before: f32,
}

impl<T> Operation<T> for KeepField {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn Scrollable,
    ) {
        if id != Some(&self.target) {
            return;
        }
        let offset = field_offset(
            self.mode,
            self.index,
            bounds.width,
            translation.y,
            self.before,
            bounds.height,
            &Sizes::default(),
        );
        if let Some(y) = offset {
            state.scroll_to(AbsoluteOffset {
                x: None,
                y: Some(y),
            });
        }
    }
}

/// Scrolls the listing whose id is `target` until item `index` is visible.
struct Reveal {
    target: Id,
    mode: View,
    index: usize,
}

impl<T> Operation<T> for Reveal {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<T>)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        _content_bounds: Rectangle,
        translation: Vector,
        state: &mut dyn Scrollable,
    ) {
        if id != Some(&self.target) {
            return;
        }
        // `update()` has no `Theme`; these are the tokens `view` draws with
        // (see `grid::columns_for_width`).
        let (top, height) = item_span(self.mode, self.index, bounds.width, &Sizes::default());
        if let Some(y) = reveal_offset(top, height, translation.y, bounds.height) {
            state.scroll_to(AbsoluteOffset {
                x: None,
                y: Some(y),
            });
        }
    }
}

impl DirectoryView {
    /// The task that brings the cursor into view; nothing without a cursor
    /// (an empty folder).
    pub(super) fn reveal_cursor(&self) -> Task<super::Message> {
        match self.selection.cursor() {
            Some(index) => self.reveal_row(index),
            None => Task::none(),
        }
    }

    /// The listing lost height, from `before`, while a refused name's reason is
    /// shown under it (or the window shrank): the field stays in sight. In
    /// every other case nothing scrolls.
    pub(super) fn keep_rename_field_in_view(
        &mut self,
        before: Option<Size>,
    ) -> Task<super::Message> {
        let refused = self
            .rename_note()
            .and_then(|_| self.rename_state())
            .and_then(|rename| self.row_of(&rename.original));
        let (Some(index), Some(before)) = (refused, before) else {
            return Task::none();
        };
        // iced keeps the focus by place in the list, so rows that move when
        // it scrolls lose it: it is given back when the scroll is reported.
        self.refocus_on_scroll = true;
        iced::advanced::widget::operate(KeepField {
            target: self.scroll_id.clone(),
            mode: self.view_mode,
            index,
            before: before.height,
        })
    }

    /// The task that brings the item on row `index` into view.
    pub(super) fn reveal_row(&self, index: usize) -> Task<super::Message> {
        iced::advanced::widget::operate(Reveal {
            target: self.scroll_id.clone(),
            mode: self.view_mode,
            index,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fully_visible_item_does_not_move_the_list() {
        assert_eq!(reveal_offset(100.0, 40.0, 100.0, 400.0), None);
        assert_eq!(reveal_offset(460.0, 40.0, 100.0, 400.0), None);
    }

    #[test]
    fn an_item_outside_scrolls_just_far_enough() {
        // Above: to its top. Below: until its bottom meets the edge.
        assert_eq!(reveal_offset(60.0, 40.0, 100.0, 400.0), Some(60.0));
        assert_eq!(reveal_offset(480.0, 40.0, 100.0, 400.0), Some(120.0));
    }

    #[test]
    fn an_unknown_viewport_moves_nothing() {
        assert_eq!(reveal_offset(480.0, 40.0, 0.0, 0.0), None);
    }

    #[test]
    fn an_item_taller_than_the_viewport_shows_its_top() {
        assert_eq!(reveal_offset(200.0, 100.0, 0.0, 50.0), Some(200.0));
        assert_eq!(reveal_offset(200.0, 100.0, 200.0, 50.0), None);
    }

    #[test]
    fn a_shrinking_grid_keeps_only_a_field_that_was_in_sight() {
        let sizes = Sizes::default();
        let width = 2.0 * (sizes.grid_tile + sizes.grid_tile_gap);
        // Item 0's field is drawn from 108 to 142.
        let field_offset =
            |offset, before, now| field_offset(View::Grid, 0, width, offset, before, now, &sizes);
        assert_eq!(field_offset(0.0, 200.0, 150.0), None);
        assert_eq!(field_offset(0.0, 200.0, 120.0), Some(22.0));
        // Scrolled away before: left alone.
        assert_eq!(field_offset(0.0, 100.0, 80.0), None);
        assert_eq!(field_offset(150.0, 200.0, 100.0), None);
    }

    #[test]
    fn grid_items_share_the_span_of_their_row() {
        let sizes = Sizes::default();
        let width = 3.0 * (sizes.grid_tile + sizes.grid_tile_gap) + sizes.grid_tile_gap;
        let span = |index| item_span(View::Grid, index, width, &sizes);
        assert_eq!(span(0), span(2));
        let stride = sizes.grid_tile + sizes.grid_tile_label + sizes.grid_tile_gap;
        assert_eq!(span(3).0 - span(0).0, stride);
    }
}
