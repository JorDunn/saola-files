//! Viewport-driven thumbnail requests (which visible entries need one,
//! bubbled as `Event::ThumbnailsNeeded`) and the per-row glyph/thumbnail
//! lookups `list.rs`/`grid.rs` share.

use iced::widget::scrollable;
use iced::{Size, Task};
use saola_theme::tokens::Sizes;

use crate::config::View;
use crate::core::fs::entry::{EntryKind, FileEntry};
use crate::core::mime::MimeDb;
use crate::core::thumbs::ThumbCache;
use crate::core::vfs::{Caps, Location};

use super::{DirectoryView, Event, Message, ThumbCandidate, grid, list};

impl DirectoryView {
    /// `update`'s `Message::Scrolled` arm, moved here verbatim.
    pub(super) fn on_scrolled(
        &mut self,
        viewport: scrollable::Viewport,
    ) -> (Task<Message>, Option<Event>) {
        self.scroll = Some(viewport);
        (self.refocus_after_scroll(), self.thumbnail_event())
    }

    /// `update`'s `Message::ListingResized` arm.
    pub(super) fn on_listing_resized(&mut self, size: Size) -> (Task<Message>, Option<Event>) {
        self.listing_size = Some(size);
        (Task::none(), self.thumbnail_event())
    }

    /// `update`'s `Message::ListingShown` arm.
    pub(super) fn on_listing_shown(&mut self, size: Size) -> (Task<Message>, Option<Event>) {
        // A new scrollable: what the old one reported no longer holds.
        self.scroll = None;
        self.on_listing_resized(size)
    }

    /// The listing's width, once it has been drawn: what decides the grid's
    /// column count.
    pub(super) fn listing_width(&self) -> Option<f32> {
        self.listing_size
            .map(|size| size.width)
            .or_else(|| self.scroll.map(|viewport| viewport.bounds().width))
    }

    // ── Stage 11: viewport-driven thumbnail requests ────────────────────

    /// The `visible` index range that is drawn, margin rows included: the
    /// same functions `list.rs` and `grid.rs` build their rows from.
    fn thumbnail_range(&self) -> (usize, usize) {
        // `update()` has no `Theme`; these are the tokens `view` draws with
        // (see `grid::columns_for_width`).
        let sizes = Sizes::default();
        let total = self.visible.len();
        let offset = self
            .scroll
            .map_or(0.0, |viewport| viewport.absolute_offset().y);
        let height = self
            .listing_size
            .map(|size| size.height)
            .or_else(|| self.scroll.map(|viewport| viewport.bounds().height));
        match self.view_mode {
            View::List => list::drawn_items(total, offset, height, &sizes),
            View::Grid => {
                let columns = grid::columns_for_width(self.listing_width());
                let (first, last) =
                    grid::drawn_tile_rows(total.div_ceil(columns), offset, height, &sizes);
                (
                    first.saturating_mul(columns).min(total),
                    last.saturating_mul(columns).min(total),
                )
            }
        }
    }

    /// Regular, non-symlink files in (or near) the viewport with a known
    /// mtime — Stage 11's "visible-range requests only" rule (no
    /// whole-directory eager generation). Empty whenever the current
    /// backend doesn't claim `Caps::THUMBNAILS` (today, any non-local
    /// backend) — checked here, once, rather than at every call site that
    /// might bubble `Event::ThumbnailsNeeded`. Directories/symlinks/
    /// entries with no `modified` (nothing to validate a cache entry
    /// against) are skipped, not just deprioritized.
    pub fn thumbnail_candidates(&self) -> Vec<ThumbCandidate> {
        if !self.caps().contains(Caps::THUMBNAILS) {
            return Vec::new();
        }
        let (first, last) = self.thumbnail_range();
        self.visible
            .get(first..last)
            .unwrap_or(&[])
            .iter()
            .filter_map(|&i| self.entries.get(i))
            .filter(|entry| entry.kind == EntryKind::File && !entry.is_symlink)
            .filter_map(|entry| {
                let modified = entry.modified?;
                Some(ThumbCandidate {
                    location: self.location.join(&entry.name),
                    size_bytes: entry.size,
                    modified,
                })
            })
            .collect()
    }

