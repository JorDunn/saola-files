//! Thumbnails (Stage 11): the cache/concurrency constants, dispatching
//! background generation for viewport-visible rows, and folding a
//! finished generation back into the shared cache.

use std::time::SystemTime;

use iced::Task;

use core::vfs::Location;
use skidbladnir::{core, ui};

use super::sniff::{can_be_sniffed, has_local_path};
use super::{App, Message};

/// Upper bound on parked candidates (`App::thumb_awaiting_sniff`). Entries
/// leave when their sniff outcome arrives, so this is only a backstop against
/// unbounded growth; a few viewports' worth is plenty.
const MAX_PARKED: usize = 4096;

// Worst-case decode memory: every permitted concurrent decode may allocate up
// to the per-decode cap. Keep that product at or under 1 GiB, so raising
// `THUMB_MAX_CONCURRENT` or the cap has to be a deliberate edit here.
const _: () = assert!(
    THUMB_MAX_CONCURRENT as u64 * core::thumbs::DECODE_MAX_ALLOC_BYTES <= 1024 * 1024 * 1024
);

/// Whether a candidate nobody can thumbnail yet should wait for its content
/// sniff. Only when that sniff will really run (same predicate the sniffer
/// uses, [`can_be_sniffed`]: non-empty, untyped name, local-path backend), so
/// nothing is parked forever. `parked` is the current map size.
fn should_park(
    mime_db: &core::mime::MimeDb,
    candidate: &ui::dirview::ThumbCandidate,
    is_local: impl Fn(&Location) -> bool,
    parked: usize,
) -> bool {
    parked < MAX_PARKED && can_be_sniffed(mime_db, candidate, is_local)
}

/// The App-owned decoded-thumbnail LRU's capacity (Stage 11 — CLAUDE.md's
/// "~512-handle LRU"). A plain implementation constant, the same posture
/// `modules::local`'s `CHANNEL_CAPACITY`/`WATCH_CHANNEL_CAPACITY` already
/// take for their own bounded-resource sizes: not derived from the theme
/// (it bounds a background cache, not anything rendered), not a config
/// knob (nothing in `files.toml`'s documented shape covers it, and a
/// wrong value here degrades gracefully — a smaller cache just means more
/// re-decodes on scroll-back, never a correctness issue).
pub(super) const THUMB_LRU_CAPACITY: usize = 512;

/// How many thumbnails may be generated concurrently (Stage 11 — CLAUDE.md:
/// "never unbounded task spawns"). Small on purpose: thumbnail generation
/// is blocking CPU work (image decode + resize) sharing the same blocking
/// pool `modules::local`'s file I/O already uses; a handful at a time keeps
/// a 5k-image directory's initial scroll responsive rather than saturating
/// every blocking-pool thread with decode work at once.
pub(super) const THUMB_MAX_CONCURRENT: usize = 4;

/// The pixel size thumbnails are requested at; [`core::thumbs::ThumbSize::
/// for_pixels`] turns it into a spec directory. Fixed at the `normal` size
/// until the zoom steps (#24) land: the view then passes the tile's device
/// pixels here (and must key `ThumbCache` by size, which it is not yet).
pub(super) const THUMB_REQUEST_PIXELS: u32 = 128;

impl App {
    /// `Event::ThumbnailsNeeded`'s handling (Stage 11): dispatches
    /// background generation for viewport-visible candidates the view
    /// bubbled up. Gated by `files.toml`'s `thumbnails`/`thumbnail-max-mb`
    /// knobs here — `ui::dirview` has no `Config` after construction (see
    /// `DirectoryView::new`'s own comment on why only a handful of
    /// config-derived fields survive past startup), and `core::thumbs` has
    /// no opinion on a UI-facing size cap of its own (see that module's
    /// doc comment) — so this is the one place both gates actually apply.
    /// Every started location is tracked in `thumb_inflight` until its
    /// `Message::ThumbnailReady` lands, so a second viewport batch
    /// covering the same rows before the first finishes doesn't start a
    /// duplicate generation for it.
    ///
    /// `candidates` is what is on screen now, so it replaces whatever was
    /// still waiting to start.
    pub(super) fn request_thumbnails(
        &mut self,
        candidates: Vec<ui::dirview::ThumbCandidate>,
    ) -> Task<Message> {
        // First, so the end of this `update` doesn't take what is queued
        // here for the old folder's.
        self.forget_left_folder();
        self.thumb_queue.clear();
        self.queue_thumbnails(candidates)
    }

