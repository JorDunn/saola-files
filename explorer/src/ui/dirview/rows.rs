//! Which rows of a virtualized listing are drawn. `list.rs` and `grid.rs`
//! draw from this and `thumbs.rs` asks for thumbnails from it, so what is
//! requested cannot drift from what is on screen.

/// The `first..last` rows to draw: those a viewport `height` tall shows at
/// `offset`, plus `overscan` rows each side. With no height known yet, the
/// first `initial` rows.
///
/// `offset` is clamped to what the rows can actually scroll: it may be left
/// over from a longer listing, since a listing short enough not to scroll
/// reports no new position.
pub(super) fn drawn_rows(
    total_rows: usize,
    offset: f32,
    height: Option<f32>,
    row_height: f32,
    overscan: usize,
    initial: usize,
) -> (usize, usize) {
    let Some(height) = height.filter(|_| row_height > 0.0) else {
        return (0, total_rows.min(initial));
    };
    let height = height.max(0.0);
    let furthest = (total_rows as f32 * row_height - height).max(0.0);
    let offset = offset.max(0.0).min(furthest);
    let visible_rows = (height / row_height).ceil() as usize;
    let first = ((offset / row_height).floor() as usize).saturating_sub(overscan);
    let last = first
        .saturating_add(visible_rows)
        .saturating_add(overscan * 2)
        .min(total_rows);
    (first.min(last), last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_band_follows_the_offset_with_a_margin_each_side() {
        // 1420 is row 10 of 142 px rows; 500 px shows four.
        let rows = drawn_rows(100, 1420.0, Some(500.0), 142.0, 2, 6);
        assert_eq!(rows, (8, 16));
    }

    #[test]
    fn the_band_stops_at_the_ends() {
        assert_eq!(drawn_rows(100, 0.0, Some(400.0), 40.0, 4, 64), (0, 18));
        assert_eq!(drawn_rows(100, 3600.0, Some(400.0), 40.0, 4, 64), (86, 100));
    }

    #[test]
    fn an_offset_left_over_from_a_longer_listing_is_clamped() {
        assert_eq!(drawn_rows(5, 9000.0, Some(400.0), 40.0, 4, 64), (0, 5));
    }

    #[test]
    fn an_unknown_height_draws_the_first_rows() {
        assert_eq!(drawn_rows(100, 9000.0, None, 40.0, 4, 64), (0, 64));
        assert_eq!(drawn_rows(100, 0.0, Some(400.0), 0.0, 4, 64), (0, 64));
    }
}