    /// `Some(Event::ThumbnailsNeeded(..))` when there's at least one
    /// candidate, `None` otherwise — the shared tail every `update()` arm
    /// that could change what's on screen (a fresh listing, a watch
    /// refresh, a scroll, a sort/hidden-filter change) calls instead of
    /// returning a bare `None` for its event.
    pub(super) fn thumbnail_event(&self) -> Option<Event> {
        let candidates = self.thumbnail_candidates();
        (!candidates.is_empty()).then_some(Event::ThumbnailsNeeded(candidates))
    }
}

/// The glyph for one row/tile — shared by `list.rs`/`grid.rs` so both
/// presentations pick the same icon for the same entry. Directories skip
/// the `MimeDb` call entirely (`inode/directory` is a fixed, free
/// classification — no glob lookup needed); everything else resolves a
/// mimetype from the name, sharpened by a content-sniff verdict only when
/// the background sniff has already cached one for `dir` (see
/// `core::mime`'s module docs) — a per-frame lookup, never I/O.
pub(in crate::ui) fn row_icon(
    dir: &Location,
    entry: &FileEntry,
    mime_db: &MimeDb,
) -> saola_theme::icon::Icon {
    let category = if entry.kind == EntryKind::Directory {
        crate::core::mime::Category::Directory
    } else {
        crate::core::mime::category(&mime_db.guess_entry(dir, &entry.name, entry.modified))
    };
    crate::icons::for_entry(entry.kind, entry.is_symlink, category)
}