    /// Drops everything still waiting for a folder the view has left.
    pub(super) fn forget_left_folder(&mut self) {
        let folder = self.focused_view().map(|view| view.location().clone());
        if folder != self.thumb_folder {
            self.thumb_queue.clear();
            self.thumb_awaiting_sniff.clear();
            self.thumb_folder = folder;
        }
    }

    /// Adds `candidates` to the back of the queue and starts what fits.
    fn queue_thumbnails(&mut self, candidates: Vec<ui::dirview::ThumbCandidate>) -> Task<Message> {
        if !self.thumbnails_enabled {
            return Task::none();
        }
        let max_mb = self.thumbnail_max_mb;
        // Two passes, deliberately: every `filter`/`filter_map` closure
        // below only ever reads `self` (`thumb_cache`/`thumb_failed`/
        // `thumb_inflight`/`mime_db`), but the loop after it needs to
        // *mutate* `thumb_queue` — one chained iterator expression
        // can't hold both an immutable borrow (for the filters) and a
        // mutable one (for the final step) live at the same time, since
        // every closure in a single chain is constructed before any of
        // them run. Collecting the filtered candidates first ends that
        // immutable borrow before the mutating loop starts.
        let filtered: Vec<(ui::dirview::ThumbCandidate, String)> = candidates
            .into_iter()
            .filter(|candidate| !core::thumbs::exceeds_max_size(candidate.size_bytes, max_mb))
            .filter(|candidate| {
                self.thumb_cache
                    .get_for(&candidate.location, candidate.modified)
                    .is_none()
            })
            .filter(|candidate| {
                self.thumb_failed.get(&candidate.location) != Some(&candidate.modified)
            })
            .filter(|candidate| !self.thumb_inflight.contains(&candidate.location))
            .filter_map(|candidate| {
                let dir = candidate.location.parent()?;
                let name = candidate.location.path.file_name()?;
                // Name first, then any cached content-sniff verdict, so an
                // extensionless image dispatches to the image thumbnailer.
                let mimetype = self
                    .mime_db
                    .guess_entry(&dir, name, Some(candidate.modified));
                Some((candidate, mimetype))
            })
            .collect();

        // Queue only types some thumbnailer claims. A type nobody claims
        // is not a failure (no fail marker, no session-failed entry); if the
        // name was untyped and a sniff may still sharpen it, park the
        // candidate until `SniffReady`.
        for (candidate, mimetype) in filtered {
            if self.thumb_registry.handles(&mimetype) {
                self.thumb_queue.push_back((candidate, mimetype));
            } else if should_park(
                &self.mime_db,
                &candidate,
                has_local_path,
                self.thumb_awaiting_sniff.len(),
            ) {
                self.thumb_awaiting_sniff
                    .insert(candidate.location.clone(), candidate);
            }
        }
        self.start_thumbnails()
    }

    /// Starts queued generations until `THUMB_MAX_CONCURRENT` are running.
    fn start_thumbnails(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        while self.thumb_inflight.len() < THUMB_MAX_CONCURRENT {
            let Some((candidate, mimetype)) = self.thumb_queue.pop_front() else {
                break;
            };
            // Queued twice (a view batch and a finished sniff).
            if !self.thumb_inflight.insert(candidate.location.clone()) {
                continue;
            }
            let request = core::thumbs::ThumbRequest {
                location: candidate.location.clone(),
                mimetype,
                modified: candidate.modified,
                size: core::thumbs::ThumbSize::for_pixels(THUMB_REQUEST_PIXELS),
            };
            let registry = self.thumb_registry.clone();
            let semaphore = self.thumb_semaphore.clone();
            let cache_root = self.thumb_cache_root.clone();
            let location = candidate.location;
            let modified = candidate.modified;
            tasks.push(Task::perform(
                core::thumbs::thumbnail_for(registry, semaphore, cache_root, request),
                move |handle| Message::ThumbnailReady(location.clone(), modified, handle),
            ));
        }
        Task::batch(tasks)
    }

    /// Re-requests thumbnails for parked candidates whose content sniff just
    /// finished. `request_thumbnails` re-checks every gate, so a sniff that
    /// found a non-image simply parks nothing and dispatches nothing.
    pub(super) fn request_awaiting_thumbnails(&mut self, sniffed: &[Location]) -> Task<Message> {
        let ready: Vec<ui::dirview::ThumbCandidate> = sniffed
            .iter()
            .filter_map(|location| self.thumb_awaiting_sniff.remove(location))
            .collect();
        if ready.is_empty() {
            return Task::none();
        }
        self.queue_thumbnails(ready)
    }