/// The cached thumbnail for one row/tile, if any — shared by `list.rs`/
/// `grid.rs` the same way [`row_icon`] is, so both presentations agree on
/// when a thumbnail replaces the glyph. `None` for anything
/// `DirectoryView::thumbnail_candidates` would never have requested in the
/// first place (directories, symlinks, no known `modified`) as well as for
/// a file that has no picture yet. A file that changed keeps its old
/// picture until the new one is made. This never triggers
/// generation itself (that only ever happens via `Event::ThumbnailsNeeded`,
/// see this module's docs), it only ever reads what's already decoded.
pub(in crate::ui) fn thumbnail_for(
    dir: &Location,
    thumb_cache: &ThumbCache,
    entry: &FileEntry,
) -> Option<crate::core::thumbs::ThumbHandle> {
    if entry.kind != EntryKind::File || entry.is_symlink {
        return None;
    }
    entry.modified?;
    thumb_cache.latest(&dir.join(&entry.name))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;
    use std::path::PathBuf;

    // ── Stage 11: viewport-driven thumbnail requests ────────────────────

    /// Both views draw through `thumbnail_for`: a changed file keeps its
    /// old picture until the new one is made.
    #[tokio::test]
    async fn a_changed_file_is_still_drawn_with_its_old_picture() {
        use crate::core::thumbs::{FileStamp, Registry, ThumbRequest, ThumbSize, Thumbnail};
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("skidbladnir-drawn-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("a.png");
        image::RgbaImage::new(2, 2).save(&path).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let stamp = FileStamp {
            modified: metadata.modified().unwrap(),
            bytes: metadata.len(),
        };
        let request = ThumbRequest {
            location: Location::local(&path),
            mimetype: "image/png".to_owned(),
            stamp,
            size: ThumbSize::Normal,
        };
        let made = crate::core::thumbs::thumbnail_for(
            Arc::new(Registry::with_defaults()),
            Arc::new(tokio::sync::Semaphore::new(1)),
            None,
            request,
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        let Thumbnail::Ready(handle) = made else {
            panic!("expected a picture, got {made:?}");
        };
        let cache = ThumbCache::new(4);
        cache.insert(Location::local(&path), stamp, handle);

        let mut changed = thumbnailable_file("a.png");
        changed.modified = Some(stamp.modified + std::time::Duration::from_secs(1));

        assert!(thumbnail_for(&Location::local(&dir), &cache, &changed).is_some());
    }

    #[test]
    fn listed_with_no_thumbnailable_entries_bubbles_no_thumbnail_event() {
        // `file()`/`dir()` both have `modified: None` — every pre-Stage-11
        // test in this module builds its fixtures this way, so this
        // pins down that Stage 11 didn't change their behavior: still no
        // event at all (checked inside `listed_view` itself already, but
        // named explicitly here as the Stage 11 contract, not an
        // incidental side effect of `file()`'s shape).
        let _ = listed_view(vec![file("a.txt"), dir("sub")]);
    }

    #[test]
    fn listed_with_thumbnailable_files_bubbles_thumbnails_needed() {
        let mut view = DirectoryView::new(Location::local("/home"), &config());
        let (_, event) = view.update(Message::Listed(
            Location::local("/home"),
            Ok(vec![
                thumbnailable_file("photo.jpg"),
                dir("sub"),
                file("no-mtime.txt"),
            ]),
        ));
        match event {
            Some(Event::ThumbnailsNeeded(candidates)) => {
                assert_eq!(candidates.len(), 1);
                assert_eq!(candidates[0].location, Location::local("/home/photo.jpg"));
                assert_eq!(candidates[0].size_bytes, 10);
            }
            other => panic!("expected ThumbnailsNeeded, got {other:?}"),
        }
    }

    #[test]
    fn thumbnail_candidates_exclude_directories_and_symlinks() {
        let mut symlinked = thumbnailable_file("link.jpg");
        symlinked.is_symlink = true;
        // Not `listed_view` here — that helper asserts no event bubbles,
        // which doesn't hold once thumbnailable entries are in the mix
        // (see `listed_with_thumbnailable_files_bubbles_thumbnails_needed`
        // above); this test only cares about `thumbnail_candidates`'
        // filtering, not what `update` bubbles.
        let mut view = DirectoryView::new(Location::local("/home"), &config());
        let _ = view.update(Message::Listed(
            Location::local("/home"),
            Ok(vec![thumbnailable_file("photo.jpg"), dir("sub"), symlinked]),
        ));
        let candidates = view.thumbnail_candidates();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].location, Location::local("/home/photo.jpg"));
    }

    #[test]
    fn thumbnail_candidates_are_empty_without_caps_thumbnails() {
        // `caps()` resolves via `modules::resolve`, which only ever
        // returns backends compiled into this binary — there's no
        // `Caps`-lacking backend to point a real `Location` at here, so
        // this instead pins the *positive* case (the local backend does
        // claim `Caps::THUMBNAILS` — verified directly in
        // `modules::local`'s own tests) and trusts the `!self.caps().
        // contains(..)` guard reads correctly by inspection; a location
        // whose scheme resolves to nothing at all is the closest
        // reachable "no capability" stand-in this view can exercise.
        let view = DirectoryView::new(
            Location {
                scheme: "nonexistent".to_owned(),
                authority: None,
                path: PathBuf::from("/x"),
            },
            &config(),
        );
        assert!(view.thumbnail_candidates().is_empty());
    }

    /// The names thumbnails are asked for after `message`, in a folder that
    /// showed `old.jpg`.
    fn asked_after(message: Message) -> Vec<String> {
        let mut view = DirectoryView::new(Location::local("/home"), &config());
        let _ = view.update(Message::Listed(
            Location::local("/home"),
            Ok(vec![thumbnailable_file("old.jpg")]),
        ));
        let (_, event) = view.update(message);
        let Some(Event::ThumbnailsNeeded(candidates)) = event else {
            panic!("expected ThumbnailsNeeded, got {event:?}");
        };
        candidates
            .iter()
            .filter_map(|candidate| candidate.location.path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_watched_rename_asks_for_the_new_name_at_once() {
        let renamed = crate::core::vfs::DirEvent::Renamed {
            from: "old.jpg".into(),
            to: "new.jpg".into(),
        };
        assert_eq!(asked_after(Message::Watch(vec![renamed])), ["new.jpg"]);
    }

    #[test]
    fn reported_renames_ask_for_the_new_name() {
        let renames = vec![("old.jpg".into(), "new.jpg".into())];
        assert_eq!(asked_after(Message::RowsRenamed(renames)), ["new.jpg"]);
    }
}