    /// `Message::ThumbnailReady`'s handling (Stage 11) — see that
    /// variant's doc comment.
    pub(super) fn handle_thumbnail_ready(
        &mut self,
        location: Location,
        modified: SystemTime,
        handle: Option<core::thumbs::ThumbHandle>,
    ) -> Task<Message> {
        self.thumb_inflight.remove(&location);
        match handle {
            Some(handle) => {
                self.thumb_cache.insert(location.clone(), modified, handle);
                self.thumb_failed.remove(&location);
            }
            None => {
                self.thumb_failed.insert(location, modified);
            }
        }
        self.start_thumbnails()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn candidate(path: &str, size: u64) -> ui::dirview::ThumbCandidate {
        ui::dirview::ThumbCandidate {
            location: Location::local(path),
            size_bytes: size,
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
        }
    }

    #[test]
    fn an_untyped_non_empty_local_file_is_parked() {
        let db = core::mime::MimeDb::new();
        assert!(should_park(&db, &candidate("/d/picture", 9), |_| true, 0));
    }

    #[test]
    fn an_empty_file_is_not_parked() {
        let db = core::mime::MimeDb::new();
        assert!(!should_park(&db, &candidate("/d/empty", 0), |_| true, 0));
    }

    #[test]
    fn a_backend_without_local_path_does_not_park() {
        let db = core::mime::MimeDb::new();
        assert!(!should_park(&db, &candidate("/d/picture", 9), |_| false, 0));
    }

    #[test]
    fn an_already_typed_name_does_not_park() {
        let db = core::mime::MimeDb::new();
        assert!(!should_park(
            &db,
            &candidate("/d/notes.txt", 9),
            |_| true,
            0
        ));
    }

    #[test]
    fn a_full_map_stops_parking() {
        let db = core::mime::MimeDb::new();
        let full = MAX_PARKED;
        assert!(!should_park(
            &db,
            &candidate("/d/picture", 9),
            |_| true,
            full
        ));
    }

    #[test]
    fn a_sniff_already_recorded_for_this_mtime_does_not_park() {
        let db = core::mime::MimeDb::new();
        let c = candidate("/d/picture", 9);
        let dir = Location::local("/d");
        db.record_unsniffable(&dir, std::ffi::OsStr::new("picture"), c.modified);
        assert!(!should_park(&db, &c, |_| true, 0));
    }
}

/// Which files the running window asks thumbnails for, checked against what
/// it actually draws. The files are listed but never created, and the
/// thumbnail cache is a temporary directory.
#[cfg(test)]
mod on_screen_tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::time::Duration;

    use iced::keyboard::{Modifiers, key::Named};
    use iced::{Event, Point, mouse};
    use skidbladnir::config::SortKey;
    use skidbladnir::core::fs::entry::{EntryKind, FileEntry};
    use skidbladnir::core::vfs::{DirEvent, Location};
    use skidbladnir::keymap::Action;
    use skidbladnir::ui::dirview;
    use skidbladnir::{cli, config, core};

    use super::{App, SystemTime};
    use crate::app::directory_message;
    use crate::app::test_support::Screen;

    const NONE: Modifiers = Modifiers::empty();

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "skidbladnir-onscreen-{}-{label}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("a temporary directory");
            Scratch(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn name(n: usize) -> String {
        format!("p{n:04}.png")
    }

    /// A window on a local folder of `count` images, `p0000.png` onwards.
    fn screen(scratch: &Scratch, count: usize, grid: bool, height: f32) -> Screen {
        let contents = if grid { "view = \"grid\"" } else { "" };
        let mut app = App::new(
            config::Config::parse(contents).expect("valid TOML"),
            cli::Cli::default(),
            core::state::Store::default(),
        )
        .0;
        app.thumb_cache_root = Some(scratch.0.join("cache"));
        let entries = (0..count)
            .map(|n| FileEntry {
                name: name(n).into(),
                kind: EntryKind::File,
                size: 1,
                modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
                is_symlink: false,
                mode: None,
            })
            .collect();
        let dir = Location::local(scratch.0.join("pictures"));
        let mut screen = Screen::new(app, 1100.0, height);
        let id = screen.app.focused;
        screen.update(directory_message((
            id,
            dirview::Message::TargetResolved(dir, None, Ok(entries)),
        )));
        // Draws the new listing.
        screen.resize(1100.0, height);
        screen
    }

    fn send(screen: &mut Screen, message: dirview::Message) {
        let id = screen.app.focused;
        screen.update(directory_message((id, message)));
        screen.event(Event::Mouse(mouse::Event::CursorLeft));
    }

    /// Every file a thumbnail is being made for or is waiting for one.
    fn requested(app: &App) -> BTreeSet<String> {
        app.thumb_inflight
            .iter()
            .chain(app.thumb_queue.iter().map(|(c, _)| &c.location))
            .filter_map(|l| l.path.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .collect()
    }

    #[track_caller]
    fn assert_on_screen_requested(screen: &mut Screen, what: &str) -> Vec<String> {
        let shown = screen.texts_on_screen("p");
        assert!(!shown.is_empty(), "{what}: nothing drawn");
        let asked = requested(&screen.app);
        let missing: Vec<&String> = shown.iter().filter(|n| !asked.contains(*n)).collect();
        assert!(missing.is_empty(), "{what}: not asked for {missing:?}");
        shown
    }

    fn wheel(screen: &mut Screen, y: f32) {
        screen.move_to(Point::new(600.0, 400.0));
        screen.event(Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Pixels { x: 0.0, y },
        }));
        screen.resize(1100.0, 720.0);
    }

    #[tokio::test]
    async fn end_page_keys_and_the_wheel_ask_for_the_tiles_on_screen() {
        for grid in [true, false] {
            let scratch = Scratch::new(&format!("keys-{grid}"));
            let mut screen = screen(&scratch, 1000, grid, 720.0);
            assert_on_screen_requested(&mut screen, "at the top");
            assert!(requested(&screen.app).len() < 100, "bounded at the top");

            screen.press(Named::End, NONE);
            screen.resize(1100.0, 720.0);
            let shown = assert_on_screen_requested(&mut screen, "End");
            assert!(shown.contains(&name(999)), "grid {grid}: {shown:?}");

            for _ in 0..3 {
                screen.press(Named::PageUp, NONE);
                screen.resize(1100.0, 720.0);
            }
            assert_on_screen_requested(&mut screen, "Page Up");
            screen.press(Named::Home, NONE);
            for _ in 0..4 {
                screen.press(Named::PageDown, NONE);
                screen.resize(1100.0, 720.0);
            }
            assert_on_screen_requested(&mut screen, "Page Down");

            wheel(&mut screen, -9000.0);
            assert_on_screen_requested(&mut screen, "wheel");
            assert!(requested(&screen.app).len() < 500, "bounded, grid {grid}");
        }
    }

    #[tokio::test]
    async fn resizing_a_window_asks_for_the_newly_drawn_tiles() {
        let scratch = Scratch::new("resize");
        let mut screen = screen(&scratch, 60, true, 500.0);
        // Tall enough that everything fits and nothing scrolls.
        screen.resize(1100.0, 3000.0);
        let shown = assert_on_screen_requested(&mut screen, "enlarged");
        assert_eq!(shown.len(), 60);
    }

    #[tokio::test]
    async fn a_tall_window_is_filled_from_the_first_frame() {
        let scratch = Scratch::new("tall");
        let mut screen = screen(&scratch, 60, true, 3000.0);
        let shown = assert_on_screen_requested(&mut screen, "first frame");
        assert_eq!(shown.len(), 60);
    }

    /// How far down the folder listing is (the sidebar is drawn first).
    fn offset(screen: &mut Screen) -> f32 {
        *screen.scroll_offsets().last().expect("a listing")
    }

    /// Empties what has been asked for, so that what follows shows only
    /// what was asked for since.
    fn forget_requests(screen: &mut Screen) {
        screen.app.thumb_inflight.clear();
        screen.app.thumb_queue.clear();
    }

    fn entry(name: &str) -> FileEntry {
        FileEntry {
            name: name.into(),
            kind: EntryKind::File,
            size: 1,
            modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1)),
            is_symlink: false,
            mode: None,
        }
    }

    fn folder(screen: &Screen) -> Location {
        let view = screen.app.focused_view().expect("a view");
        view.location().clone()
    }

    #[tokio::test]
    async fn switching_view_asks_for_what_the_new_view_draws() {
        let scratch = Scratch::new("fits");
        // 60 files overflow this window as a list and fit it as a grid.
        let mut screen = screen(&scratch, 60, false, 1500.0);
        screen.press(Named::End, NONE);
        screen.resize(1100.0, 1500.0);
        forget_requests(&mut screen);
        send(&mut screen, dirview::Message::Action(Action::SetViewGrid));
        // Nothing to scroll, so the new view reports no position of its own.
        assert_eq!(offset(&mut screen), 0.0);
        let shown = assert_on_screen_requested(&mut screen, "grid");
        assert_eq!(shown.len(), 60);
    }

    #[tokio::test]
    async fn files_scrolled_away_give_up_their_place_in_the_queue() {
        let scratch = Scratch::new("queue");
        let mut screen = screen(&scratch, 1000, true, 720.0);
        assert_eq!(screen.app.thumb_inflight.len(), super::THUMB_MAX_CONCURRENT);
        screen.press(Named::End, NONE);
        screen.resize(1100.0, 720.0);
        // Whatever finishes next makes room for a file on screen.
        let done = screen.app.thumb_inflight.iter().next().cloned();
        let done = done.expect("a generation running");
        let next = screen
            .app
            .thumb_queue
            .front()
            .map(|(c, _)| c.location.clone());
        let next = next.expect("something waiting");
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let _ = screen.app.handle_thumbnail_ready(done, modified, None);
        assert!(screen.app.thumb_inflight.contains(&next));
        assert!(next.path.file_name().is_some_and(|n| n >= "p0900.png"));
    }

    #[tokio::test]
    async fn sorting_asks_for_what_moved_into_view() {
        let scratch = Scratch::new("sort");
        let mut screen = screen(&scratch, 1000, true, 720.0);
        screen.press(Named::End, NONE);
        screen.resize(1100.0, 720.0);
        forget_requests(&mut screen);
        send(&mut screen, dirview::Message::HeaderClicked(SortKey::Name));
        assert_on_screen_requested(&mut screen, "sorted");
    }

    #[tokio::test]
    async fn a_removed_file_asks_for_the_one_it_pulls_into_view() {
        let scratch = Scratch::new("removed");
        let mut screen = screen(&scratch, 1000, true, 720.0);
        assert!(!requested(&screen.app).contains(&name(56)));
        // The number of rows stays the same, so nothing scrolls or resizes.
        let gone = vec![DirEvent::Removed(name(0).into())];
        send(&mut screen, dirview::Message::Watch(gone));
        assert!(requested(&screen.app).contains(&name(56)));
    }

    #[tokio::test]
    async fn a_refreshed_listing_asks_for_what_it_draws() {
        let scratch = Scratch::new("refresh");
        let mut screen = screen(&scratch, 1000, true, 720.0);
        screen.press(Named::End, NONE);
        screen.resize(1100.0, 720.0);
        forget_requests(&mut screen);
        let dir = folder(&screen);
        let entries = (0..1000).map(|n| entry(&name(n))).collect();
        send(&mut screen, dirview::Message::Listed(dir, Ok(entries)));
        assert_on_screen_requested(&mut screen, "refreshed");
    }

    #[tokio::test]
    async fn a_file_added_by_the_watcher_is_asked_for() {
        let scratch = Scratch::new("added");
        let mut screen = screen(&scratch, 1000, true, 720.0);
        screen.press(Named::End, NONE);
        screen.resize(1100.0, 720.0);
        forget_requests(&mut screen);
        // One more file fits in the last tile row, so nothing scrolls.
        let added = "p0999a.png";
        let dir = folder(&screen);
        let found = vec![(added.into(), Some(entry(added)))];
        send(&mut screen, dirview::Message::WatchRefreshed(dir, found));
        let shown = assert_on_screen_requested(&mut screen, "added");
        assert!(shown.iter().any(|n| n == added), "{shown:?}");
    }

    #[tokio::test]
    async fn leaving_a_folder_empties_the_queue() {
        let scratch = Scratch::new("leave");
        let mut screen = screen(&scratch, 1000, true, 720.0);
        assert!(!screen.app.thumb_queue.is_empty());
        // One more, waiting to hear what kind of file it is.
        let parked = skidbladnir::ui::dirview::ThumbCandidate {
            location: folder(&screen).join(std::ffi::OsStr::new("untyped")),
            size_bytes: 1,
            modified: SystemTime::UNIX_EPOCH,
        };
        screen
            .app
            .thumb_awaiting_sniff
            .insert(parked.location.clone(), parked);
        let next = Location::local(scratch.0.join("elsewhere"));
        send(
            &mut screen,
            dirview::Message::BreadcrumbClicked(next.clone()),
        );
        assert_eq!(folder(&screen), next);
        assert!(screen.app.thumb_queue.is_empty(), "on leaving");
        assert!(screen.app.thumb_awaiting_sniff.is_empty());

        // A folder with nothing to thumbnail sends no batch of its own.
        let subfolder = FileEntry {
            kind: EntryKind::Directory,
            ..entry("sub")
        };
        send(
            &mut screen,
            dirview::Message::Listed(next, Ok(vec![subfolder])),
        );
        assert!(screen.app.thumb_queue.is_empty(), "once listed");
    }
}
